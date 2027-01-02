// src/typechecker.rs

//! Type checking for the Kāra language.
//!
//! Walks the AST with resolved names, builds a type environment from
//! top-level definitions, then type-checks function bodies. Produces
//! typed expression info and diagnostics.

// The const-expression evaluator's `Result<ConstValue, ConstEvalError>`
// shape carries `Type` / `ConstValue` payloads in the error variants,
// pushing the Err variant size above clippy's default threshold. Boxing
// every error site would clutter the eval-and-emit happy path; the
// extra stack width is acceptable since const-eval Results don't fan out.
#![allow(clippy::result_large_err)]

use crate::ast::*;
use crate::resolver::{ResolveResult, SpanKey};
use crate::token::{FloatSuffix, IntSuffix, Span};
use rustc_hash::{FxHashMap, FxHashSet};

/// `(enum, variant, nested enum head)` — identifies ONE offending nested-enum
/// relationship for [`TypeChecker::nested_enum_inst_offenders`]. Deduping on
/// this triple is what keeps a single offending instantiation from reporting
/// once per expression that mentions it (B-2026-09-10-13).
pub(super) type NestedEnumInstKey = (String, String, String);

/// `(earliest span, rendered type argument)` — where to point the diagnostic
/// and what to call the argument. The argument is carried because the key holds
/// only its HEAD: `G[G[R2]]` and `G[G[i64]]` share that head, and a message
/// naming `G[G]` would not tell the author which instantiation to change.
pub(super) type NestedEnumInstSite = (Span, String);

/// A call's bounds on parameters the call itself left unsolved, with what is
/// needed to resolve them once the context has (B-2026-10-15-2).
pub(super) struct DeferredCallBounds {
    pub(super) constraints: Vec<WhereConstraint>,
    pub(super) name_to_id: std::collections::HashMap<String, types::TypeVarId>,
    pub(super) id_to_name: std::collections::HashMap<types::TypeVarId, String>,
    pub(super) const_id_to_name: std::collections::HashMap<types::ConstVarId, String>,
    pub(super) receiver_subs: std::collections::HashMap<String, types::SubstValue>,
    /// The call's node, where the context's answer for a parameter only the
    /// result names is recorded.
    pub(super) node: Option<crate::ids::NodeId>,
    pub(super) span: Span,
}
use std::collections::HashSet;

mod adt_bounds;
mod alloc_rejection;
mod bounds;
mod closures;
mod const_eval;
mod core_ref_write;
mod core_taskgroup;
mod cross_task_check;
mod deprecated_variant;
mod derive_names;
mod derives;
mod dollar_interpolation_lint;
pub mod env;
mod env_build;
mod expr_call;
mod expr_method_call;
mod recursive_enum;
pub(crate) use expr_method_call::{
    MAP_BUILTIN_METHODS, SET_BUILTIN_METHODS, SLICE_BUILTIN_METHODS, SORTED_MAP_BUILTIN_METHODS,
    SORTED_SET_BUILTIN_METHODS, VEC_METHOD_NAMES,
};
mod fn_env_cross_task;
mod pointer_ints;
mod provider_share;
pub(crate) use expr_method_call::STRING_BUILTIN_METHODS;
pub(crate) use method_user_impl::ARRAY_SLICE_METHODS;
pub(crate) use stdlib_seq::STRING_BUILDING_METHODS;
mod cross_task_params;
mod dyn_dispatchable;
mod dyn_trait;
mod expr_method_tensor;
mod expr_ops;
mod exprs;
mod fields;
mod filled_list_lint;
mod gpu_call_graph;
mod gpu_safe;
mod implied_param_bounds;
pub(crate) mod inference;
mod items;
mod lowering;
mod method_column_analytics;
mod method_column_elementwise;
mod method_concat;
mod py_go_habits;
mod ts_java_habits;
pub(crate) use py_go_habits::{PYTHON_IN, PYTHON_NOT_IN};
mod method_copy_from_slice;
mod method_identifier_receiver;
mod method_iterator_agg;
mod method_mapset;
mod method_nominal_tail;
mod method_numeric;
mod self_rebinding_lint;
pub(crate) use method_numeric::{
    FLOAT_METHODS, INT_METHODS, SIGNED_INT_METHODS, UNSIGNED_INT_METHODS,
};
mod fold_seed_widen;
mod item_literal_params;
mod method_optres_combinator;
mod method_pointer;
mod method_sequence_mutation;
mod method_simd;
mod method_temp_receiver;
mod method_ufcs;
mod method_user_impl;
mod method_vec_mutation;
mod nil_coalesce_arithmetic_lint;
mod old_read_to_string;
mod open_receiver;
mod package_coherence;
mod patterns;
mod range_literal_sources;
mod refinement_elision;
mod rust_binary_search;
mod rust_cursor_walk;
mod rust_last_mut;
mod rust_lib_spellings;
mod rust_scan;
mod rust_timeout_duration;
mod stdlib_io;
mod stdlib_iter;
mod stdlib_map;
mod stdlib_methods;
mod stdlib_seq;
mod string_slice_deprecated;
mod table_keys;
#[cfg(test)]
mod tests;
pub mod types;
mod uninferable;
mod variance;

pub(crate) use const_eval::const_value_to_i128;
pub use const_eval::ConstEvalError;
use const_eval::{binop_glyph, const_value_type, format_const_value, unaryop_glyph};
pub use env::{EnumInfo, FunctionSig, ImplInfo, StructInfo, TraitInfo, TypeEnv, UnionInfo};
/// B-2026-08-13-7 — re-exported so the INTERPRETER applies the same
/// builtin-wins precedence the typechecker's slice call-site gate does. The
/// interpreter snapshots a `Value::Slice` receiver into a `Value::Array`
/// before dispatch, which renames it `Vec` and hides any `impl … for Slice[T]`;
/// it now skips that snapshot for exactly the names this list does not contain.
/// One list rather than two so the two surfaces cannot drift apart into a
/// run-vs-build divergence — the failure that reverted this fix twice.
pub(crate) use expr_method_call::SLICE_MUTATING_METHODS;
#[cfg(test)]
use inference::substitute_type_params;

/// A key of `TypeChecker::enclosing_assoc_eqs`: the parameter, the
/// associated type, and the trait that declares it (`None` when no single
/// bound does).
pub(super) type AssocEqKey = (String, String, Option<String>);
pub use types::{
    const_arg_display, type_display, type_to_concrete_or_param_name, ConstArg, ConstVarId, DimArg,
    FloatSize, IntSize, SubstValue, Type, TypeVarId, UIntSize, VariantTypeInfo,
};
#[cfg(test)]
use types::{contains_type_param, receiver_for_method_lookup};
use types::{
    int_signed_width, is_integer, is_numeric, is_subtype, projection_unresolvable_with,
    strip_refinement, types_compatible,
};

// ── Attribute Helpers ───────────────────────────────────────────

/// Render one attribute to a flat string for comptime `Field.attrs` reflection:
/// the `::`-joined path, plus any identifier/call-callee args in parentheses.
/// `#[karac::proto(sint64)]` → `"karac::proto(sint64)"`; `#[foo]` → `"foo"`.
/// Every native method of the built-in type `ty` (`i64`, `Vec`): the
/// names a `ty.m` call or value can take without an impl declaring them
/// (B-2026-11-26-17).
pub fn builtin_type_methods(ty: &str) -> Vec<&'static str> {
    method_ufcs::builtin_type_methods(ty)
}

pub(crate) fn render_attribute(attr: &Attribute) -> String {
    let path = attr.path.join("::");
    let mut arg_names: Vec<String> = Vec::new();
    for arg in &attr.args {
        // `name: value` renders as written (`serde(rename: "id")`), so a
        // derive can read the value.
        if let Some(name) = &arg.name {
            match &arg.value {
                Some(v) => arg_names.push(format!("{name}: {}", crate::formatter::render_expr(v))),
                None => arg_names.push(name.clone()),
            }
            continue;
        }
        match &arg.value {
            Some(Expr {
                kind: ExprKind::Identifier(name),
                ..
            }) => arg_names.push(name.clone()),
            Some(Expr {
                kind: ExprKind::Call { callee, .. },
                ..
            }) => {
                if let ExprKind::Identifier(name) = &callee.kind {
                    arg_names.push(name.clone());
                }
            }
            // Integer-literal args (e.g. `#[karac::field(5)]`) render as the
            // decimal value, so comptime reflection can read a field number.
            Some(Expr {
                kind: ExprKind::Integer(value, _),
                ..
            }) => arg_names.push(value.to_string()),
            _ => {}
        }
    }
    if arg_names.is_empty() {
        path
    } else {
        format!("{path}({})", arg_names.join(","))
    }
}

/// Extract trait names from `#[derive(Eq, Hash, ...)]` attributes.
/// Also handles call-form args like `Display(snake_case)` — the trait name
/// (`"Display"`) is inserted regardless of arguments.
/// Visible outside the typechecker (B-2026-08-21-2) so the resolver's
/// `float_in_serialized_type` check reads derives through this one parser
/// rather than open-coding a second one that could disagree about the
/// call-form (`Display(snake_case)`) spelling.
pub(crate) fn extract_derived_traits(attributes: &[Attribute]) -> HashSet<String> {
    let mut traits = HashSet::new();
    for attr in attributes {
        if attr.is_bare("derive") {
            for arg in &attr.args {
                match &arg.value {
                    // `#[derive(Eq)]` — bare identifier
                    Some(Expr {
                        kind: ExprKind::Identifier(name),
                        ..
                    }) => {
                        traits.insert(name.clone());
                    }
                    // `#[derive(Display(snake_case))]` — call expression;
                    // extract the callee-name identifier as the trait name.
                    Some(Expr {
                        kind: ExprKind::Call { callee, .. },
                        ..
                    }) => {
                        if let ExprKind::Identifier(name) = &callee.kind {
                            traits.insert(name.clone());
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    add_implied_derives(&mut traits);
    traits
}

/// Close a derive set under its dependencies, in place (B-2026-08-17-33).
///
/// This is a 0.8.x transition, not the language. design.md §9 Derive says "a
/// derive never adds another": `#[derive(Copy)]` without `Clone`, `Eq` or
/// `PartialOrd` without `PartialEq`, `Ord` without `PartialOrd` / `Eq` are
/// errors whose fix adds the derive, and `derive(Hash)` does not add `Eq`.
/// The fill-in was written against an older sentence of the spec ("omitting
/// them is also allowed") and the corpus came to rely on it, so by the
/// B-2026-11-04-79 precedent 0.8.x keeps filling the derive in and
/// `warn_implied_derives` reports each fill-in as `deprecated` with the
/// machine-applicable fix; the next minor release removes this and makes it
/// the error (B-2026-11-06-27).
///
/// Closing the set HERE, at the single point every consumer reads derives
/// through, keeps the fill uniform: the `Copy`-requires-`Clone` validator,
/// the `Map`-key `Eq`/`Hash` gate, and the per-backend derive lowering all
/// see the same closed set. `Copy` / `Clone` / `Eq` / `Hash` are NATIVE
/// derives (`expand_derives` skips them), so filling the name in is the whole
/// implementation; there is no impl to synthesize. The `Ord` chain is not
/// filled here: the comparison checks accept it directly.
pub(super) fn add_implied_derives(traits: &mut HashSet<String>) {
    // `Copy` requires `Clone` (spec, stated as a rule).
    if traits.contains("Copy") {
        traits.insert("Clone".to_string());
    }
    // `PartialEq` → `Eq` → `Hash`, filled in reverse: deriving the tail of the
    // chain implies everything it rests on.
    if traits.contains("Hash") {
        traits.insert("Eq".to_string());
    }
    // `Eq` ⇒ `PartialEq` closes the chain. This link was held back when
    // B-2026-08-17-33 landed, because the two field validators then disagreed
    // about `Vec` — `#[derive(Eq)] struct I { v: Vec[i64] }` compiled while
    // `#[derive(PartialEq)]` on the same field was refused, so implying
    // `PartialEq` turned a working program into a compile error. That
    // asymmetry was the missing `Vec` arm in `type_supports_partial_eq`
    // (B-2026-08-18-6); with the two predicates agreeing, the implication is
    // safe and design.md's `PartialEq` -> `Eq` -> `Hash` chain is complete.
    if traits.contains("Eq") {
        traits.insert("PartialEq".to_string());
    }
}

/// Extract the `#[must_use]` message from a declaration's attribute list
/// (slice 4 of the `#[must_use]` mandate — see
/// `docs/implementation_checklist/phase-5-diagnostics.md` § `#[must_use]`
/// mandate, slice 4). Returns:
///
/// - `Some(message)` when `#[must_use = "msg"]` is present (string-value
///   form); `message` is the author's reason string.
/// - `Some(String::new())` when bare `#[must_use]` is present (no
///   reason supplied — the discard-site walker falls back to a generic
///   "value should not be discarded" message).
/// - `None` when the attribute is absent.
///
/// The empty-string-vs-None distinction is what lets the walker
/// distinguish "author marked must-use but gave no message" from "not
/// must-use at all". Mirrors the shape of `extract_derived_traits`:
/// pure attribute reading, no diagnostics emitted, no env mutation.
pub(super) fn extract_must_use_message(attributes: &[Attribute]) -> Option<String> {
    attributes
        .iter()
        .find(|a| a.is_bare("must_use"))
        .map(|a| a.string_arg().unwrap_or_default().to_string())
}

/// The set of field names of a `shared struct` / `sync struct` that may be
/// *reassigned* (`s.field = v`) through a shared handle. A field is
/// reassignable iff it is declared `mut`, OR its type is a concurrency
/// primitive (`Atomic[T]` / `Mutex[T]`) that provides interior mutability
/// without the `mut` keyword. Mirrors the interpreter's identically-shaped
/// `mut_field_names` rule (`f.is_mut || is_interior_mutable_field_type(..)`,
/// `src/interpreter.rs`) so the typechecker's compile-time
/// `SharedFieldNotMut` gate and the interpreter's runtime
/// `write_shared_struct_field` guard agree on which fields are writable.
/// B-2026-06-30-3.
pub(super) fn shared_struct_mut_field_names(fields: &[StructField]) -> HashSet<String> {
    fields
        .iter()
        .filter(|f| f.is_mut || field_ty_is_interior_mutable(&f.ty))
        .map(|f| f.name.clone())
        .collect()
}

/// True when `ty` denotes a concurrency primitive (`Atomic[T]` / `Mutex[T]`),
/// whose interior mutability lets a non-`mut` field of a shared/sync struct
/// still be written. The typechecker-side twin of the interpreter's
/// `is_interior_mutable_field_type`; kept here (not imported from the
/// interpreter) to respect the phase-layering invariant — the interpreter is
/// downstream of the typechecker.
fn field_ty_is_interior_mutable(ty: &TypeExpr) -> bool {
    matches!(
        &ty.kind,
        TypeKind::Path(p)
            if matches!(p.segments.last().map(String::as_str), Some("Atomic") | Some("Mutex"))
    )
}

/// Returns `true` when `attributes` contains `#[repr(C)]` or
/// `#[repr(C, packed)]`. v1 unions accept only these two repr shapes
/// (transparent / packed-without-C / Rust-default / int-tagged
/// variants are rejected by the absence-of-`C` test). Used at union
/// declaration time to emit `E_UNION_REQUIRES_REPR` when no acceptable
/// repr attribute is present.
pub(super) fn has_repr_c(attributes: &[Attribute]) -> bool {
    for attr in attributes {
        if !attr.is_bare("repr") {
            continue;
        }
        for arg in &attr.args {
            if let Some(Expr {
                kind: ExprKind::Identifier(name),
                ..
            }) = &arg.value
            {
                if name == "C" {
                    return true;
                }
            }
        }
    }
    false
}

/// The head name of every `#[repr(...)]` argument — `C`, `transparent`,
/// `packed`, `align` (from `align(N)`), `i32`, … — across all `#[repr]`
/// attributes on an item. Used by the `#[repr(transparent)]` carrier-shape
/// validation to detect the attribute itself and its exclusivity with any other
/// repr. `align(N)` / `packed(N)` arrive as an `ExprKind::Call` whose callee is
/// the head identifier.
pub(super) fn repr_arg_head_names(attributes: &[Attribute]) -> Vec<String> {
    let mut names = Vec::new();
    for attr in attributes {
        if !attr.is_bare("repr") {
            continue;
        }
        for arg in &attr.args {
            match arg.value.as_ref().map(|e| &e.kind) {
                Some(ExprKind::Identifier(n)) => names.push(n.clone()),
                Some(ExprKind::Call { callee, .. }) => {
                    if let ExprKind::Identifier(n) = &callee.kind {
                        names.push(n.clone());
                    }
                }
                _ => {}
            }
        }
    }
    names
}

/// Returns `true` when `attributes` contains `#[derive(Display(snake_case))]`.
///
/// `pub(crate)` rather than `pub(super)` because CODEGEN needs the same
/// answer (B-2026-08-17-34): the interpreter honoured the flag and the
/// compiled backends did not, so `#[derive(Display(snake_case))] enum Mode {
/// FastPath }` printed `fast_path` under `--interp` and `FastPath` under
/// `karac build`. One implementation, consulted by both, is what keeps that
/// from drifting apart again.
/// Peel one layer of `ref` / `mut ref` off a PROBE argument's type, for the
/// assignability comparison only.
///
/// B-2026-08-15-22 established the rule for `Vec`/`VecDeque`'s `contains`: a
/// probe SCANS for its needle and never keeps it, so a borrowed needle is
/// exactly as usable as an owned one, and comparing the raw type rejects
/// `v.contains(s)` for an `s: ref String`. That fix was inlined at the two
/// sequence arms it was reported against, which left every other probe in the
/// stdlib comparing raw types and rejecting the same shape — `Set.contains`,
/// `SortedSet.contains`, both `remove`s, and both `binary_search`es, each one
/// specified in design.md as taking `val: ref T` / `needle: ref T`.
///
/// Naming the rule once is the point: the next probe method added to the
/// stdlib should reach for this rather than re-deriving the peel, and an
/// OWNING method (`Set.insert`, whose spec really is `val: T`) must NOT call
/// it — that distinction is the whole content of the rule.
pub(crate) fn peel_probe_ref(ty: &Type) -> Type {
    match ty {
        Type::Ref(inner) | Type::MutRef(inner) => (**inner).clone(),
        other => other.clone(),
    }
}

pub(crate) fn has_display_snake_case(attributes: &[Attribute]) -> bool {
    for attr in attributes {
        if attr.is_bare("derive") {
            for arg in &attr.args {
                if let Some(Expr {
                    kind:
                        ExprKind::Call {
                            callee,
                            args: call_args,
                            ..
                        },
                    ..
                }) = &arg.value
                {
                    if let ExprKind::Identifier(name) = &callee.kind {
                        if name == "Display" {
                            // Check for a single `snake_case` positional argument.
                            if let Some(first) = call_args.first() {
                                if let ExprKind::Identifier(flag) = &first.value.kind {
                                    if flag == "snake_case" {
                                        return true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

/// Normalize a function's inline generic-param bounds (`fn f[T: Hash + Eq]`)
/// into the where-clause representation (`WhereConstraint::TypeBound`),
/// merged with any existing where-clause constraints. Returns `None` when
/// there are no constraints from either source.
///
/// Used at FunctionSig construction (`src/typechecker.rs:6130` /
/// `src/typechecker.rs:6253`) so the call-site bound-discharge engine
/// (`discharge_type_bounds`) sees inline and where-clause bounds through
/// one uniform API.
///
/// Slice 0.a, sub-step 1 of monomorphized collections prereq
/// ([`phase-7-codegen.md`](../docs/implementation_checklist/phase-7-codegen.md)).
pub(super) fn normalize_bounds_into_where_clause(
    generic_params: &Option<GenericParams>,
    where_clause: &Option<WhereClause>,
) -> Option<WhereClause> {
    let mut constraints: Vec<WhereConstraint> = Vec::new();
    if let Some(ref gp) = generic_params {
        for param in &gp.params {
            if param.is_const || param.bounds.is_empty() {
                continue;
            }
            constraints.push(WhereConstraint::TypeBound {
                type_name: param.name.clone(),
                bounds: param.bounds.clone(),
                span: param.span,
            });
        }
    }
    if let Some(ref wc) = where_clause {
        constraints.extend(wc.constraints.iter().cloned());
    }
    if constraints.is_empty() {
        return None;
    }
    let span = where_clause
        .as_ref()
        .map(|wc| wc.span)
        .or(generic_params.as_ref().map(|gp| gp.span))
        .unwrap_or(Span {
            line: 0,
            column: 0,
            offset: 0,
            length: 0,
        });
    Some(WhereClause { constraints, span })
}

/// Where a cast of an open literal was met, so its `redundant_cast` /
/// `lossless_cast` is judged by the same rule once the literal has its
/// type ([`TypeChecker::open_number_casts`], B-2026-11-26-1).
#[derive(Clone, Copy, Debug)]
pub(super) enum OpenCastSite {
    /// The cast itself, with the slot it was checked against.
    Direct,
    /// An operator's operand, beside an operand of the cast's type.
    Operand { compare: bool },
    /// A library argument that takes an `i64`.
    I64Arg,
}

/// Mode for `closure_consumes_captured_non_copy`'s body walk: tracks
/// whether the current position is a Reading or Consuming context.
/// Mirrors `use_classifier::Mode` so the typechecker's capture-consume
/// detection lines up with the legacy ownership-side detector. Round
/// 12.44 (Step 2 — once-callability inference at construction).
#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) enum CaptureWalkMode {
    Reading,
    Consuming,
}

/// v2 core §5.10: which parts of an iterator chain's items are lent by the
/// collection it walks (see `TypeChecker::core_lent_items`).
pub(super) enum CoreLent {
    No,
    /// Lent by the source call at this span (`v.iter()`).
    Yes(crate::token::Span),
    Tuple(Vec<CoreLent>),
}

/// One `break`-target frame for the value-collecting walk
/// (design.md § `loop` type inference, § `break expr`).
///
/// Every construct a `break` can name pushes one: `loop`, `while`,
/// `while let`, `for`, and a labeled block. Before B-2026-08-24-10 only
/// labeled blocks did, so an unlabeled `break` matched nothing and the
/// value it carried was dropped on the floor — which is how a `loop`
/// came to type as `Never` no matter what it broke with.
#[derive(Debug)]
pub(super) struct BreakFrame {
    /// `Some(name)` for a labeled loop or labeled block; `None` otherwise.
    pub(super) label: Option<String>,
    /// Whether an UNLABELED `break` targets this frame. True for every loop
    /// form — design.md: "`break` exits the innermost loop" — and false for
    /// a labeled block, which is reachable only by name. This is precisely
    /// what stops a bare `break` inside a `while` nested in a `loop` from
    /// contributing its type to the OUTER loop's LUB.
    pub(super) unlabeled_target: bool,
    /// Whether a value-carrying `break` is legal here. `while` / `while let`
    /// / `for` are always `()` (design.md § `break expr`), so a non-unit
    /// value breaking out of one is a compile error, not a contribution.
    pub(super) accepts_value: bool,
    /// Value types of the `break`s that resolved to this frame.
    pub(super) values: Vec<Type>,
    pub(super) has_break: bool,
    /// The span of each of those `break`s, so a type that disagrees is
    /// reported at the `break` carrying it rather than at the loop.
    pub(super) value_spans: Vec<Span>,
    /// A `par for` body: `break` and `continue` may not cross out of it,
    /// nor target the `par for` itself (design.md § `par for`); `return`
    /// is an iteration's early exit (core semantics §11.7).
    pub(super) par_barrier: bool,
    /// A `par` block's branches: `break` and `continue` may not leave one,
    /// while `return` and `?` may (core-semantics.md §11.7). Never a
    /// target itself.
    pub(super) par_block: bool,
    /// The type the context wants of a `loop` checked against one
    /// (`let v: Vec[i64] = loop { break xs.collect(); }`): each `break`
    /// value is checked against it, as a block's tail is, so it reaches
    /// what only the context can type (kata 2596).
    pub(super) expected: Option<Type>,
}

impl BreakFrame {
    /// A `loop` frame: names unlabeled breaks and carries their values.
    pub(super) fn for_loop(label: Option<String>) -> Self {
        Self {
            label,
            unlabeled_target: true,
            accepts_value: true,
            values: Vec::new(),
            has_break: false,
            value_spans: Vec::new(),
            par_barrier: false,
            par_block: false,
            expected: None,
        }
    }

    /// A `while` / `while let` / `for` frame. It still catches unlabeled
    /// breaks — that is the whole point, so they do not leak outward — but
    /// rejects a value rather than collecting it.
    pub(super) fn for_valueless_loop(label: Option<String>) -> Self {
        Self {
            label,
            unlabeled_target: true,
            accepts_value: false,
            values: Vec::new(),
            has_break: false,
            value_spans: Vec::new(),
            par_barrier: false,
            par_block: false,
            expected: None,
        }
    }

    /// The branches of a `par` block, which no `break` or `continue` leaves.
    pub(super) fn for_par_block() -> Self {
        Self {
            label: None,
            unlabeled_target: false,
            accepts_value: false,
            values: Vec::new(),
            has_break: false,
            value_spans: Vec::new(),
            par_barrier: false,
            par_block: true,
            expected: None,
        }
    }

    /// A labeled block: reachable only by name.
    pub(super) fn for_labeled_block(label: String) -> Self {
        Self {
            label: Some(label),
            unlabeled_target: false,
            accepts_value: true,
            values: Vec::new(),
            has_break: false,
            value_spans: Vec::new(),
            par_barrier: false,
            par_block: false,
            expected: None,
        }
    }
}

pub(super) struct LocalTypeScope {
    pub(super) scopes: Vec<FxHashMap<String, Type>>,
    /// B-2026-09-27-69 — per scope, the names bound as a VIEW of a borrowed
    /// place under their element type: a bare `for` loop's element, which
    /// design.md types `ref T` but the checker binds as `T`. Kept beside
    /// `scopes` so a later `insert` of the same name (a shadowing `let`)
    /// clears the mark, and a pop drops it with its scope.
    views: Vec<FxHashSet<String>>,
    /// B-2026-10-13-6 — per scope, the names bound to `c.iter()` on a core
    /// collection, whose `next()` items are views as that call's are.
    /// Cleared like `views` by a shadowing `insert`.
    lent_iters: Vec<FxHashSet<String>>,
    /// B-2026-11-20-63 — per scope, outside the strict check, the names
    /// bound to an item lent by `.iter()` (a `for` loop's whole item, or an
    /// adaptor closure's item parameter), which this pipeline types as a
    /// `ref` of the item rather than marking a view. Cleared like `views`.
    lent_items: Vec<FxHashSet<String>>,
    /// Per scope, the names bound out of a bare (D5-borrowed) parameter, to
    /// that parameter's name: `r` in `let W { r, n } = w` or in a `match w`
    /// arm. Cleared like `views` by a shadowing `insert`.
    parts_of: Vec<FxHashMap<String, String>>,
    /// Per scope, the names bound by an explicit `ref name` pattern (not
    /// `mut ref name`), which the checker binds as `T` and marks a view. A
    /// tuple literal holds such a binding as the reference it is (core
    /// semantics §4.6, B-2026-11-06-4). Cleared like `views`.
    ref_patterns: Vec<FxHashSet<String>>,
    /// Per scope, on the MIR pipeline's typecheck (which marks no views),
    /// the names a pattern bound out of a bare parameter (B-2026-11-20-67).
    /// Cleared like `views`.
    borrowed_parts: Vec<FxHashSet<String>>,
    /// B-2026-12-24-8: inferred mutable bindings which copied a builtin
    /// Map Entry payload from its mut ref. Cleared on shadowing like views.
    entry_copies: Vec<FxHashSet<String>>,
    /// Per scope, the names bound to a value of proven path provenance
    /// (`env.temp_dir()`, `path.join(..)`), so `p.join(x)` on one is
    /// Rust's `Path::join`, not Python's `sep.join(text)`
    /// (B-2026-12-30-6). Cleared like `views`, and by an assignment
    /// whose value carries no such provenance.
    path_proven: Vec<FxHashSet<String>>,
}

impl LocalTypeScope {
    pub(super) fn new() -> Self {
        LocalTypeScope {
            scopes: vec![FxHashMap::default()],
            views: vec![Default::default()],
            lent_iters: vec![Default::default()],
            lent_items: vec![Default::default()],
            parts_of: vec![Default::default()],
            ref_patterns: vec![Default::default()],
            borrowed_parts: vec![Default::default()],
            entry_copies: vec![Default::default()],
            path_proven: vec![Default::default()],
        }
    }

    pub(super) fn push(&mut self) {
        self.scopes.push(FxHashMap::default());
        self.views.push(Default::default());
        self.lent_iters.push(Default::default());
        self.lent_items.push(Default::default());
        self.parts_of.push(Default::default());
        self.ref_patterns.push(Default::default());
        self.borrowed_parts.push(Default::default());
        self.entry_copies.push(Default::default());
        self.path_proven.push(Default::default());
    }

    pub(super) fn pop(&mut self) {
        self.scopes.pop();
        self.views.pop();
        self.lent_iters.pop();
        self.lent_items.pop();
        self.parts_of.pop();
        self.ref_patterns.pop();
        self.borrowed_parts.pop();
        self.entry_copies.pop();
        self.path_proven.pop();
    }

    pub(super) fn insert(&mut self, name: String, ty: Type) {
        if let Some(v) = self.views.last_mut() {
            v.remove(name.as_str());
        }
        if let Some(v) = self.lent_iters.last_mut() {
            v.remove(name.as_str());
        }
        if let Some(v) = self.lent_items.last_mut() {
            v.remove(name.as_str());
        }
        if let Some(v) = self.parts_of.last_mut() {
            v.remove(name.as_str());
        }
        if let Some(v) = self.ref_patterns.last_mut() {
            v.remove(name.as_str());
        }
        if let Some(v) = self.borrowed_parts.last_mut() {
            v.remove(name.as_str());
        }
        if let Some(v) = self.entry_copies.last_mut() {
            v.remove(name.as_str());
        }
        if let Some(v) = self.path_proven.last_mut() {
            v.remove(name.as_str());
        }
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name, ty);
        }
    }

    /// Mark the binding just inserted as an inferred copy of an entry payload.
    pub(super) fn mark_entry_copy(&mut self, name: &str) {
        if self.scopes.last().is_some_and(|s| s.contains_key(name)) {
            if let Some(copies) = self.entry_copies.last_mut() {
                copies.insert(name.to_string());
            }
        }
    }

    /// Look up the mark on the actual nearest binding, not a shadowed one.
    pub(super) fn is_entry_copy(&self, name: &str) -> bool {
        for (scope, copies) in self.scopes.iter().zip(self.entry_copies.iter()).rev() {
            if scope.contains_key(name) {
                return copies.contains(name);
            }
        }
        false
    }

    /// Mark `name`, already bound in the innermost scope, as a view.
    pub(super) fn mark_view(&mut self, name: &str) {
        if self.scopes.last().is_some_and(|s| s.contains_key(name)) {
            if let Some(v) = self.views.last_mut() {
                v.insert(name.to_string());
            }
        }
    }

    /// Mark `name`, already bound in the innermost scope, as bound by an
    /// explicit `ref name` pattern.
    pub(super) fn mark_ref_pattern(&mut self, name: &str) {
        if self.scopes.last().is_some_and(|s| s.contains_key(name)) {
            if let Some(v) = self.ref_patterns.last_mut() {
                v.insert(name.to_string());
            }
        }
    }

    /// Does `name` resolve to a binding marked by [`Self::mark_ref_pattern`]?
    pub(super) fn is_ref_pattern(&self, name: &str) -> bool {
        for (scope, marks) in self.scopes.iter().zip(self.ref_patterns.iter()).rev() {
            if scope.contains_key(name) {
                return marks.contains(name);
            }
        }
        false
    }

    /// Mark `name`, already bound in the innermost scope, as bound out of a
    /// bare parameter (B-2026-11-20-67).
    pub(super) fn mark_borrowed_part(&mut self, name: &str) {
        if self.scopes.last().is_some_and(|s| s.contains_key(name)) {
            if let Some(v) = self.borrowed_parts.last_mut() {
                v.insert(name.to_string());
            }
        }
    }

    /// Does `name` resolve to a binding marked by [`Self::mark_borrowed_part`]?
    pub(super) fn is_borrowed_part(&self, name: &str) -> bool {
        for (scope, marks) in self.scopes.iter().zip(self.borrowed_parts.iter()).rev() {
            if scope.contains_key(name) {
                return marks.contains(name);
            }
        }
        false
    }

    /// Does `name` resolve to a binding marked by [`Self::mark_view`]?
    pub(super) fn is_view(&self, name: &str) -> bool {
        for (scope, views) in self.scopes.iter().zip(self.views.iter()).rev() {
            if scope.contains_key(name) {
                return views.contains(name);
            }
        }
        false
    }

    /// Mark `name`, already bound in the innermost scope, as an item lent
    /// by `.iter()` (outside the strict check; see `lent_items`).
    pub(super) fn mark_lent_item(&mut self, name: &str) {
        if self.scopes.last().is_some_and(|s| s.contains_key(name)) {
            if let Some(v) = self.lent_items.last_mut() {
                v.insert(name.to_string());
            }
        }
    }

    /// Does `name` resolve to a binding marked by [`Self::mark_lent_item`]?
    pub(super) fn is_lent_item(&self, name: &str) -> bool {
        for (scope, items) in self.scopes.iter().zip(self.lent_items.iter()).rev() {
            if scope.contains_key(name) {
                return items.contains(name);
            }
        }
        false
    }

    /// Mark `name`, already bound in the innermost scope, as an iterator
    /// lent by a core collection's `iter()`.
    pub(super) fn mark_lent_iter(&mut self, name: &str) {
        if self.scopes.last().is_some_and(|s| s.contains_key(name)) {
            if let Some(v) = self.lent_iters.last_mut() {
                v.insert(name.to_string());
            }
        }
    }

    /// Does `name` resolve to a binding marked by [`Self::mark_lent_iter`]?
    pub(super) fn is_lent_iter(&self, name: &str) -> bool {
        for (scope, iters) in self.scopes.iter().zip(self.lent_iters.iter()).rev() {
            if scope.contains_key(name) {
                return iters.contains(name);
            }
        }
        false
    }

    /// Mark `name` as holding a value of proven path provenance (see
    /// `path_proven`), in the scope it resolves in.
    pub(super) fn mark_path_proven(&mut self, name: &str) {
        for (scope, marks) in self.scopes.iter().zip(self.path_proven.iter_mut()).rev() {
            if scope.contains_key(name) {
                marks.insert(name.to_string());
                return;
            }
        }
    }

    /// Drop `name`'s path-provenance mark, in the scope it resolves in:
    /// an assignment stored a value of no proven provenance in it.
    pub(super) fn unmark_path_proven(&mut self, name: &str) {
        for (scope, marks) in self.scopes.iter().zip(self.path_proven.iter_mut()).rev() {
            if scope.contains_key(name) {
                marks.remove(name);
                return;
            }
        }
    }

    /// Does `name` resolve to a binding marked by
    /// [`Self::mark_path_proven`]?
    pub(super) fn is_path_proven(&self, name: &str) -> bool {
        for (scope, marks) in self.scopes.iter().zip(self.path_proven.iter()).rev() {
            if scope.contains_key(name) {
                return marks.contains(name);
            }
        }
        false
    }

    /// Mark `name`, already bound in the innermost scope, as bound out of
    /// the bare parameter `param`.
    pub(super) fn mark_part_of(&mut self, name: &str, param: &str) {
        if self.scopes.last().is_some_and(|s| s.contains_key(name)) {
            if let Some(v) = self.parts_of.last_mut() {
                v.insert(name.to_string(), param.to_string());
            }
        }
    }

    /// The bare parameter `name` was bound out of, per [`Self::mark_part_of`].
    pub(super) fn part_of(&self, name: &str) -> Option<&str> {
        for (scope, parts) in self.scopes.iter().zip(self.parts_of.iter()).rev() {
            if scope.contains_key(name) {
                return parts.get(name).map(String::as_str);
            }
        }
        None
    }

    /// The scope depth `name` resolves at (0 is the outermost).
    pub(super) fn depth_of(&self, name: &str) -> Option<usize> {
        self.scopes.iter().rposition(|s| s.contains_key(name))
    }

    /// The depth of the innermost scope.
    pub(super) fn depth(&self) -> usize {
        self.scopes.len() - 1
    }

    pub(super) fn lookup(&self, name: &str) -> Option<&Type> {
        for scope in self.scopes.iter().rev() {
            if let Some(ty) = scope.get(name) {
                return Some(ty);
            }
        }
        None
    }
}

// ── Errors ──────────────────────────────────────────────────────

/// Whether `e` is a string literal, or a block, `if`/`else` or `match` each
/// of whose values is one (`if c { "x" } else { "y" }`): a `String` that
/// `: Str` on its binding would make a `Str` (B-2026-10-24-33).
fn str_literal_value(e: &Expr) -> bool {
    let block =
        |b: &Block| b.stmts.is_empty() && b.final_expr.as_deref().is_some_and(str_literal_value);
    match &e.kind {
        ExprKind::StringLit(_) => true,
        ExprKind::Block(b) => block(b),
        ExprKind::If {
            then_block,
            else_branch: Some(other),
            ..
        } => block(then_block) && str_literal_value(other),
        ExprKind::Match { arms, .. } => {
            !arms.is_empty() && arms.iter().all(|a| str_literal_value(&a.body))
        }
        _ => false,
    }
}

/// The message for two types that agree except for a numeric type nested
/// in them (`Map[i64, i64]` for a `Map[i64, u64]`, `(i64, i64)` for an
/// `(i64, i8)`), or `None` when they differ otherwise (B-2026-10-23-12).
fn nested_numeric_mismatch_message(expected: &Type, found: &Type) -> Option<String> {
    fn numeric(t: &Type) -> bool {
        matches!(t, Type::Int(_) | Type::UInt(_) | Type::Float(_))
    }
    // Same shape: `Err(())` where the shapes part, else the first nested
    // pair of distinct numbers (its wanted type), if any.
    fn first_number_diff(a: &Type, b: &Type, depth: usize) -> Result<Option<Type>, ()> {
        let all = |xs: &[Type], ys: &[Type]| {
            let mut first = None;
            for (x, y) in xs.iter().zip(ys) {
                let d = first_number_diff(x, y, depth + 1)?;
                first = first.or(d);
            }
            Ok(first)
        };
        match (a, b) {
            _ if a == b => Ok(None),
            (x, y) if numeric(x) && numeric(y) && depth > 0 => Ok(Some(x.clone())),
            (Type::Tuple(xs), Type::Tuple(ys)) if xs.len() == ys.len() => all(xs, ys),
            (Type::Named { name: n1, args: xs }, Type::Named { name: n2, args: ys })
                if n1 == n2 && xs.len() == ys.len() =>
            {
                all(xs, ys)
            }
            _ => Err(()),
        }
    }
    let peel = |t: &Type| match t {
        Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref().clone(),
        t => t.clone(),
    };
    let (want, have) = (peel(expected), peel(found));
    let number = first_number_diff(&want, &have, 0).ok()??;
    Some(format!(
        "expected '{}', found '{}': a number held inside a collection, an \
         `Option` or a tuple keeps its type, and nothing converts it in \
         place. Give the value its type where it is made: annotate the \
         binding (`let x: {} = ...`) or suffix the literal (`1{}`)",
        type_display(expected),
        type_display(found),
        type_display(&want),
        type_display(&number),
    ))
}

/// `text` with each whole-word `StringSlice` written `Str`, the name the
/// language gives the string view (design.md § Strings).
pub(crate) fn display_str_view(text: &str) -> std::borrow::Cow<'_, str> {
    const NAME: &str = "StringSlice";
    if !text.contains(NAME) {
        return std::borrow::Cow::Borrowed(text);
    }
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(NAME) {
        let before = &rest[..at];
        let after = &rest[at + NAME.len()..];
        let whole = !before.chars().next_back().is_some_and(word)
            && !after.chars().next().is_some_and(word);
        out.push_str(before);
        out.push_str(if whole { "Str" } else { NAME });
        rest = after;
    }
    out.push_str(rest);
    std::borrow::Cow::Owned(out)
}

#[derive(Debug, Clone)]
pub struct TypeError {
    pub message: String,
    pub span: Span,
    pub kind: TypeErrorKind,
    /// Lint name when this entry is a warning emitted via the lint
    /// machinery (e.g., `UnreachableArm` → `Some("unreachable_arm")`).
    /// `None` on hard errors and on warnings that don't yet route
    /// through a registered lint. Surfaced into the structured JSON
    /// diagnostic so `karac --output=json` consumers can filter,
    /// group, and route by lint name. Slice 7 of the lint-level
    /// entry — see `phase-5-diagnostics.md` § "Lint level attributes".
    pub lint_name: Option<String>,
    /// Machine-applicable fix-it edit when one is known. `None` when
    /// the diagnostic carries only a textual hint or none at all.
    /// Surfaced into the structured JSON diagnostic so
    /// `karac --output=json` consumers (IDEs, formatters) can apply
    /// the edit directly. `#[non_exhaustive]` slice 7 (the pattern
    /// and match variants of the cross-package family) is the first
    /// producer; the surface is intentionally minimal (one span +
    /// replacement) and grows when richer multi-edit fix-its land.
    /// See `phase-5-diagnostics.md` § `#[non_exhaustive]`.
    pub fix_it: Option<FixIt>,
    /// Diagnostic class for `karac explain --format=json` output —
    /// the broad-category label (`TYPE_MISMATCH`, `INVALID_CAST`,
    /// etc.) that machine consumers (LLM agents, IDE tooling) read
    /// to filter and route diagnostics. Auto-derived from `kind` at
    /// `type_error` construction time via
    /// `class_for_type_error_kind`; unmapped kinds default to `None`
    /// (which serialises as `OTHER` at the JSON-emit site). Line 619
    /// slice 2 — see `phase-5-diagnostics.md`.
    pub class: Option<crate::diagnostic_class::DiagnosticClass>,
    /// Display form of the *expected* type / shape at this
    /// diagnostic site, when the kind warrants the field. Populated
    /// by `type_error_with_types` for `TypeMismatch`-family kinds
    /// (assignment, branch arms, return values, function args).
    /// Surfaces in the `--output=json` / `--output=jsonl`
    /// diagnostic record's `expected` field so machine consumers
    /// don't have to parse it out of the prose message body. Line
    /// 619 slice 4.
    pub expected: Option<String>,
    /// Display form of the *got* / actual type at this diagnostic
    /// site. Mirror of `expected`. `None` when the kind doesn't have
    /// a meaningful "actual type" (e.g., wrong-number-of-args
    /// carries argument counts, not types) or when the call site
    /// hasn't been migrated to the typed-fields helper yet. Line
    /// 619 slice 4.
    pub got: Option<String>,
    /// Help text naming the edit that resolves the diagnostic, when the
    /// emitting site can name one but not apply it (an alternative, or a
    /// name the author chooses). Rendered as a `help:` line under the
    /// message and as the JSON record's `suggestion` (a `hints` entry).
    /// The message keeps the cause; this carries the remedy.
    pub help: Option<String>,
}

/// One machine-applicable fix-it edit attached to a `TypeError`.
/// Replacing the text covered by `span` with `replacement` produces a
/// program in which the diagnostic the fix-it accompanies is no
/// longer triggered. A zero-`length` span represents an insertion at
/// the byte offset (no original text is removed). Atomic — apply as
/// a single edit. `#[non_exhaustive]` slice 7 introduces the type.
#[derive(Debug, Clone, PartialEq)]
pub struct FixIt {
    pub span: Span,
    pub replacement: String,
}

impl FixIt {
    /// Whether this is a `Clone` fix rather than a `Copy` one; the `Copy`
    /// derive names `Clone` too (see `TextEdit::adds_clone`).
    pub fn adds_clone(&self) -> bool {
        self.replacement.contains("Clone") && !self.replacement.contains("Copy")
    }
}

/// A tuple literal's element, as `reject_borrowed_tuple_elements` reads it
/// (B-2026-11-09-96).
#[derive(Debug, Clone)]
pub(crate) struct TupleElem {
    pub span: Span,
    pub name: Option<String>,
    pub postfix: bool,
}

/// An unannotated `let` bound to a library iterator (see
/// `TypeChecker::iter_lets`).
#[derive(Debug, Clone)]
pub(crate) struct IterLet {
    /// The iterator's type, so a later binding of the same name is told
    /// apart.
    ty: Type,
    /// The bound name; `: Vec[T]` goes at its end.
    name: Span,
    /// The initializer's own span: the error is placed on it.
    init: Span,
    /// Whether it is used as a `Vec`, so the fix is offered at the end of
    /// the function.
    used: bool,
    /// The element a use wants when it is not the item (`String` pieces
    /// of a `Str` iterator); one such use decides for every use.
    want: Option<Type>,
}

/// An unannotated `let` whose value is a string literal, so a `String`
/// (design.md § String literals; see `TypeChecker::str_lit_lets`).
#[derive(Debug, Clone)]
pub(crate) struct StrLitLet {
    /// The bound name; `: Str` goes at its end.
    name: Span,
    /// Whether every value assigned to it is a string literal too, so
    /// declaring it `Str` is the whole fix.
    literal_only: bool,
    /// The errors reported where it is used as a `Str`, in order.
    uses: Vec<usize>,
}

/// An unannotated `let` whose value is a list literal, so a `Vec`
/// (design.md § Collection literals; see `TypeChecker::list_lit_lets`).
#[derive(Debug, Clone)]
pub(crate) struct ListLitLet {
    /// The bound name; `: Array[T, N]` goes at its end.
    name: Span,
    /// How many elements the literal lists, and as much again for its
    /// elements when they are list literals of one shape.
    shape: ListShape,
    /// Whether nothing else is assigned to it, so declaring it an `Array`
    /// is the whole fix.
    literal_only: bool,
    /// The errors reported where it is used as an `Array` of its length,
    /// in order, with the use's span (an argument checked twice leaves an
    /// index another error has taken since), and the `Array` type the
    /// first one wants.
    uses: Vec<(usize, SpanKey)>,
    want: Option<Type>,
    /// For `let b = a` of such a binding `a`, `a`'s name: `b` is the same
    /// `Vec`, and the `: Array[T, N]` goes on `a` (whose span `name` then
    /// is), from which `b` takes its type (kata 2851).
    copy_of: Option<String>,
}

/// The lengths of a list literal and, when its elements are list literals
/// of one shape, of theirs (`[[1, 0], [0, 1]]` is 2 of 2), so a nested
/// literal is offered the nested `Array` only when every length fits.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ListShape {
    len: usize,
    inner: Option<Box<ListShape>>,
}

impl ListShape {
    fn of(items: &[Expr]) -> ListShape {
        let shapes: Vec<Option<ListShape>> = items
            .iter()
            .map(|e| match &e.kind {
                ExprKind::ArrayLiteral(inner) if !inner.is_empty() => Some(ListShape::of(inner)),
                _ => None,
            })
            .collect();
        let inner = match shapes.first() {
            Some(Some(first)) if shapes.iter().all(|s| s.as_ref() == Some(first)) => {
                Some(Box::new(first.clone()))
            }
            _ => None,
        };
        ListShape {
            len: items.len(),
            inner,
        }
    }
}

/// Where a binding's integer type comes from an unsuffixed literal that
/// may keep the default `i64` (see `TypeChecker::literal_lets`).
#[derive(Debug, Clone)]
pub(crate) struct LiteralLet {
    /// The end of the bound name (`: T` goes there) or of the literal (a
    /// `T` suffix goes there).
    pub(crate) at: Span,
    /// Whether the fix is the literal's suffix rather than the binding's
    /// annotation: a tuple element's or a fill's literal is inline
    /// (design.md §8 Literal suffixes).
    pub(crate) suffix: bool,
    /// Whether the literal is the element of a fill, so a use reads it as
    /// `v[i]` rather than `v`.
    pub(crate) element: bool,
    /// The literal's type variable, while nothing has settled it (a tuple's
    /// literal is settled to `i64` when the tuple is built; a fill's under
    /// an unannotated `let` stays open for a use to fix, B-2026-11-08-57),
    /// and its value.
    pub(crate) var: Option<TypeVarId>,
    pub(crate) value: Option<i128>,
    /// The least of the literals the fix types together, when there are
    /// several (`for v in [10, -10, 5]`, whose first literal's suffix types
    /// the whole array): the fix is offered only when it fits too.
    pub(crate) low: Option<i128>,
    /// The binding to fix: the literal's own, or for a copy (`let y = x`)
    /// the one it copies.
    pub(crate) root: String,
    /// How many indexes a read takes to reach the literal: 1 for a fill's
    /// element (`v[i]` of `Vec.filled(n, 0)`), 2 for a fill of fills
    /// (`g[i][j]` of `Vec.filled(m, Vec.filled(n, 0))`), 0 for a binding's
    /// own literal and for a binding holding one element read out of a fill
    /// (`let k = g[i][j]`, kata 1139), which keeps `element` for the advice.
    pub(crate) depth: usize,
    /// For a tuple position's literal read through a collection or a
    /// tuple binding (`let nr = r + dirs[d].0`): the position, and whether
    /// the read indexes a collection of tuples, so the advice names the
    /// position rather than calling `dirs` itself an `i64`
    /// (B-2026-11-18-92).
    pub(crate) slot: Option<(usize, bool)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TypeErrorKind {
    TypeMismatch,
    UndefinedField,
    WrongNumberOfArgs,
    MissingField,
    ExtraField,
    NonExhaustiveMatch,
    NotCallable,
    NotAStruct,
    InvalidBinaryOp,
    InvalidUnaryOp,
    InvalidCast,
    ConditionNotBool,
    BranchTypeMismatch,
    ReturnTypeMismatch,
    InvalidTupleIndex,
    /// `s[i]` (scalar index) applied to a `String`. UTF-8 is
    /// variable-width, so `[]` would hide an O(n) scan; the spec
    /// rejects it in favour of `s.char_at(i)` / `s.bytes()[i]`
    /// (design.md § Character type). Run-fatal: the interpreter has no
    /// `Value::String[Value::Int]` lowering, so a downgrade-and-run
    /// would hit an `unreachable!` rather than emit a clean diagnostic.
    /// `ref <expr>` where `<expr>` is not an index into a sequence.
    ///
    /// v1 supports only `ref <seq>[i]` — the one shape BOTH backends alias
    /// identically (the interpreter binds `Value::ElemRef` over the
    /// container's `Arc`, codegen a pointer into the same buffer).
    ///
    /// Run-fatal, and that is the point: without it `karac run` executes a
    /// program `karac build` refuses, which is an acceptance divergence of
    /// exactly the kind this feature exists to remove. Measured before this
    /// kind existed — `let r = ref make()` printed `3` under the interpreter
    /// while failing to compile under codegen (B-2026-08-26-36).
    RefOperandUnsupported,
    /// v2 core §5.6 / §6.2: a write to a place while a `for` loop over it
    /// borrows it, through the same binding (E0516).
    BorrowConflict,
    /// v2 core §5.9: a write through a shared `ref` (E0517).
    WriteThroughSharedRef,
    /// v2 core §5: a result or stored view that borrows what it may not
    /// keep (E0509), as MIR borrowck reports it under `karac check`: an
    /// iterator's item borrowing the iterator itself, a view stored where
    /// its borrow is not kept (B-2026-11-10-7).
    BorrowOutlivesOwner,
    /// v2 core §3.2: a use of a place a move already took, found by the
    /// typechecker rather than the ownership pass (a `MutFn` local moved by a
    /// `let` or an `own` argument, B-2026-10-19-36). The same code as the
    /// ownership pass's, E0500 (B-2026-11-23-71).
    UseAfterMove,
    /// v2 core §9.6: a function value of a less permissive kind passed where
    /// a more permissive one is expected (a closure that mutates a capture
    /// where `Fn` is expected), or a `MutFn` called through a `ref` (E0518).
    FnKindMismatch,
    /// v2 core §9.6: the closure capture prefixes `own |x|`, `ref |x|` and
    /// `mut ref |x|` are removed; captures are inferred (E0519).
    CapturePrefixRemoved,
    /// v2 core: a library item the core removes: `collect_all` and
    /// `collect_all_vec` (§11.7), the free `spawn` (§11.1) (E0520).
    RemovedInCore,
    /// B-2026-10-20-8 — a library surface placed in the services track
    /// (M4a) that the v2 backends do not run yet: the TLS server and
    /// WebSocket.
    DeferredToM4a,
    /// B-2026-10-22-21 — a feature that goes to the archive with the legacy
    /// backend (M3) and returns on v2 on demand: GPU compute (`gpu.*`), the
    /// exported C ABI (`pub extern "C" fn`) and WASM exports (a `pub fn`
    /// tagged `#[target(wasm_browser)]` / `#[target(wasm_wasi)]`).
    ArchivedWithLegacy,
    /// B-2026-10-31-23 — a feature of a later track (design.md § Tracks)
    /// that the checker parses and the v2 backends do not run: a struct
    /// `invariant` / `impl invariant` (the verification track's contracts).
    DeferredToLaterTrack,
    /// B-2026-11-16-298 — a feature docs/deferred.md holds, which the parser
    /// reads and the checker refuses, each under its own code so `karac
    /// explain` reaches it from the JSON record: a `try` block
    /// (`E_TRY_BLOCK_NOT_IMPLEMENTED_YET`), a trait alias
    /// (`E_TRAIT_ALIAS_NOT_IMPLEMENTED_YET`), a type alias `impl Trait`
    /// (`E_TAIT_NOT_IMPLEMENTED_YET`) and an `effect group`
    /// (`E_DEFERRED_EFFECT_GROUP`), and a `layout` block
    /// (`E_DEFERRED_LAYOUT_BLOCK`, B-2026-11-16-257).
    DeferredTryBlock,
    DeferredTraitAlias,
    DeferredTait,
    DeferredEffectGroup,
    DeferredLayoutBlock,
    /// B-2026-08-26-15 — a `LazyLock.new` closure captured a function local.
    LazyLockRuntimeCapture,
    /// `let t = v[i]` / `x = v[j]` where the element type is not `Copy`.
    ///
    /// design.md § "The index operator (`expr[i]`)": `Index.index` is
    /// `fn index(ref self, idx) -> ref T`, so an index expression produces a
    /// BORROW. Binding it in value position reads THROUGH that reference and
    /// obeys the same rule as `*r` — it requires `T: Copy`. A container is not
    /// partially movable (there is no `Vec` with a hole in it), so moving an
    /// element out of a live container is not expressible.
    ///
    /// Run-fatal for the `ImplTraitMultipleWitnesses` reason: both backends
    /// previously ACCEPTED this and improvised DIFFERENT semantics for it — a
    /// swap written through index reads printed a different `Drop` sequence
    /// under `karac run` than under `karac build` (B-2026-08-26-21). Letting
    /// the interpreter keep running it would preserve exactly the divergence
    /// the rejection exists to remove.
    IndexMoveNonCopy,
    StringNotIndexable,
    /// `it[i]` applied to an `Iterator[T]` — the value `.chars()`,
    /// `.iter()`, `.map(...)` and friends return. An iterator is a lazy
    /// cursor, not a container: it has no positional storage to index, and
    /// design.md specs no indexable `Iterator`. Run-fatal for exactly the
    /// reason `StringNotIndexable` is: the interpreter has no
    /// `Value::Iterator[Value::Int]` lowering, so downgrading it would trip
    /// the `unreachable!` in `eval_expr.rs` instead of printing the
    /// diagnostic (B-2026-08-17-10).
    IteratorNotIndexable,
    /// `x[i]` where `x` is any other type with no index lowering — a
    /// struct, a bool, an integer, an `Option`, a closure. The index rule
    /// used to fall through to `Type::Error` SILENTLY for all of these, so
    /// `karac check` passed and the interpreter's `unreachable!` fired
    /// instead of a diagnostic. Run-fatal for the same reason as its two
    /// siblings above (B-2026-08-17-10).
    TypeNotIndexable,
    /// `x ?? fallback` where `x` is neither an `Option` nor a `Result`.
    /// `??` strips a wrapper, so an unwrapped operand has nothing for it to
    /// do. The rule used to accept `Option` only and fall through to a
    /// SILENT `Type::Error` for everything else — including the `Result`
    /// design.md specs — so `karac check` passed and each backend improvised
    /// (B-2026-08-17-27). Run-fatal for the same reason as the three
    /// not-indexable kinds: the evaluators lower `??` to `unwrap_or`, which
    /// has no meaning on an unwrapped receiver, so a downgraded error would
    /// reach them instead of being printed.
    NilCoalesceNotWrapped,
    /// `x?.f` where `x` is not an `Option`. `?.` is the short-circuiting
    /// form of member access, so a receiver that cannot be absent has
    /// nothing for it to do. The rule was a SILENT stub returning
    /// `Type::Error` — no diagnostic, so `karac check` passed on every `?.`
    /// program and the evaluators improvised (B-2026-08-17-28). Run-fatal
    /// for the same reason as its siblings: the interpreter's `?.` has no
    /// meaning on a non-`Option` receiver, so a downgraded error would reach
    /// it instead of being printed.
    OptionalChainNotOption,
    /// An `Atomic[T]` operation (`load` / `store` / `fetch_add` /
    /// `fetch_sub` / `fetch_and` / `fetch_or` / `fetch_xor` / `swap`) was
    /// called without its required explicit `MemoryOrdering` argument.
    /// Every atomic op is spec'd with an explicit ordering and has NO
    /// implicit-ordering form (deferred.md § Atomic Operations); codegen
    /// already rejected the implicit form, while the interpreter silently
    /// accepted it (ignoring the absent ordering) — a `run`/`build`
    /// divergence (B-2026-06-30-5). Run-fatal: leaving it soft would let
    /// `karac run`'s lenient path downgrade-and-execute a program that
    /// `karac build` rejects, re-opening the divergence this kind closes.
    AtomicMissingOrdering,
    /// `Atomic[T]` was constructed with an inner type `T` that cannot be
    /// atomically operated on. Per deferred.md § Atomic Operations, `T` must
    /// be an **integer, `bool`, or raw pointer** — the only types LLVM can
    /// lower to a single hardware atomic load/store/RMW. A non-eligible inner
    /// type (`String`, a struct, a tuple, a float, …) is rejected by codegen
    /// with an opaque LLVM module-verifier crash ("atomic load operand must
    /// have integer, pointer, or floating point type"), while the tree-walk
    /// interpreter silently accepts it (treating `Atomic[T]` as a transparent
    /// cell) — a straight `run`/`build` divergence, the same shape as
    /// `AtomicMissingOrdering`. Run-fatal: there is no atomic lowering for
    /// aggregate `T` to iterate toward, so downgrading would only re-open the
    /// divergence. (`Mutex[T]` is unrestricted — a lock guards any type — so
    /// this kind is `Atomic`-specific.)
    AtomicInvalidInnerType,
    /// `BufReader.new(r)` / `BufWriter.new(w)` (or `with_capacity`) over a
    /// value the buffered wrappers do not take: they wrap a `File` or a child
    /// process's pipe (docs/library/io.md § Buffered I/O). Run-fatal: the
    /// interpreter fails at the call, and a compiled build frees the value as
    /// a file (B-2026-11-10-14).
    BufferedIoInvalidSource,
    /// A `#[repr(transparent)]` carrier violates a shape rule (design.md §
    /// `#[repr(transparent)]` for distinct-type FFI). One kind for the whole
    /// family; the specific rule is named by the symbolic code embedded in the
    /// message (`E_REPR_TRANSPARENT_REQUIRES_SINGLE_FIELD` /
    /// `_REQUIRES_FIELD` / `_ENUM_NOT_SINGLE_VARIANT` / `_UNION_FORBIDDEN` /
    /// `_EXCLUSIVE` / `_REQUIRES_SIZED`), matching the `E_PTR_*` /
    /// `E_RAW_POINTER_*` code-in-message convention.
    ReprTransparentInvalid,
    /// An explicit enum discriminant declaration is invalid (design.md §
    /// Explicit Discriminants on Payload Variants). One kind for the whole
    /// family; the specific rule is named by the symbolic code embedded in the
    /// message (`E_NON_CONSTANT_DISCRIMINANT` / `E_PARTIAL_EXPLICIT_DISCRIMINANTS`
    /// / `E_DISCRIMINANT_OUT_OF_RANGE` / `E_DUPLICATE_DISCRIMINANT` /
    /// `E_PAYLOAD_DISCRIMINANT_REQUIRES_REPR`), matching the `E_REPR_TRANSPARENT_*`
    /// code-in-message convention.
    DiscriminantInvalid,
    /// A foreign-import signature names a type that has no C representation —
    /// today, a Kāra BORROW (`ref T` / `mut ref T`) in an `unsafe extern "ABI"`
    /// parameter or return position (design.md § FFI; § C-String Literals sets
    /// the handoff contract as `*const u8` + `.as_ptr()`). One kind for the
    /// family; the specific rule is named by the symbolic code embedded in the
    /// message (`E_EXTERN_REF_PARAM` / `E_EXTERN_REF_RETURN`), matching the
    /// `E_REPR_TRANSPARENT_*` code-in-message convention.
    ///
    /// Run-fatal, and not because codegen merely declines it: a `ref` to an
    /// UNSIZED type is a fat two-word `{ptr, len}` value, so passing one where
    /// the extern lowering expects a thin pointer produced a raw LLVM
    /// module-verification error rather than a diagnostic (B-2026-08-06-17).
    /// The interpreter cannot call foreign functions at all, so there is no
    /// downgrade-and-run path to preserve.
    ExternSignatureInvalid,
    /// A `#[repr(...)]` argument v1 does not have, or one the item kind does
    /// not take (design.md § `#[repr]`: ABI layout): an unknown name, an
    /// integer repr on a struct, or the deferred `packed` / `align(N)`
    /// (B-2026-11-14-39). Before, every one of them was accepted silently.
    ReprArgumentInvalid,
    /// A return-position `impl Trait` whose body yields two or more distinct
    /// concrete witness types (design.md § `impl Trait`: "one concrete return
    /// per monomorphization"). Codegen rejects it (no single type to
    /// monomorphize), while the interpreter runs it via dynamic dispatch and
    /// prints output `karac build` refuses to emit — a straight `run`/`build`
    /// divergence (B-2026-07-08-1), the same shape as `AtomicMissingOrdering`.
    /// Run-fatal: there is no `dyn Trait` fallback in v1 to iterate toward, so
    /// downgrading it would only re-open the divergence.
    ImplTraitMultipleWitnesses,
    LabelMismatch,
    NonContiguousLabels,
    InvalidPipePlaceholder,
    /// Call-site `mut` marker required but not written on a fresh binding
    /// passed to a `mut ref T` / `mut Slice[T]` parameter (design.md Part 1½).
    MissingMutMarker,
    /// Call-site `mut` marker written where it is not legal: either the
    /// parameter is not mutating, or the argument is already a mut-ref
    /// (e.g., forwarded binding, nested mut-ref return).
    InvalidMutMarker,
    /// 128-bit integer literal used (`123i128`, `0u128`). 128-bit integer
    /// types are not yet supported by the type system or codegen.
    UnsupportedNumericSuffix,
    /// A non-`pub` type appears in a `pub` signature position
    /// (function parameter/return, public struct field, public enum variant
    /// payload, public type alias, public constant). See design.md
    /// § Struct Field Visibility and § Three-level visibility. (CR-18.)
    PrivateTypeInPublicSignature,
    /// A field the reading module may not see: a default-visibility field
    /// from another package, or a `private` one from another directory
    /// (design.md §5 Structs, the three levels of §4 Visibility). Coded
    /// `E0111 PrivateItemAccess`, which §4 names for direct access to an
    /// invisible item (B-2026-11-04-46; it was coded E0221).
    PrivateFieldAccess,
    /// A method of an inherent impl the calling module may not see: a
    /// default-visibility one from another package, or a `private` one from
    /// another directory, as for a free function (design.md §4 Visibility,
    /// B-2026-11-25-54). Coded `E0111 PrivateItemAccess`.
    PrivateMethodAccess,
    /// A `ScopeLocal` marker-trait type (e.g. `TaskHandle[T]`) appears
    /// in an escape position — function return type, struct/enum field
    /// type, or as the argument to `Sender.send`. The handle is bound to
    /// the scope that created it and cannot be returned, stored, or sent
    /// across a channel. See design.md § ScopeLocal. (Phase 6 line 218
    /// slice 2.)
    ScopeLocalEscape,
    /// `x @ Some(y)` under an owned scrutinee where both the outer `x`
    /// (whole value) and an inner binding `y` (sub-field) are non-Copy
    /// by-move claims — the same heap content would be owned twice.
    /// See design.md § @ Bindings, "Owned scrutinee". (Phase 8 `@`
    /// binding semantics, slice 4.)
    AtBindingDoubleConsume,
    /// A generic type alias's use-site argument does not satisfy a trait
    /// bound declared on the corresponding alias parameter — e.g.
    /// `type Index[T: Eq + Hash] = HashMap[T, usize]` used as
    /// `Index[Vec[i32]]` where `Vec[i32]` is not `Hash`. Emitted by
    /// `lower_path_type` when resolving the alias. See design.md
    /// § Type Aliases (v60 item 50).
    TypeAliasBoundNotSatisfied,
    /// A range-pattern bound named by a path (`MIN_AGE..=MAX_AGE`) does not
    /// resolve to a module-level integer or char const — the path is
    /// unknown, names a non-const, or evaluates to a non-integer/char
    /// value. See design.md § Range Patterns (v60 item 51).
    RangePatternBoundNotConst,
    /// A panicking, heap-allocating operation appears under
    /// `panic_on_alloc_failure = false` (phase-8-stdlib-floor item 4) — a
    /// `Vec.push` / `String.push_str` / `Map.insert` / `Vec.with_capacity` /
    /// collection literal / f-string / `String` concatenation that may panic on
    /// allocation failure. The fix-it points at the `try_*` companion where one
    /// exists (item 2). See design.md § Fallible Allocation API and OOM Handling.
    PanickingAllocRejected,
    /// `#[derive(Clone)]` on a type whose synthesized `clone` reaches a
    /// panicking allocator under `panic_on_alloc_failure = false`
    /// (phase-8-stdlib-floor item 5). Suppressible with
    /// `#[allow(derive_clone_allocates)]`; the fix-it suggests a manual
    /// `try_clone`. See design.md § Fallible Allocation API and OOM Handling.
    DeriveCloneAllocates,
    /// A `mut` field of a `sync struct` / `sync enum` is declared with a type
    /// other than `Atomic[T]` or `Mutex[T]`. `sync struct` enforces concurrent
    /// safety structurally at the definition site: immutable fields are freely
    /// readable across tasks, but every `mut` field must be a concurrency
    /// primitive (`Atomic[T]` for lock-free, `Mutex[T]` for locked compound
    /// mutation). A bare `mut val: i64` is rejected. See design.md § Part 5b:
    /// Concurrent Shared Types (`sync struct`) > Field constraints. (Phase 6
    /// `sync struct` slice A.)
    ParFieldNotConcurrent,
    /// A method on a `sync struct` / `sync enum` declares a `mut self` receiver.
    /// `par` values are always Arc-allocated and may have multiple holders, so
    /// exclusive ownership (`mut self`) is never available — only `ref self`
    /// (and consuming `self`) are permitted. Exclusive mutation goes through
    /// `lock` blocks on `Mutex[T]` fields. See design.md § Part 5b > `ref self`
    /// receivers only. (Phase 6 `sync struct` slice A.)
    ParMutSelfReceiver,
    /// The target of a `lock IDENT [IDENT] { … }` is not a `Mutex[T]` binding.
    /// `lock` requires a `Mutex[T]` value (design.md § Standalone `Mutex[T]`
    /// values). (Phase 6 `Mutex`.)
    LockTargetNotMutex,
    /// Reassignment (`s.field = v`) of a field that is NOT declared `mut` on a
    /// `shared struct` / `sync struct`. Shared/par values are reference-semantic
    /// (RC/Arc), aliasable through many handles, so per-field `mut` is the
    /// declared write-permission: an immutable field may only be set in the
    /// constructing literal, never reassigned. Mirrors the interpreter's
    /// `write_shared_struct_field` runtime guard (whose error message this
    /// reuses verbatim) — promoting that runtime error to a compile error so
    /// `karac run`, `karac check`, and `karac build` agree at compile time
    /// rather than `build` silently accepting the mutation. Run-fatal: the
    /// write has no defined effect through the shared handle, so downgrading it
    /// to a warning under `karac run` would let the interpreter's defense-in-
    /// depth guard fire at runtime instead. See design.md § Shared Types.
    /// B-2026-06-30-3.
    SharedFieldNotMut,
    /// A refutable pattern (one that may not match all values) appears where
    /// only irrefutable patterns are allowed — function parameters, closure
    /// parameters, `let` bindings. Use `if let` or `match` for refutable cases.
    RefutablePattern,
    /// An enum-variant pattern (`Some(v)`, `Ok(e)`, `Color.Red`, or a bare
    /// unit-variant name like `None`) is matched against a scrutinee whose
    /// type provably cannot own that variant — a primitive, a struct, a
    /// structural aggregate, or an enum that does not declare the variant.
    /// Before this the typechecker silently bound the sub-patterns to
    /// `Type::Error` (and a bare unit-variant name was even mis-classified as
    /// a catch-all binding), so `karac check` accepted the program while the
    /// interpreter's structural matcher found no arm matched and hit an
    /// `unreachable!` (B-2026-07-17-6). Classified as a type mismatch; also
    /// used to suppress the redundant non-exhaustive diagnostic on the same
    /// poisoned match.
    PatternScrutineeMismatch,
    /// design.md §3 CN-2: a Type-class name bound by a refutable pattern
    /// (`Some(Val)`) whose scrutinee is not an enum declaring it. The
    /// resolver reports every other binding (`E0127`); this one waits for the
    /// scrutinee's type, since a bare name may be its variant
    /// (B-2026-11-06-18).
    BindingNameClass,
    /// `impl Foo for T` is missing a required `impl Bar for T` where `Bar` is
    /// a supertrait of `Foo`. See design.md § Trait Constraints (Supertraits).
    MissingSupertrait,
    /// A type argument does not satisfy the required trait bound (e.g. T in
    /// `SortedSet[T]` and K in `SortedMap[K, V]` must implement `Ord`; K in
    /// `Map[K, V]` must implement `Hash + Eq`).
    TraitBoundNotSatisfied,
    /// `T.method(...)` where T is a generic type parameter and two or more of
    /// its bound traits declare an associated function with that name. The
    /// programmer must use UFCS `Trait.method(...)` to disambiguate.
    AmbiguousAssocFn,
    /// `e.method(args)` where two or more user-impl candidates of the same
    /// priority tier survive method resolution on the receiver's type
    /// (typically two trait impls when no inherent matches; the
    /// inherent-beats-trait priority filter eliminates inherent-vs-trait
    /// ambiguity). The programmer must use UFCS `Trait.method(receiver, ...)`
    /// to disambiguate. Distinct from `AmbiguousAssocFn`, which targets the
    /// type-prefixed `T.method(...)` form on a generic type parameter.
    /// Slice 3 of the method-resolution CR — see
    /// `phase-4-interpreter.md` § "TypeChecker: implement full method
    /// resolution algorithm" item 4.
    AmbiguousMethod,
    /// A BARE enum-variant name in expression position that two or more
    /// USER-declared enums declare (`enum First { A }` + `enum Second { A }`,
    /// then `let x = A;`). B-2026-08-19-17. The programmer must qualify it
    /// (`First.A`).
    ///
    /// Deliberately NOT raised for the two collisions the language resolves on
    /// purpose: a user enum shadowing a stdlib/prelude one (the user tier wins,
    /// per B-2026-08-14-10's two-tier scan), and the builtin-pinned
    /// constructors `Some`/`None`/`Ok`/`Err` (the builtin wins, so a user enum
    /// cannot hijack a bare `None`). Only the user-vs-user tie-break — which
    /// falls out of that scan as alphabetical, and which nothing ever chose —
    /// is rejected.
    AmbiguousBareVariant,
    /// v2 core: an enum variant built with its bare name (`let p = B;`).
    /// A variant is built with its qualified name; only `Some`, `None`, `Ok`
    /// and `Err` are written bare (design.md § Enums, B-2026-10-22-46)
    /// (E0521).
    BareVariantConstructor,
    /// `redundant_suffix` lint (B-2026-08-20-36) — a numeric literal carries
    /// the suffix it would have had anyway. design.md § Numeric Semantics >
    /// Literal suffixes: "A suffix matching the default type (`42i64`,
    /// `3.14f64`) is valid but the compiler warns — suppressible with
    /// `#[allow(redundant_suffix)]`." The lint was registered from the start
    /// and never wired, so the spec sentence described behaviour that did not
    /// exist.
    RedundantSuffix,
    /// `redundant_cast` / `lossless_cast` lints (design.md § `as` casts): an
    /// `as` the program does not need, to the type its operand already has,
    /// or a lossless widening that happens implicitly where the cast stands.
    RedundantCast,
    /// `redundant_alias_bound` lint (design.md § Type aliases): a bound on an
    /// alias parameter that the aliased type already requires
    /// (`type Sk[T: Ord] = SortedMap[T, i32]`).
    RedundantAliasBound,
    /// `weak_read_unwrap` lint (design.md § Cycles and `weak`, Ergonomics):
    /// `.unwrap()` directly on a `weak` read (B-2026-11-04-80).
    WeakReadUnwrap,
    /// `prelude_shadow` lint (B-2026-08-27-15) — a user `struct`/`enum`
    /// declaration takes a prelude type's name. design.md § Module System
    /// states the warning as shipped behaviour: prelude names are NOT
    /// reserved, "though a lint warning flags the most-likely-unintended
    /// cases", and § Raw Pointer Construction leans on it to justify making
    /// `ptr` a shadowable prelude module name. The lint was described in three
    /// places and never existed, so the shadowing that reaches built-in paths
    /// keyed on the name arrived silently — the shape behind B-2026-08-02-13,
    /// B-2026-08-15-12 and B-2026-08-27-11.
    PreludeShadow,
    /// `module_mut_binding` lint (B-2026-08-21-2) — a module-level `let mut`
    /// binding under the default profile. design.md § Module-Level State >
    /// Profile gating gives `lib` (the default) a **Warning**, suppressible
    /// per-binding with `#[allow(module_mut_binding)]`. Registered from the
    /// start and never wired, so the spec table described a warning that
    /// never fired. Scoped to the DEFAULT profile exactly as the table words
    /// it: `embedded` permits the form outright (MMIO / DMA / static
    /// buffers), so it must stay silent there. The table's `app` row (a hard
    /// error) has no counterpart here because no `app` profile exists in
    /// `CompileProfile` yet — inventing one would fire beyond the documented
    /// trigger.
    ModuleMutBinding,
    /// `return_clause_on_fn` lint (B-2026-10-30-9) — a bare `dyn` or
    /// function return type with no clause of its own, followed by the
    /// function's clause, which leaves the returned value with every effect
    /// (design.md § `dyn Trait`).
    ReturnClauseOnFn,
    /// `later_track` lint (B-2026-11-01-41): a feature core-semantics §13
    /// takes out of the core (`#[gpu]`, `comptime` beyond `#[derive]`),
    /// which compiles and runs as ordinary code today.
    LaterTrack,
    /// One of the style lints (B-2026-11-05-31, `crate::style_lints`):
    /// `counter_while_loop`, `manual_compound_assign`, `needless_return`,
    /// `redundant_literal_method`, `redundant_ref_param`,
    /// `qualified_prelude_variant`, `unused_variable`. Reported after
    /// typechecking, from source text; the entry's `lint_name` says which.
    StyleLint,
    /// `unused_doc_comment` lint (B-2026-11-06-18): a `///` run that
    /// documents nothing, which design.md §3 Doc comments discards with a
    /// warning. The parser records each (`Program::discarded_doc_comments`).
    UnusedDocComment,
    /// `acronym_case` lint (design.md §3 CN-4, B-2026-11-16-260): a Type
    /// name with an acronym in capitals (`HTTPClient` for `HttpClient`).
    AcronymCase,
    /// Bare `method(args)` call appears in a synthesis position (no expected
    /// type) where the only candidate resolutions are trait associated
    /// functions. The typechecker cannot infer the target type — programmer
    /// must add a type annotation or use type-prefixed `T.method(...)`.
    CannotInferAssocFn,
    /// A once-callable closure (`OnceFn(...)` value, or a closure literal
    /// whose body consumes a captured owned non-Copy binding) is being
    /// assigned to a slot whose type is `Fn(...)` or `ref Fn(...)`. The slot
    /// promises repeatable invocation; the closure can only be called once.
    /// Round 12.45 (Step 3) — caller-side rejection of `OnceFn` at `Fn` /
    /// `ref Fn` parameter slots and any other Fn-shaped assignment boundary.
    OnceFnIntoFnSlot,
    /// `e.m(args)` where no candidate at any receiver level resolves to a
    /// method named `m`. Carries an optional `did you mean 'm2'?` tail when
    /// an edit-distance-≤2 candidate exists on the receiver type's impls.
    /// Method-resolution Step 7 — see phase-4-interpreter.md § TypeChecker:
    /// implement full method resolution algorithm.
    NoMethodFound,
    /// A match arm pattern is fully covered by an earlier (unguarded) arm,
    /// so its body can never execute. Emitted as a warning, not an error —
    /// codegen retains the arm. Reachability slice of the Maranget
    /// exhaustiveness upgrade (step 6).
    UnreachableArm,
    /// A `match` scrutinee is a bounded integer refinement (`type T = Base
    /// where self >= A and self <= B`) whose domain width `B − A` exceeds the
    /// finite-domain enumeration cap (1024), so exhaustiveness falls back to
    /// requiring a wildcard arm rather than enumerating the range. Emitted as
    /// a lint suggesting an `enum` for a domain that large. Design.md
    /// § Pattern Exhaustiveness — bounded integer ranges.
    RefinementDomainTooWide,
    /// A generic call's return type contains a `TypeParam(T)` that no
    /// argument or expected-type context pinned. Today the permissive
    /// `TypeParam` arm of `types_compatible` lets these silently flow
    /// through; this diagnostic surfaces them at the consuming context
    /// (currently: synthesis-mode `let` bindings without an annotation).
    /// Item 131 sub-step 2a.
    CannotInferTypeParam,
    /// Two impls would coexist on the same `(trait_name, target_type)`
    /// where one is generic-on-name (`impl Foo for Bar[T]`) and the other
    /// is specialized to a concrete instantiation (`impl Foo for
    /// Bar[i32]`), or both are specialized to the same concrete
    /// instantiation. v1 rejects the overlap at impl registration time
    /// rather than picking a winner at the call site (Rust-style
    /// specialization is post-v1). Theme-4 slice — see
    /// `phase-4-interpreter.md` § `impl Option[Ordering]` deferred entry.
    ConflictingImpl,
    /// A package's impl the orphan, blanket or inherent-impl rule refuses
    /// against the other packages of the build (design.md § Coherence;
    /// B-2026-11-17-36). Checked per module, at the package boundary.
    OrphanImpl,
    /// `#[non_exhaustive]` slice 4 — a cross-package consumer wrote a
    /// struct literal `Foo { ... }` (or an exhaustive struct pattern
    /// without `..`) against a `pub struct` defined in another package
    /// that carries the `#[non_exhaustive]` attribute. The defining
    /// package can add fields without breaking source compatibility,
    /// so consumers must construct via a public constructor (commonly
    /// `Foo.new(...)`) and pattern-match with `..` rest-binding.
    /// Same-package construction is unaffected — the diagnostic only
    /// fires at the cross-package boundary. See design.md
    /// § `#[non_exhaustive]` for Evolvable Public Types.
    NonExhaustiveCrossPackageLiteral,
    /// `#[non_exhaustive]` slice 5 — a cross-package consumer wrote a
    /// `match` on a `#[non_exhaustive]` enum without a wildcard arm.
    /// New variants may land without breaking source compatibility, so
    /// outside-package consumers cannot enumerate the current variant
    /// set exhaustively. Distinct from `NonExhaustiveMatch` (the
    /// strict variant-by-variant rule) because the wildcard requirement
    /// here is unconditional regardless of which variants are covered;
    /// same-package matches keep the strict rule.
    NonExhaustiveCrossPackageMatch,
    /// `#[non_exhaustive]` slice 4 pattern half — a cross-package
    /// consumer destructured a `#[non_exhaustive] pub struct` without
    /// a `..` rest-pattern. The defining package may add fields without
    /// breaking source compatibility, so the destructure must allow
    /// for them. Fix-it: insert `..` before the closing brace. Mirrors
    /// the literal-half rule (`NonExhaustiveCrossPackageLiteral`),
    /// applied at the pattern check site.
    NonExhaustiveCrossPackagePattern,
    /// Lint-level slice 4b follow-up — a `#[allow]` / `#[warn]` /
    /// `#[deny]` / `#[expect]` attribute named a lint that is not in
    /// the central registry (`crate::lints::STARTER_LINTS`). Routed
    /// through `type_lint_warning` with `lint_name = "unknown_lint"`
    /// so the same cascade walker that handles every other lint can
    /// suppress (`#[allow(unknown_lint, removed_lint)]`) or promote
    /// (`#[deny(unknown_lint)]`) it uniformly. Per design.md
    /// § Lint Level Attributes > Naming, *"code with
    /// `#[allow(removed_lint)]` continues to compile"* — the
    /// unknown name itself surfaces as a (suppressible) warning.
    UnknownLint,
    /// `#[deprecated]` slice 4 — a reference resolved to a symbol that
    /// carries a `Deprecation` payload (recorded in the resolver's
    /// symbol table by slice 3b). Routed through `type_lint_warning`
    /// with the `deprecated` lint name; the cascade walker (slice 4b)
    /// decides whether to suppress / warn / promote-to-error based on
    /// enclosing `#[allow(deprecated)]` / `#[warn(deprecated)]` /
    /// `#[deny(deprecated)]` / `#[expect(deprecated)]` attributes. The
    /// message surfaces the optional `note` / `since` fields when set.
    Deprecated,
    /// Phase-8 line 49 — use of an `#[unstable]`-annotated symbol.
    /// Emitted by [`Self::check_unstable_use_at`]; routed through
    /// the `unstable_api` lint so `#[allow(unstable_api)]` on the
    /// enclosing item suppresses, `#[deny(unstable_api)]` promotes
    /// to error, and the global `[lints].allow_unstable_api = true`
    /// in `kara.toml` suppresses build-wide.
    UnstableApi,
    /// `#[non_exhaustive]` slice 6 — a stdlib `pub enum` whose name ends
    /// in `Error` lacks `#[non_exhaustive]`. The attribute is what lets
    /// cross-package consumers' `match` arms include a wildcard so the
    /// stdlib can add new error variants in future versions without a
    /// source break. Routed through `type_lint_warning` with the
    /// `missing_non_exhaustive` lint name (registered `Deny`-by-default,
    /// see [`crate::lints::STARTER_LINTS`]) so the same cascade walker
    /// suppresses (`#[allow(missing_non_exhaustive)]` on the enum) and
    /// the rule does not fire on user code (the check site gates on
    /// `stdlib_origin`). See design.md § `#[non_exhaustive]` for
    /// Evolvable Public Types > "stdlib hygiene lint".
    MissingNonExhaustive,
    /// Lint-level slice 4b polish — the CLI was invoked with `-F NAME`
    /// (forbid mode for `NAME`) and the source carries an inner
    /// `#[allow(NAME)]`. Unlike the four lint-level attributes, this
    /// is a hard error: forbid mode is the CLI author's load-bearing
    /// guarantee that the lint cannot be silenced anywhere in the
    /// build. Emitted via `type_error` (not the cascade) so it cannot
    /// itself be suppressed. See design.md § Lint Level Attributes
    /// for the `-F` semantics; `E_FORBIDDEN_LINT_ALLOW`.
    ForbiddenLintAllow,
    /// Lint-level slice 5 — `#[expect(unfulfilled_lint_expectation)]`
    /// is rejected at typecheck pre-pass time as a hard error. The
    /// cycle would be inert (the `expect` would silence its own
    /// unfulfilled warning, which is itself the firing event that
    /// fulfils the expect), so the spec makes it an error: *"Reject
    /// `#[expect(unfulfilled_lint_expectation)]` with
    /// `error[E_EXPECT_ON_UNFULFILLED]` (would be circular)."*
    /// Emitted via `type_error` so it cannot itself be suppressed.
    /// `E_EXPECT_ON_UNFULFILLED`.
    ExpectOnUnfulfilled,
    /// Lint-level slice 5 — emitted at end of typecheck for every
    /// source `#[expect(NAME)]` whose named lint did not fire
    /// anywhere in the attributed scope. Routes through
    /// `type_lint_warning` with the `unfulfilled_lint_expectation`
    /// lint name (registered `Warn`-by-default in
    /// `crate::lints::STARTER_LINTS`), so `#[allow(unfulfilled_lint_expectation)]`
    /// suppresses uniformly. `W0249` (warning path);
    /// `#[deny(unfulfilled_lint_expectation)]` promotes to `E0249`.
    UnfulfilledLintExpectation,
    /// Slice 4 of design.md § Module-Level Bindings — the right-hand
    /// side of a module-level `let` / `let mut` is not a compile-time
    /// constant expression. Triggers on function calls (except the
    /// recognized special forms `LazyLock.new(|| ...)`, `OnceLock.new()`,
    /// `OnceCell.new()`, `Atomic.new(LITERAL)`, `Mutex.new(LITERAL)`),
    /// method calls, closures, control-flow blocks, heap-allocating
    /// collection literals (`Vec[...]`, `Map[...]`, `Set[...]`), and any
    /// other expression shape that requires runtime evaluation. Code
    /// `E_MODULE_BINDING_EFFECTFUL_INIT`.
    ModuleBindingEffectfulInit,
    /// Slice 4 of design.md § Module-Level Bindings (§1297) — the
    /// declared type of a module-level binding is `String`, which is
    /// heap-allocated and cannot live in the binary's read-only data
    /// segment. The fix-it directs the programmer to `StringSlice`.
    /// Code `E_MODULE_BINDING_HEAP_TYPE`.
    ModuleBindingHeapType,
    /// A module-level `let` or `let mut` under strict check
    /// (B-2026-10-22-8). design.md § Constants: `const NAME: T = e;` is the
    /// only value declared at module scope, and there are no mutable
    /// globals. A `let` whose initializer is already constant carries a
    /// fix-it to `const`. Code `E_MODULE_LET`.
    ModuleLet,
    /// Slice 5 of design.md § Module-Level Bindings — an assignment
    /// target identifier resolves to a module-level `let` binding
    /// (not `let mut`). Mirrors the ownership checker's local-binding
    /// `ReassignToImmutable` rule, but at the typechecker layer so the
    /// rule fires regardless of whether the pipeline reaches the
    /// ownership pass. Code `E_REASSIGN_TO_IMMUTABLE_MODULE_BINDING`.
    ReassignToImmutableModuleBinding,
    /// Phase 6 line 170 slice 3a — a `spawn(closure)` / `TaskGroup.spawn(closure)`
    /// call site captures a binding whose type reaches a cross-task-unsafe
    /// leaf (`Rc[T]`, `shared struct`, `shared enum`, `OnceCell[T]`, raw
    /// pointer) per the closed structural list in `src/cross_task_safe.rs`.
    /// Code `E_NOT_CROSS_TASK`.
    CrossTaskUnsafeCapture,
    /// A refinement type's `where` predicate uses a construct outside the
    /// allowed constraint language (design.md § Refinement Types >
    /// "Refinement constraint language"): a method call with arguments, a
    /// free-function call, a control-flow / block / closure expression, or
    /// any other shape that is not a pure expression over `self`, its
    /// fields, zero-arg `self` methods, constants, and arithmetic /
    /// comparison / boolean operators. Emitted at the `type Name = Base
    /// where <pred>` declaration site by `env_add_type_alias`.
    /// `E_INVALID_REFINEMENT_PREDICATE` (phase-9 line 25, step 1).
    InvalidRefinementPredicate,
    /// `fn main()` declares a return type outside the three the entry-point
    /// contract permits — `()` / `Unit`, `Result[(), E]`, or `ExitCode`
    /// (design.md § Entry Point). `E_MAIN_RETURN_TYPE` (phase-8 entry-point
    /// contract Slice C).
    MainReturnType,
    /// `fn main() -> Result[(), E]` where `E` does not implement `Display`.
    /// The runtime prints `Error: {e}` via `E`'s `Display` on the `Err`
    /// exit path, so the bound is checked at the entry-point boundary with
    /// an `impl Display for E` fix-it. `E_MAIN_ERR_NOT_DISPLAY` (Slice C).
    MainErrNotDisplay,
    /// `fn main` is `pub`, takes parameters, or is generic — design.md
    /// § Entry Point: "`main()` ... is never `pub`, takes no parameters".
    /// `E_MAIN_SIGNATURE` (B-2026-09-20-59).
    MainSignature,
    /// The left side of `=` or `op=` is not a place -- a call, a tuple, an
    /// operator expression -- so there is nothing to write into.
    /// `E_ASSIGN_TARGET_NOT_PLACE` (B-2026-10-04-61).
    AssignTargetNotPlace,
    /// An impl method declares a parameter, or its receiver, with a STRONGER
    /// mode than the trait method it implements: owned where the trait
    /// borrows, or `mut ref` where it takes `ref`. An impl may be weaker,
    /// never stronger (`docs/core-semantics.md` §4.7). Reported by `karac
    /// check` only while the v2 core is staged. `E0288`.
    ImplModeStrongerThanTrait,
    /// A plain pattern binding would move a non-`Copy` part out of a
    /// `shared` value or a type with a `Drop` body; it must be `ref name`
    /// (`docs/core-semantics.md` §3.7, §4.6). Reported by `karac check`
    /// only while the v2 core is staged. `E0289`.
    MoveOutOfNoMovePlace,
    /// A `#[gpu]`-annotated function uses a type that is not GPU-compatible
    /// — a heap-allocated type (`String`, `Vec[T]`, `Map`/`Set`, …), an
    /// RC/`shared` reference type (`shared struct`, `Rc[T]`, `Arc[T]`,
    /// `Weak[T]`), or an aggregate transitively containing one (e.g. a
    /// struct with a `String` field, `Option[String]`). The GPU subset is
    /// allocation-free and reference-free; the structural `GpuSafe` walk
    /// (FE-2) rejects these in the function's parameter / return / local
    /// types before codegen. See design.md § GPU Subset Constraints >
    /// `GpuSafe` trait. `E0801`.
    GpuNotSafe,
}

impl TypeErrorKind {
    /// Whether a type error of this kind is **run-fatal** — fatal even on
    /// `karac run`'s lenient script path, which otherwise downgrades hard
    /// type errors to `warning[typecheck]` and executes anyway (the
    /// phase-10 run-leniency decision, 2026-06-06; see the gate in
    /// `cli::cmd_run`).
    ///
    /// A run-fatal error is one with **no defined runtime semantics**: the
    /// interpreter/codegen would have to substitute a placeholder value
    /// (empty `String`, unchanged/zero int) and the program would emit
    /// silently wrong output at exit 0 — the worst failure mode, and the
    /// one the self-hosting dual-oracle agreement check is structurally
    /// blind to (B-2026-06-13-15). `karac check` / `karac build` already
    /// reject these; this brings `run` into line for exactly that class.
    ///
    /// Currently the **invalid-cast family** (`TypeErrorKind::InvalidCast`):
    /// `iN/uN → char` (`E_INT_AS_CHAR`), `iN/uN → bool` (`E_INT_AS_BOOL`),
    /// `f → bool` (`E_FLOAT_AS_BOOL`), `char → narrow int`
    /// (`E_CHAR_AS_NARROW_INT`), the pointer-provenance casts, and the
    /// refinement source mismatch — every cast the checker rejects has no
    /// well-defined `as` lowering, so running it is unsound. Also
    /// `TypeErrorKind::StringNotIndexable`: `s[i]` on a `String` has no
    /// `Value::String[Value::Int]` interpreter lowering, so downgrading it
    /// would trip an `unreachable!` instead of printing the diagnostic.
    /// `TypeErrorKind::IteratorNotIndexable` is the same case one type over:
    /// no `Value::Iterator[Value::Int]` lowering either, and it reaches the
    /// very same `unreachable!`.
    /// And `TypeErrorKind::SharedFieldNotMut`: reassigning a non-`mut` field
    /// of a `shared`/`sync struct` is a statically-decidable write-permission
    /// violation the interpreter only catches via a defense-in-depth *runtime*
    /// guard (`write_shared_struct_field`) that explicitly notes "the
    /// typechecker already rejects this". Keeping it run-fatal makes `run`
    /// reject at the same phase as `check`/`build` — a single compile-time
    /// source of truth — rather than letting `run` fall through to that
    /// runtime guard while `build` rejects statically.
    /// And `TypeErrorKind::AtomicMissingOrdering`: an atomic op called
    /// without its required `MemoryOrdering` is rejected by codegen but
    /// silently *accepted* by the interpreter (which ignores the absent
    /// ordering and produces output `karac build` refuses to emit) — a
    /// straight `run`/`build` divergence (B-2026-06-30-5). This is the one
    /// arity error that is *not* soft: there is no implicit-ordering form
    /// to iterate toward (the spec defines none), so downgrading it would
    /// only re-open the divergence rather than aid iteration.
    /// And `TypeErrorKind::ImplTraitMultipleWitnesses`: a return-position
    /// `impl Trait` returning 2+ distinct concrete witnesses is rejected by
    /// codegen but run by the interpreter via dynamic dispatch
    /// (B-2026-07-08-1) — the same straight `run`/`build` divergence as the
    /// atomic case, with no `dyn Trait` fallback to iterate toward in v1.
    /// Genuinely soft type errors (most mismatches, arity, exhaustiveness)
    /// keep downgrading so
    /// a script author can still iterate. The partition is intentionally
    /// narrow and additive: widen it only for kinds that *corrupt the run*,
    /// never for ones worth iterating through.
    pub fn is_run_fatal(&self) -> bool {
        matches!(
            self,
            TypeErrorKind::InvalidCast
                | TypeErrorKind::RefOperandUnsupported
                | TypeErrorKind::IndexMoveNonCopy
                | TypeErrorKind::StringNotIndexable
                | TypeErrorKind::IteratorNotIndexable
                | TypeErrorKind::TypeNotIndexable
                | TypeErrorKind::NilCoalesceNotWrapped
                | TypeErrorKind::OptionalChainNotOption
                | TypeErrorKind::SharedFieldNotMut
                | TypeErrorKind::AtomicMissingOrdering
                | TypeErrorKind::AtomicInvalidInnerType
                | TypeErrorKind::BufferedIoInvalidSource
                | TypeErrorKind::ImplTraitMultipleWitnesses
        )
    }
}

/// Map a `TypeErrorKind` to its broad-category `DiagnosticClass`
/// for `karac explain --format=json` output. Returns `None` for
/// kinds whose class hasn't been individually settled — the JSON
/// emitter renders `None` as `"OTHER"`, signalling a backfill
/// opportunity rather than an error. Line 619 slice 2 — adding new
/// classifications is purely additive; the mapping lives here
/// (next to the kind enum) so kind additions / renames force a
/// classification decision at the same edit site.
pub(crate) fn class_for_type_error_kind(
    kind: &TypeErrorKind,
) -> Option<crate::diagnostic_class::DiagnosticClass> {
    use crate::diagnostic_class::DiagnosticClass as DC;
    match kind {
        TypeErrorKind::TypeMismatch
        | TypeErrorKind::UndefinedField
        | TypeErrorKind::MissingField
        | TypeErrorKind::ExtraField
        | TypeErrorKind::NotCallable
        | TypeErrorKind::NotAStruct
        | TypeErrorKind::ConditionNotBool
        | TypeErrorKind::BranchTypeMismatch
        | TypeErrorKind::ReturnTypeMismatch
        | TypeErrorKind::ImplTraitMultipleWitnesses
        | TypeErrorKind::AtomicInvalidInnerType
        | TypeErrorKind::BufferedIoInvalidSource
        | TypeErrorKind::InvalidTupleIndex
        | TypeErrorKind::RefOperandUnsupported
        | TypeErrorKind::IndexMoveNonCopy
        | TypeErrorKind::StringNotIndexable
        | TypeErrorKind::IteratorNotIndexable
        | TypeErrorKind::TypeNotIndexable
        | TypeErrorKind::NilCoalesceNotWrapped
        | TypeErrorKind::OptionalChainNotOption
        | TypeErrorKind::LabelMismatch
        | TypeErrorKind::NonContiguousLabels
        | TypeErrorKind::PatternScrutineeMismatch
        | TypeErrorKind::OnceFnIntoFnSlot
        | TypeErrorKind::FnKindMismatch
        | TypeErrorKind::CapturePrefixRemoved
        | TypeErrorKind::RemovedInCore
        | TypeErrorKind::DeferredToM4a
        | TypeErrorKind::ArchivedWithLegacy
        | TypeErrorKind::DeferredToLaterTrack
        | TypeErrorKind::DeferredTryBlock
        | TypeErrorKind::DeferredTraitAlias
        | TypeErrorKind::DeferredTait
        | TypeErrorKind::DeferredEffectGroup
        | TypeErrorKind::DeferredLayoutBlock => Some(DC::TypeMismatch),

        // E0516 / E0517 are borrow rules (core-semantics §5.6, §5.9), not
        // type mismatches: `karac explain` describes them by this class
        // (B-2026-11-07-47).
        TypeErrorKind::BorrowConflict
        | TypeErrorKind::WriteThroughSharedRef
        | TypeErrorKind::BorrowOutlivesOwner => Some(DC::OwnershipBorrowConflict),
        TypeErrorKind::UseAfterMove => Some(DC::OwnershipMoveAfterUse),
        TypeErrorKind::WrongNumberOfArgs | TypeErrorKind::AtomicMissingOrdering => {
            Some(DC::WrongNumberOfArgs)
        }
        TypeErrorKind::NoMethodFound
        | TypeErrorKind::AmbiguousAssocFn
        | TypeErrorKind::AmbiguousMethod
        | TypeErrorKind::CannotInferAssocFn => Some(DC::NoMethodFound),
        TypeErrorKind::InvalidCast => Some(DC::InvalidCast),
        TypeErrorKind::InvalidUnaryOp | TypeErrorKind::InvalidPipePlaceholder => {
            Some(DC::InvalidUnaryOp)
        }
        TypeErrorKind::InvalidBinaryOp => Some(DC::InvalidBinaryOp),
        TypeErrorKind::TraitBoundNotSatisfied
        | TypeErrorKind::MissingSupertrait
        | TypeErrorKind::TypeAliasBoundNotSatisfied => Some(DC::TraitBoundNotSatisfied),
        TypeErrorKind::RefutablePattern => Some(DC::RefutablePattern),
        TypeErrorKind::CannotInferTypeParam => Some(DC::CannotInferTypeParam),
        TypeErrorKind::MissingMutMarker
        | TypeErrorKind::InvalidMutMarker
        | TypeErrorKind::AtBindingDoubleConsume => Some(DC::OwnershipBorrowConflict),

        // Lint-surfaced kinds — keep at `LintWarning` regardless of
        // underlying shape (the lint-emission helper sets this
        // explicitly; the mapping here covers direct calls to
        // `type_error` that route through these kinds).
        TypeErrorKind::UnreachableArm
        | TypeErrorKind::RefinementDomainTooWide
        | TypeErrorKind::UnknownLint
        | TypeErrorKind::Deprecated
        | TypeErrorKind::UnstableApi
        | TypeErrorKind::ForbiddenLintAllow
        | TypeErrorKind::ExpectOnUnfulfilled
        | TypeErrorKind::UnfulfilledLintExpectation
        | TypeErrorKind::RedundantSuffix
        | TypeErrorKind::RedundantCast
        | TypeErrorKind::RedundantAliasBound
        | TypeErrorKind::WeakReadUnwrap
        | TypeErrorKind::PreludeShadow
        | TypeErrorKind::ModuleMutBinding
        | TypeErrorKind::ReturnClauseOnFn
        | TypeErrorKind::LaterTrack
        | TypeErrorKind::StyleLint
        | TypeErrorKind::UnusedDocComment
        | TypeErrorKind::AcronymCase => Some(DC::LintWarning),

        // Kinds not yet individually classified — `Other` at the JSON
        // emit site. Backfill is incremental; each one is a small
        // follow-up commit naming the slot.
        TypeErrorKind::NonExhaustiveMatch
        | TypeErrorKind::AmbiguousBareVariant
        | TypeErrorKind::BareVariantConstructor
        | TypeErrorKind::UnsupportedNumericSuffix
        | TypeErrorKind::PrivateTypeInPublicSignature
        | TypeErrorKind::PrivateFieldAccess
        | TypeErrorKind::PrivateMethodAccess
        | TypeErrorKind::ConflictingImpl
        | TypeErrorKind::OrphanImpl
        | TypeErrorKind::NonExhaustiveCrossPackageLiteral
        | TypeErrorKind::NonExhaustiveCrossPackageMatch
        | TypeErrorKind::NonExhaustiveCrossPackagePattern
        | TypeErrorKind::MissingNonExhaustive
        | TypeErrorKind::ModuleBindingEffectfulInit
        | TypeErrorKind::ModuleBindingHeapType
        | TypeErrorKind::ModuleLet
        | TypeErrorKind::ReassignToImmutableModuleBinding
        | TypeErrorKind::ScopeLocalEscape
        | TypeErrorKind::ParFieldNotConcurrent
        | TypeErrorKind::ParMutSelfReceiver
        | TypeErrorKind::SharedFieldNotMut
        | TypeErrorKind::LockTargetNotMutex
        | TypeErrorKind::InvalidRefinementPredicate
        | TypeErrorKind::RangePatternBoundNotConst
        | TypeErrorKind::PanickingAllocRejected
        | TypeErrorKind::DeriveCloneAllocates
        | TypeErrorKind::MainReturnType
        | TypeErrorKind::MainErrNotDisplay
        | TypeErrorKind::MainSignature
        | TypeErrorKind::AssignTargetNotPlace
        | TypeErrorKind::ImplModeStrongerThanTrait
        | TypeErrorKind::MoveOutOfNoMovePlace
        | TypeErrorKind::CrossTaskUnsafeCapture
        | TypeErrorKind::LazyLockRuntimeCapture
        | TypeErrorKind::GpuNotSafe
        | TypeErrorKind::ReprTransparentInvalid
        | TypeErrorKind::DiscriminantInvalid
        | TypeErrorKind::ExternSignatureInvalid
        | TypeErrorKind::ReprArgumentInvalid
        | TypeErrorKind::BindingNameClass => None,
    }
}

impl std::fmt::Display for TypeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{}: {}",
            self.span.line, self.span.column, self.message
        )
    }
}

// ── Result ──────────────────────────────────────────────────────

/// Capture set for a single return-position `impl Trait` declaration —
/// slice 4 of the `impl Trait` epic. See [`TypeCheckResult::impl_trait_captures`]
/// for how the map is keyed and consumed.
///
/// **Type-parameter captures.** A type parameter name appears here when
/// it textually shows up in the return-type expression's trait args.
/// `fn make_iter[T](xs: Vec[T]) -> impl Iterator[Item = T]` captures `T`;
/// `fn count[T](xs: Vec[T]) -> impl Iterator[Item = i64]` does not.
///
/// **Input-borrow captures.** A `ref X` / `mut ref X` parameter name
/// appears here when the return-type expression contains a `ref` whose
/// elided source flows from that input. Today's elision is a simple
/// shape match: any `Ref`/`MutRef` occurrence inside the existential's
/// trait args triggers the capture of every `ref`-typed input parameter
/// (the design.md "single-ref-input → elide to that input" rule with the
/// conservative multi-input over-approximation). Bare-owned and shared
/// parameters never appear in this list — only their borrow regions are
/// at stake, and they don't have one.
#[derive(Debug, Clone, Default)]
pub struct ImplTraitCaptures {
    pub type_params: Vec<String>,
    pub input_borrows: Vec<String>,
}

/// `Default` yields an all-empty result — every field is a `HashMap` /
/// `Vec` / `HashSet`, each `Default` regardless of its element types. The
/// `karac test` JIT path uses it to lower a no-fixture synth `main` (which
/// needs no typecheck side-tables) without running the typechecker at all;
/// see `test_jit_dispatch::build_test_main_ir`'s `skip_typecheck` arm.
/// `Clone` is load-bearing for B-2026-08-22-6: `interpreter::user_hasher` leaks
/// one clone of the program and its side tables so a user-written hasher can be
/// executed from inside `MapData`, which has no interpreter and no way to reach
/// the live one. See that module for why a clone is the safe shape.
/// For each `(param, assoc)`, the bound trait of `param` that declares
/// `assoc` (`("T", "Output") -> "Add"` under `T: Add`). See
/// `TypeCheckResult::node_generic_frame_proj_traits`.
pub type ProjTraits = FxHashMap<(String, String), String>;

/// A `par` block written as statements (B-2026-11-16-182): the block, each
/// statement's start and its expression (a `let`'s value), and its tail,
/// with whether the tail is the tuple of the `let`s' names
/// (B-2026-11-16-252).
pub type ParStmtBranches = (Span, Vec<(usize, Span)>, Option<(Span, bool)>);

#[derive(Default, Clone)]
pub struct TypeCheckResult {
    /// Every impl the checker registered (user, library and baked), for
    /// editor completion: the methods a value's type offers.
    pub impls: Vec<env::ImplInfo>,
    /// `Type.method` for each of those methods that takes `self` and is not
    /// deprecated.
    pub receiver_methods: FxHashSet<String>,
    pub errors: Vec<TypeError>,
    /// Non-fatal diagnostics: typecheck-time signals that don't block
    /// later phases. Currently carries `UnreachableArm` from the Maranget
    /// reachability pass; future signals belong here too.
    pub warnings: Vec<TypeError>,
    pub expr_types: FxHashMap<SpanKey, Type>,
    /// Spans in [`Self::expr_types`] whose type has a CALLABLE `.clone()`.
    ///
    /// B-2026-09-03-26. The ownership pass's use-after-move hint (E0500) and
    /// its machine-applicable `.clone()` auto-fix both need to know whether
    /// the moved value can be cloned. That question is already answered
    /// authoritatively by `clone_receiver_self_type` — the very predicate
    /// method RESOLUTION consults — but it is env-aware (derives, `impl
    /// Clone`, user-declared `clone`) and so unreachable from `ownership.rs`,
    /// which holds only a `TypeCheckResult`. Rather than let the ownership
    /// pass carry its own list (it did, and the list was a fossil: it denied
    /// `.clone()` on `Option`, `Result`, `SortedSet`, `SortedMap` and every
    /// `#[derive(Clone)]` type), the answer is precomputed here so there is
    /// exactly ONE predicate and the two cannot drift apart — the same
    /// "one list" rule `impl_head_keeps_type_args` states.
    ///
    /// Note this is deliberately NOT `type_supports_clone`, the bound-side
    /// twin: that one admits `Result` halves codegen cannot deep-copy and
    /// rejects a `Vec` whose element lacks `Clone` even though `Vec.clone()`
    /// resolves. Only the method-side predicate matches what `.clone()` does.
    pub clonable_expr_spans: FxHashSet<SpanKey>,
    /// v2 core (strict commands only): expressions whose type is a local
    /// struct or enum that has no `.clone()`, no `Drop` body and only `Copy`
    /// fields, with the type's name and the edit that adds `#[derive(Copy)]`
    /// to its declaration. The ownership pass offers it as the fix for
    /// reusing a moved value of that type.
    pub copy_derivable_expr_spans: FxHashMap<SpanKey, (String, crate::resolver::TextEdit)>,
    /// The spans in [`Self::copy_derivable_expr_spans`] whose derive is only
    /// the first of several: the moved value's own type needs another derive
    /// after it (`Prog { ops: Vec[Op] }` derives `Copy` on `Op`, then `Clone`
    /// on `Prog`, B-2026-10-25-15).
    pub copy_derive_first_steps: FxHashSet<SpanKey>,
    /// Uses of a string-literal `let` that check offers `: Str` for. A `Str`
    /// is `Copy`, so a move of it that the ownership pass sees while it is
    /// still a `String` goes away with that fix (B-2026-10-25-19).
    pub str_retyped_uses: FxHashSet<SpanKey>,
    /// v2 core (strict commands only): the callee of each call of an
    /// `OnceFn` value. Calling one moves it (§9.6), and the ownership pass
    /// words a second call's E0500 by it.
    pub core_once_calls: FxHashSet<SpanKey>,
    /// Each `OnceFn` closure literal, by its span: the capture its body moves
    /// out and where, so a second call's E0500 names what made it `OnceFn`
    /// (design.md §7 Diagnostics; B-2026-11-04-67).
    pub once_closure_reasons: FxHashMap<SpanKey, (String, crate::token::Span)>,
    /// Each identifier that names a top-level function item (not a local).
    /// Its value has no environment, so it is `CrossTask` whatever its
    /// `Fn` type says; the auto-par safety sweep reads this
    /// (B-2026-11-01-26).
    pub fn_item_spans: FxHashSet<SpanKey>,
    /// v2 core (strict commands only): initializers of `let u = x;` where
    /// `x` is a `ref` binding. `ref T` is Copy (`docs/core-semantics.md`
    /// §1.1), so the read copies the reference and moves nothing; the
    /// pipeline drops a use-after-move whose consume site is one of these.
    pub core_ref_copy_spans: FxHashSet<SpanKey>,
    /// Each assignment statement whose target `E_ASSIGN_TARGET_NOT_PLACE`
    /// rejected, from the target's start to the value's end. The ownership
    /// pass reads such a statement as a plain move of every name on both
    /// sides, so the pipeline drops its errors there: they are a cascade of
    /// the place error, and `karac fix` applied their `.clone()` edits in
    /// place of the real one (B-2026-11-01-11).
    pub rejected_assign_spans: Vec<Span>,
    /// The nodes of [`Self::core_ref_copy_spans`]. Copies of one trait default
    /// body share their spans ([`Self::default_copy_spans`]), and only some
    /// copies may borrow there; the ownership pass asks each copy's own node
    /// (B-2026-10-28-11).
    pub core_ref_copy_nodes: FxHashSet<crate::ids::NodeId>,
    /// The `windows(k)` / `chunks(k)` calls on a `Vec` or `Slice` that an
    /// `.into_iter()` consumes straight away (B-2026-11-20-109): the
    /// `into_iter` is typed `SliceRuns[T]`, and lowering cuts the runs as
    /// they are asked for instead of collecting the `Vec[Slice[T]]`.
    pub lazy_run_calls: FxHashSet<crate::ids::NodeId>,
    /// v2 core: each `for` iterable that is an iterator value held in a
    /// local, which the loop consumes (B-2026-10-18-36): `for g in given` over
    /// `let given = a.split(",")`.
    pub core_consuming_for_iterables: FxHashSet<SpanKey>,
    /// v2 core (strict commands only): scrutinees whose pattern binds a
    /// non-`Copy` part by value. That moves the part out (§4.6), so the
    /// ownership pass treats the scrutinee place as consumed there.
    /// Each maps to the edits that make its moving bindings `ref`s, which
    /// is `karac fix`'s repair for a later use of the scrutinee.
    pub core_moving_scrutinees: FxHashMap<SpanKey, Vec<crate::resolver::TextEdit>>,
    /// Callee spans of calls to a local `MutFn` closure binding (design.md
    /// §7: calling one needs `let mut`). The ownership pass counts each as a
    /// write of the binding for `unused_mut` (B-2026-11-09-55).
    pub mut_fn_local_calls: FxHashSet<SpanKey>,
    /// Callee spans of calls to a `MutFn` held in a field or a collection
    /// (`(h.f)()`, `(fs[0])()`): the call writes the place (core-semantics
    /// §9.6), so the ownership pass asks its root's `let mut` and counts
    /// the call as a use of it (B-2026-11-13-3).
    pub mut_fn_place_calls: FxHashSet<SpanKey>,
    /// Spans of method calls the strict check reads as writing their
    /// receiver (`w.push_back(x)` on any library or program type). The
    /// ownership pass counts each as a write of the receiver's root for
    /// `unused_mut` (B-2026-11-09-55). The value is whether the method's
    /// own signature says so, rather than only its name; the `let mut` rule
    /// refuses the call on an immutable binding then (B-2026-11-09-101).
    pub receiver_write_calls: FxHashMap<SpanKey, bool>,
    /// v2 core (strict commands only): method receivers that are borrowed
    /// places (a `ref` parameter or binding, a view, a place reached through
    /// one or through a `shared` handle). A method taking `self` by value
    /// there moves out of a borrow (§3.7), which the ownership pass reports.
    pub core_borrowed_receivers: FxHashSet<SpanKey>,
    /// Of those receivers, the bare `for` elements, each with the point after
    /// the loop's iterable where `.into_iter()` makes the loop move its
    /// elements out (§4.6).
    pub core_for_into_iter_receivers: FxHashMap<SpanKey, Span>,
    /// Receivers of a `.raw()` typed as giving up an owned distinct wrapper
    /// over a non-`Copy` base (design.md § Distinct Types), so a use after
    /// it is told to keep the base (B-2026-11-18-17).
    pub distinct_raw_receivers: FxHashSet<SpanKey>,
    /// Of those receivers, a bare parameter itself (a function's, or an
    /// annotated closure's, which D5 reads as `ref`): its name, the point
    /// where `own ` makes it owned, and whether it is a closure's. Taking
    /// it `own` is the fix for a method that takes `self` by value
    /// (B-2026-10-29-45).
    pub core_own_param_receivers: FxHashMap<SpanKey, (String, Span, bool)>,
    /// Index reads that produce a fresh value rather than naming an element
    /// the container keeps (`Column[i]`, a `Map` index). Nothing is moved out
    /// of the container by taking them by value.
    pub core_fresh_index_reads: FxHashSet<SpanKey>,
    /// v2 core §9.3: closure expressions that escape (returned, stored, sent
    /// to a task, passed to an `escaping` parameter), keyed by span. They
    /// capture every place by move. Empty outside the strict commands.
    pub core_escaping_closures: FxHashSet<SpanKey>,
    /// The `unwrap()` text of each `.unwrap()` in the program's source whose
    /// receiver is an ordinary `Option` (not a `weak` read, which warns
    /// instead): where an editor offers the rewrite to `.expect("…")`
    /// (design.md §11 weak Ergonomics, B-2026-11-05-3).
    pub option_unwrap_sites: Vec<Span>,
    /// The start offset of each closure literal that writes a capture, a
    /// `MutFn` (§9.6), which the `Type` of a closure does not tell apart
    /// from an `Fn`: what an editor's hover renders (B-2026-11-20-58).
    pub mut_fn_closures: FxHashSet<usize>,
    /// Each `let` pattern's span and a name it binds as a view of a place
    /// the function does not own (core semantics §4.6), whose `Type` is the
    /// part's own (`R` where the binding is a `ref R`): what an editor's
    /// hover renders `ref R` (B-2026-11-20-60).
    pub core_view_lets: Vec<(Span, String)>,
    /// The closures in [`Self::core_escaping_closures`] that escape only by
    /// being returned from another closure (B-2026-10-26-9).
    pub core_closure_result_only: FxHashSet<SpanKey>,
    /// v2 core §9.1/§9.5: places a `TaskGroup.spawn` closure takes by move
    /// because they drop before the group, keyed by the closure's span, each
    /// with the group's name, whether the group is a parameter, and whether
    /// the "group" is a binding a plain closure is assigned to (`f = || ..`,
    /// which outlives the places declared after it, §9.1). Empty outside the
    /// strict commands.
    pub core_task_moved_captures: FxHashMap<SpanKey, Vec<(String, String, bool, bool)>>,
    /// Receiver `Vector[T, N]` type for each vector **instance**-method call
    /// (`reduce_*` / `dot` / `cross` / `select`), keyed by the method-call
    /// span, recorded as `(element, lane_count)`. A `MethodCall`'s span equals
    /// its receiver's span (the receiver `Expr.span` is cloned onto the call
    /// node), and the call node overwrites that span in `expr_types` with the
    /// method's *result* type — so a scalar-returning reduction (`reduce_sum`
    /// → `i32`) erases the receiver's vector type from `expr_types`. This
    /// side-table preserves it for the SIMD scalarization analysis
    /// (`simd_report`, phase-7-codegen.md line 308). Only resolved literal
    /// lane counts are recorded (symbolic const-generic lanes are skipped —
    /// they only arise pre-monomorphization and can't be classified per
    /// target).
    pub vector_method_receivers: FxHashMap<SpanKey, (Type, usize)>,
    /// Raw-pointer instance-method receiver pointee `TypeExpr`, keyed by
    /// the method-call span (additive-interop Slice 4 Path A). Because the
    /// parser sets `MethodCall.span == receiver.span`, the method's *result*
    /// type overwrites the receiver's `*T` entry in `expr_types` (`.read` →
    /// `T`, `.write` → unit), so a post-hoc sweep would lose the pointee
    /// codegen needs for GEP/load/store. Populated directly in
    /// `infer_method_call`; lowering folds it into `raw_pointer_pointee_types`
    /// so codegen's existing lookup resolves it. Same rationale as
    /// [`TypeCheckResult::vector_method_receivers`].
    pub pointer_method_receiver_pointees: FxHashMap<SpanKey, TypeExpr>,
    pub struct_info: FxHashMap<String, StructInfo>,
    pub enum_info: FxHashMap<String, EnumInfo>,
    /// Each impl's associated type bindings, keyed by (impl target name,
    /// associated type name), written in the target's own generic
    /// parameters (`impl[I: It] It for Tk[I] { type Item = I.Item; }` gives
    /// `("Tk", "Item") -> I.Item`). Generic associated types are left out.
    /// The MIR builder normalizes an instance's `Tk[Counter].Item` with it.
    pub impl_assoc_types: FxHashMap<(String, String), Type>,
    /// `impl_assoc_types` keyed by the impl's trait too, `(type, trait,
    /// assoc)`, with the impl's own [`ProjTraits`] for a projection in the
    /// binding (`type Output = W[T.Output]` under `impl[T: Add]`). A type
    /// with `impl Add` and `impl Mul` binds `Output` once per trait here
    /// (B-2026-10-18-1).
    pub impl_trait_assoc_types: FxHashMap<(String, String, String), (Type, ProjTraits)>,
    /// FFI union declarations (`union NAME { ... }`). Mirrors
    /// `struct_info` / `enum_info` shape. Consumed by `unsafe_lint`
    /// (slice 2a — `E_UNION_READ_REQUIRES_UNSAFE` field-read gate) and
    /// downstream phases that need to discriminate union types from
    /// regular structs (codegen lowering, follow-up use-site rules).
    pub union_info: FxHashMap<String, UnionInfo>,
    /// Derived traits for each `distinct type` declaration.
    pub distinct_type_traits: FxHashMap<String, FxHashSet<String>>,
    /// The traits that are `Copy` or have it among their supertraits, at
    /// any depth: an `impl Trait` value of one copies (design.md § `impl
    /// Trait`, B-2026-11-24-19).
    pub copy_traits: FxHashSet<String>,
    /// The base type of each `distinct type Name = Base`, by name.
    pub distinct_bases: FxHashMap<String, Type>,
    /// The type parameters of each generic distinct type, in order
    /// (B-2026-11-18-43).
    pub distinct_params: FxHashMap<String, Vec<String>>,
    /// For each `?` expression that requires cross-error-type conversion via
    /// `From`, the target error type's name. Interpreter / codegen consult
    /// this side-table to know whether to call `<target>.from(err)` on the
    /// propagated Err value.
    pub question_conversions: FxHashMap<SpanKey, String>,
    /// B-2026-08-27-1. A direct `T.from(x)` / `T.try_from(x)` call whose target
    /// has more than one impl of that conversion trait, keyed by the CALL span
    /// → the dispatch segment of the impl the ARGUMENT selected. Lowering
    /// rewrites the path head to it; without that the call reaches whichever
    /// impl happens to own the bare `T.from` symbol, which is nobody once the
    /// group is qualified.
    pub assoc_conversion_dispatch: FxHashMap<SpanKey, String>,
    /// For each `?` expression, the UNWRAPPED Ok/Some payload `TypeExpr` (what
    /// the `?` evaluates to). Written exactly once per `?`, by `resolve_question`
    /// — unambiguously the payload, never the `Result`/`Option` wrapper. Codegen's
    /// `reconstruct_question_ok_payload` reads it to rebuild a multi-word Ok
    /// payload of ANY shape, including a genuine nested `Option[T]`/`Result[T,E]`
    /// payload (`Result[Option[String], E]?`) that the span-colliding
    /// `enum_inst_type_exprs` recording can't distinguish from a mistakenly
    /// recorded wrapper (B-2026-07-13-19).
    pub question_ok_payload_types: FxHashMap<SpanKey, TypeExpr>,
    /// B-2026-07-31-20 — result type of each `with_provider[R](p, || ...)`
    /// call appearing as a `let` RHS, keyed by the CALL expression's span.
    /// A wp call has no callee fn whose declared return type codegen could
    /// consult, so an unannotated heap-typed binding (`let s = wp(..., ||
    /// { f"..." })`) never registered its String/Vec metadata and method
    /// dispatch on it loud-bailed. Codegen's Let arm treats an entry here
    /// as an implicit type annotation (the annotated form already works).
    pub wp_result_types: FxHashMap<SpanKey, TypeExpr>,
    /// `(trait_name, target_type_name)` pairs for every impl registered at
    /// typecheck time. The lowering pass consults this to decide whether a
    /// non-primitive operand has an applicable trait impl (e.g. user
    /// `impl Eq for MyStruct` drives `==` dispatch).
    pub trait_impls: FxHashSet<(String, String)>,
    /// `(target_type_name, method_name)` for every method a TRAIT impl block
    /// provides. `trait_impls` answers "is trait X implemented for T"; this
    /// answers "which method bodies did that impl actually supply", which is
    /// what operator lowering needs to pick a desugaring that lands on a body
    /// that exists (B-2026-08-26-10).
    ///
    /// The concrete need: `a < b` on a user type used to lower to `T.lt(a, b)`
    /// unconditionally, but `trait Ord` declares only `cmp` — so an idiomatic
    /// `impl Ord for T { fn cmp(...) }` produced a call to a method nobody
    /// wrote, and the program died with `path 'T.lt' has no interpreter
    /// evaluation rule`. Lowering now consults this table to emit
    /// `T.cmp(a, b).is_lt()` (design.md § Comparison Traits) when the impl
    /// supplies `cmp`/`partial_cmp`, and keeps the direct `T.lt(a, b)` form
    /// when the impl really does define `lt`.
    pub trait_impl_methods: FxHashSet<(String, String)>,
    /// [`Self::trait_impl_methods`] without the appended library's impls:
    /// the methods whose bodies the program wrote. The effect pass charges a
    /// built-in operation the written impls it reaches and looks through a
    /// library impl to its type arguments (`VecIter[Big]`'s `Clone` to
    /// `Big`'s).
    pub program_trait_impl_methods: FxHashSet<(String, String)>,
    /// Phase 7 user-`impl Drop` dispatch — Prereq.1 side-table.
    /// `type_name → "Type.drop"` for every `impl Drop for Type` block
    /// that passes `env_add_impl`'s focused signature validation
    /// (`E_DROP_SIGNATURE_INVALID`). Downstream phases (drop-glue
    /// emission in Prereq.2, scope-exit call placement in Prereq.3,
    /// interpreter parity in Prereq.4) read this map to discover
    /// which user types carry a Drop impl and to look up the bound
    /// method key inside `env.impls`. Empty for programs without any
    /// `impl Drop` blocks; presence is keyed on the target type's
    /// name (no generic-args specialization at v1 — Drop must
    /// register generically per type, matching the trait-coherence
    /// gate that already rejects generic-vs-specialized overlap).
    pub drop_method_keys: FxHashMap<String, String>,
    /// For each `x.into()` call resolved against an expected type, the target
    /// type's name. Lowering rewrites these to `Target.from(x)` — the `Into`
    /// blanket impl is not materialized in `env.impls`, it's purely a lowering
    /// rewrite backed by the `From` dispatch already in place.
    pub into_conversions: FxHashMap<SpanKey, String>,
    /// For each `x.try_into()` call resolved against an expected `Result[T, E]`,
    /// the target type's name (the `T` inside the Result). Lowering rewrites
    /// these to `Target.try_from(x)` — same desugar architecture as `into`.
    pub try_into_conversions: FxHashMap<SpanKey, String>,
    /// For each STRING-receiver `s.parse()` resolved against an expected
    /// `Option[T]` (T a numeric primitive), the target type's name. Lowering
    /// rewrites these to `T.parse(s)` — the existing type-receiver parse — so no
    /// new interp/codegen surface is needed. Same desugar architecture as `into`.
    pub parse_conversions: FxHashMap<SpanKey, String>,
    /// Enum names that derive `Display(snake_case)`. The interpreter uses
    /// this to convert variant names to `lower_snake_case` in `to_string()`.
    pub display_snake_case_enums: FxHashSet<String>,
    /// For each `MethodCall` expression, the canonical `Type.method` callee
    /// key — the same shape used in `EffectCheckResult.{inferred,declared}_effects`
    /// and in `Program.callee_effectful`. Lowering forwards this to
    /// `Program.method_callee_types` so codegen can narrow the par-branch
    /// cooperative-cancel check at instance method sites.
    ///
    /// Populated alongside the receiver-type dispatch in `infer_method_call`.
    /// Keyed by call-expression `SpanKey` (note: the parser sets
    /// `MethodCall.span == receiver.span`, so callers must not reuse
    /// `expr_types` for this purpose — a separate map avoids the
    /// return-type-overwrites-receiver-type race).
    pub method_callee_types: FxHashMap<SpanKey, String>,
    /// B-2026-10-14-30 — each binary expression the v2 pipelines dispatch
    /// to a user operator impl, by span, with its `Type.method` key, so the
    /// ownership pass reads the operands' modes off the method. Also each
    /// `?` whose error converts through a program `From` impl, with its
    /// `Type.from` key, which the effect checker charges (B-2026-11-04-18).
    pub user_operator_calls: FxHashMap<SpanKey, String>,
    /// B-2026-10-29-46 — of those, each whose type has more than one impl
    /// of the operator's trait with that method (`impl Add for Col` and
    /// `impl Add[Flags] for Col`), the chosen impl's own key,
    /// `Type.method#k` with `k` its place among them in source order, which
    /// the ownership pass keys the impl's modes by as well.
    pub user_operator_impls: FxHashMap<SpanKey, String>,
    /// B-2026-08-13-8. For a method call whose `(type-head, method)` pair has
    /// more than one non-generic impl, the RESOLVED impl's qualified dispatch
    /// segment. Both backends key their `Type.method` lookup off this instead of
    /// the receiver's head name, which is not an identity once two impls target
    /// two instantiations of one type. Resolution here already distinguished
    /// them (`impl_args_match` compares the args vector) — the only thing
    /// missing was a way to NAME the winner for the runtimes.
    pub method_impl_dispatch: FxHashMap<(SpanKey, String), String>,
    /// B-2026-10-28-17 — the UFCS calls, `Trait.method(x, ..)` and
    /// `Type.method(x, ..)` of a method that takes `self`, by call span, to
    /// the trait or type name.
    /// Typed as the receiver form `x.method(..)`, which `lowering` rewrites
    /// them into, so every later stage sees one spelling.
    pub ufcs_calls: FxHashMap<SpanKey, String>,
    /// design.md § `dyn Trait`: each expression that coerces into a `dyn`
    /// slot, to its own (concrete) type and the slot's (`dyn Trait`, `ref
    /// dyn Trait` or `mut ref dyn Trait`). The expression's node type stays
    /// concrete. Viewing an owned `dyn` is a plain borrow, not an entry.
    pub node_dyn_coercions: FxHashMap<crate::ids::NodeId, (Type, Type)>,
    /// B-2026-09-01-20 — the COMPLETED argument list for an instance-method
    /// call whose omitted arguments have declared defaults.
    ///
    /// The pre-resolve pass (`default_args`) fills a free function's and an
    /// associated function's calls directly, because their callee is named
    /// syntactically. A method's callee is named only through the RECEIVER, so
    /// nothing before this phase can pick the impl. This phase can: the fill is
    /// planned here, with the very same `try_fill` the other two spellings use,
    /// and `lowering::lower_program` splices it into the AST — before
    /// effectcheck, ownership, the interpreter and codegen, so every surface
    /// still sees one ordinary full-arity call rather than three hand-kept
    /// implementations of the same rule.
    ///
    /// Keyed by `(span, method)` like `method_impl_dispatch` above. What
    /// actually separates the links of a chain is the span's LENGTH, not the
    /// method name: the parser gives a `MethodCall` its receiver's OFFSET but
    /// its own extent, so `a.same().same()` measures as `(242, 15)` for the
    /// outer call and `(242, 8)` for the inner one — distinct `SpanKey`s, since
    /// `SpanKey` is `(offset, length)`. Verified by instrumentation on exactly
    /// that program, because the two links can carry DIFFERENT defaults
    /// (`A.same(k = 100)` returning a `B` whose `same` defaults `k = 200`), so
    /// a genuine key collision would silently apply one method's default to the
    /// other. The method name is kept in the key as belt-and-braces: an
    /// `(offset, length)` pair already names one expression.
    pub method_default_fills: FxHashMap<(SpanKey, String), Vec<crate::ast::CallArg>>,
    /// The same completed list by the call's `NodeId`, recorded only at a
    /// span copies of one trait default body share: each impl's copy of
    /// `self.inner().go()` may call a different `go`, with its own defaults
    /// (B-2026-11-23-8). Read through [`Self::method_default_fill`].
    pub node_default_fills: FxHashMap<crate::ids::NodeId, Vec<crate::ast::CallArg>>,
    /// The declared type of each `let x: T;`, keyed by the statement's
    /// `NodeId`: the node twin of `expr_types` at the name, which the copies
    /// of a trait default body two impls inherit share (B-2026-11-23-11).
    pub node_let_uninit_types: FxHashMap<crate::ids::NodeId, Type>,
    /// For every method call dispatched to a user `impl` with its own generic
    /// params, the impl's `T -> concrete` binding at that call site. Keyed by
    /// `(span, method)` for the same reason `method_impl_dispatch` above is:
    /// `MethodCall.span == receiver.span`, so a chained `a.inner().outer()`
    /// would let the outer link clobber the inner one's entry.
    ///
    /// The interpreter pushes this as a `type_subs_stack` frame around the
    /// method body. Only FREE-FUNCTION calls had such a frame before
    /// (`push_type_subs_for_call`, one call site), because an impl binds `T`
    /// from the RECEIVER's type args rather than from the call's arguments, so
    /// nothing reached `call_type_subs` and `resolve_type_param("T")` answered
    /// `None` for the whole body. Everything the tree-walk recovers through
    /// that stack was therefore skipped inside a generic impl method — the
    /// narrow-float rounding measured by B-2026-08-30-45's sibling
    /// B-2026-08-30-43, and the unsigned-integer reading of B-2026-08-31-12.
    pub method_impl_type_subs: FxHashMap<(SpanKey, String), FxHashMap<String, String>>,
    /// Call sites of a DIRECT iterator terminal on an iterable collection
    /// receiver (`v.sum()` / `.product()` / `.max()` / `.min()` with no
    /// `.iter()` hop), which `src/lowering.rs` rewrites into the canonical
    /// `.iter().<terminal>()` chain the backends implement.
    ///
    /// Keyed by [`SpanKey::for_method_call`] — the closing-paren span — NOT by
    /// the call's own span, which the parser sets equal to the receiver's, so
    /// every call in a chain would share one key (B-2026-08-11-19).
    pub direct_iter_terminals: FxHashSet<SpanKey>,
    /// MethodCall span → the receiver's type-PARAMETER name, recorded when the
    /// receiver types as a bare `Type::TypeParam` (`x.m()` where `x: T` inside
    /// a generic body). Distinct from `method_callee_types` (which records a
    /// CONCRETE `Type.method` key and skips type-param receivers). The
    /// interpreter resolves the recorded param name through its runtime
    /// type-subs stack to dispatch a bound-trait method on the concrete
    /// instantiation — needed because `Value::Int`/`Value::Float` are
    /// width-erased and cannot recover the declared width, and
    /// `expr_types[receiver.span]` is clobbered by the method's result type
    /// (the same `MethodCall.span == receiver.span` collision noted above).
    /// B-2026-07-03-24.
    pub method_typeparam_receiver: FxHashMap<SpanKey, String>,
    /// MethodCall span → the resolved `"Trait.method"` key when the receiver
    /// is a generic type parameter dispatched through a single trait bound
    /// (`a.cmp(b)` where `a: T`, `T: Ord`). Distinct from `method_callee_types`
    /// (which records a CONCRETE `Type.method` and is read by codegen/effects,
    /// so it must NOT carry a trait key). The ownership checker falls back to
    /// this so a `ref Self` trait-method PARAMETER is seen as a borrow, not a
    /// move — without it a user generic `fn min[T: Ord](a, b) { match a.cmp(b)
    /// { .. } }` was wrongly rejected with "value 'b' moved here" at the
    /// `a.cmp(b)` call (concrete-receiver calls resolved via `method_callee_-
    /// types` were fine). B-2026-07-08-6 secondary. Recorded only for the
    /// single-candidate case; an ambiguous/zero-bound call is an error already.
    pub method_typeparam_trait_key: FxHashMap<SpanKey, String>,
    /// MethodCall span → the arguments of the bound `method_typeparam_trait_key`
    /// names, in the trait's parameter order, when the trait is generic:
    /// `[f64]` for `x.conv()` under `X: Conv[f64]`. A type with two impls of
    /// one generic trait (`impl Conv[String] for i64`, `impl Conv[f64] for
    /// i64`) has the impl picked by them (B-2026-11-13-44).
    pub method_typeparam_trait_args: FxHashMap<SpanKey, Vec<Type>>,
    /// Call-expression span → the callee's `Fn(..)` `TypeExpr`, for every
    /// `Call` whose callee is a closure VALUE produced by a non-identifier
    /// place expression (a struct field `(h.f)(x)`, a Vec/array index
    /// `v[i](x)`, a tuple index `(t.0)(x)`, …). The parser sets a postfix
    /// expression's span to its root atom's span, so the `Call` node, its
    /// callee, and the root identifier all share one `SpanKey` — and the
    /// call's *result* type overwrites the callee's `Fn` type in `expr_types`
    /// (a `(h.f)(21)` callee ends up recorded as the result `i64`, not `Fn`).
    /// A dedicated map (same rationale as `method_callee_types`) preserves the
    /// callee signature so codegen can recover the env-first indirect-call ABI
    /// type for the fat-pointer call (B-2026-06-22-4). Lowering folds this into
    /// `Program.fn_value_typed_exprs`.
    pub fn_value_callee_types: FxHashMap<SpanKey, TypeExpr>,
    /// The parameter types of a call's callee when it is a function VALUE
    /// (a closure binding, a struct field, a value whose type parameter has
    /// a function-trait bound), keyed by the call's FIRST ARGUMENT's span.
    /// The ownership checker reads each parameter's `ref` / `mut ref` off it,
    /// so `(self.f)(x)` with `F: MutFn(ref T)` borrows `x` rather than moving
    /// it. The first argument's span is unique to its call, where the
    /// callee's span is shared with the call and any call it is the callee of.
    pub fn_value_param_types: FxHashMap<SpanKey, Vec<Type>>,
    /// Multi-edit repairs for type errors, keyed by the error's span, as the
    /// resolver's and ownership checker's `error_fix_diffs` are: `karac fix`
    /// applies each, and `--output=json` renders it as `fix_diff`.
    pub error_fix_diffs: FxHashMap<SpanKey, Vec<crate::resolver::TextEdit>>,
    /// A trait impl method's parameter that the trait's declaration
    /// borrows, keyed by the offset where `own ` would make the impl's
    /// owned: an impl may not take more than its trait (E0288), so `own`
    /// written there alone is undone by the next fix pass. The value is
    /// where `own ` goes on the trait's parameter, when the trait is this
    /// program's own and its parameter is bare; `None` when the trait's
    /// declaration cannot be fixed with it (B-2026-11-18-66).
    pub trait_locked_params: FxHashMap<usize, Option<usize>>,
    /// A fix whose premise is what a binding is: the offset of the error
    /// that carries it, and the offset of the binding it reads. `g[a] =
    /// list` offers `.clone()` because `list` borrows its value; a fix in the
    /// same round that rewrites `list`'s own `let` may make it own the value,
    /// so `karac fix` leaves this one for the next check (B-2026-11-21-47).
    pub fix_awaits_binding: FxHashMap<usize, usize>,
    /// The statement form of a `par` block refused under the core rules
    /// (§11.1), keyed by the error's span: the block, and each statement's
    /// start and its expression (a `let`'s value), when every statement is
    /// an expression or an unannotated `let`, for the CLI to turn into the
    /// comma form from the source text; and a tail that is the tuple of the
    /// `let`s' names, which the comma form gives as it is (B-2026-11-16-182).
    pub par_stmt_branches: FxHashMap<SpanKey, ParStmtBranches>,
    /// The STATIC TYPE of each `dbg(x)` argument, keyed by the ARGUMENT's span
    /// (B-2026-08-23-18).
    ///
    /// `dbg` renders its value through `Debug`, and codegen synthesizes a
    /// renderer from a `TypeExpr` — which it cannot recover from an arbitrary
    /// expression on its own (that is why `compile_print` is a long list of
    /// span-table special cases). The typechecker already computes this type to
    /// give `dbg` its identity rule, so it records it here rather than making
    /// codegen re-derive it. `lowering` converts each entry to a `TypeExpr` and
    /// forwards it as `Program::dbg_arg_type_exprs`.
    pub dbg_arg_types: FxHashMap<SpanKey, Type>,
    /// `impl Trait` slice 4 — per-existential capture set, keyed by the
    /// `SpanKey` of the `TypeKind::ImplTrait` AST node (same key shape
    /// used by [`Type::Existential::origin`]). For each return-position
    /// existential the entry records (a) the captured type-parameter
    /// names that appear in the return-type expression and (b) the names
    /// of `ref`/`mut ref` input parameters whose borrow flows into a
    /// `ref` in the return-type expression per design.md's elision rule.
    /// The ownership checker consumes this map to bound the existential's
    /// lifetime at call sites — a drop of any captured input while the
    /// returned existential is still bound fires the existing
    /// drop-of-borrowed diagnostic.
    pub impl_trait_captures: FxHashMap<SpanKey, ImplTraitCaptures>,
    /// MethodCall span → inner `TypeExpr` for `Option[T].unwrap`/`expect`
    /// and `Result[T, E].unwrap`/`expect` receivers. Populated by
    /// `infer_method_call` when the receiver type is `Option`/`Result` and
    /// the method is one of `unwrap`, `expect`, `is_some`, `is_none`,
    /// `is_ok`, `is_err` (the `is_*` arms record T for uniformity even
    /// though codegen only consumes the tag). Codegen consults this map
    /// to know the LLVM shape of the value to reconstitute from the
    /// Option/Result payload words. Keyed by MethodCall span (same key
    /// shape as `method_callee_types`); the receiver-span collision noted
    /// there does not apply here because we record the inner *element*
    /// type, not the receiver's whole type.
    pub method_unwrap_inner_types: FxHashMap<SpanKey, TypeExpr>,
    /// Per-`?.`-expression lowering facts: `(payload, member)` — the
    /// receiver `Option`'s inner `T`, and the member's type BEFORE
    /// flattening. Codegen lowers `a?.f` to the `match` it stands for and
    /// needs the first to type the synthesized binding and the second to
    /// decide whether the arm wraps or passes through (B-2026-08-17-28).
    pub optional_chain_lowering: FxHashMap<(SpanKey, String), (TypeExpr, TypeExpr)>,
    /// The ERR (`E`) sibling of `method_unwrap_inner_types`: populated for the
    /// Result forms of the closure combinators whose ABSENT-branch closure
    /// takes the `Err` value (`unwrap_or_else`/`map_or_else`/`or_else`,
    /// B-2026-07-14-6), so codegen can reconstruct `e` to feed that closure.
    /// Same keying (MethodCall span) and no-collision rationale.
    pub method_unwrap_err_types: FxHashMap<SpanKey, TypeExpr>,
    /// `MethodCall` span → the SCALAR element `TypeExpr` of a non-identifier
    /// (fresh-temp) `Vec`/`VecDeque` receiver, for element-type-aware read
    /// methods (`get`/`first`/`last`/`get_unchecked`/`contains`) that codegen
    /// services by materializing the temp into a synthetic local and
    /// re-dispatching through `compile_vec_method`. Same key shape /
    /// no-collision rationale as `method_unwrap_inner_types` (records the
    /// *element* type, not the receiver's whole type — `MethodCall.span ==
    /// receiver.span` holds the method's `Option[T]` *result* type). Scalar
    /// elements only: a heap element (`Vec[String]`) returns `Option[ref T]`
    /// aliasing the soon-freed temp buffer (general-owned-temp-tracking spike,
    /// slice 3b).
    pub temp_recv_elem_types: FxHashMap<SpanKey, TypeExpr>,
    /// B-2026-08-14-17 — the TENSOR type of an `Index` receiver, keyed by the
    /// RECEIVER's span. Needed because the parser stamps every postfix
    /// expression with its receiver's span, so an `Index` and its object share
    /// one key in `expr_types` and the index's ELEMENT type overwrites the
    /// object's `Tensor`. Codegen's `tensor_typed_exprs` is derived from
    /// `expr_types`, so `(t * 2)[0]` reached the binop lowering with no tensor
    /// entry and was compiled as SCALAR arithmetic on two pointers — while
    /// `let r = t * 2; r[0]`, whose spans do not collide, compiled fine. Same
    /// shape and same reason as `temp_recv_elem_types` (B-2026-07-20-2).
    pub tensor_index_recv_types: FxHashMap<SpanKey, Type>,
    /// B-2026-08-14-38 — the `Vec[T]` / `VecDeque[T]` type of an `Index`
    /// receiver that is a METHOD CALL (`v.clone()[1]`,
    /// `nums[1..3].to_vec()[0]`), keyed by the RECEIVER's span. The Vec twin
    /// of `tensor_index_recv_types`, and needed for the same reason: the
    /// parser stamps a postfix expression with its receiver's span, so the
    /// `Index` and its object share one key in `expr_types` and the index's
    /// ELEMENT type overwrites the object's `Vec` there. Codegen's
    /// identifier-keyed Vec dispatch can't see a nameless temporary either,
    /// so without this table `v.clone()[1]` fell to the generic tail and
    /// failed the build with "Index operator applied to non-array type"
    /// while `--interp` ran it — and `let c = v.clone(); c[1]`, whose spans
    /// do not collide and whose receiver is named, compiled fine.
    ///
    /// Recorded only for a directly-`Vec`-typed method result: a `ref Vec`
    /// return is `Type::Ref` and never matches, keeping borrows out of a
    /// path that frees the temporary.
    pub index_recv_vec_types: FxHashMap<SpanKey, TypeExpr>,
    /// The runtime discriminant surface of every C-LIKE (payload-free) enum:
    /// enum name → (repr type name, variant name → declared value in
    /// declaration order). B-2026-08-21-10.
    ///
    /// Published from the typechecker rather than recomputed per backend
    /// because a declared discriminant may be a constant EXPRESSION
    /// (`Audio = BASE + 1`), and the constant folding that resolves it already
    /// lives here — two independent folds is exactly how the interpreter and
    /// codegen would come to disagree about what `.discriminant()` answers.
    /// The repr name is the SOURCE spelling (`u8` / `i32` / …, `u32` when no
    /// `#[repr]` is declared), so both backends map it to their own type
    /// vocabulary. Payload-carrying enums are absent by construction —
    /// design.md § Enum Discriminant Runtime Surface excludes them at v1.
    pub enum_discriminants: crate::ast::EnumDiscriminantTable,
    /// Every `.discriminant()` call on a C-like enum with no `#[repr]`, with
    /// the enum's name: its value is compiler-chosen and may shift between
    /// versions, a local property and not a semver contract, which `karac
    /// explain` on the calling function says (design.md § Semver lock,
    /// B-2026-11-25-17).
    pub local_discriminant_calls: Vec<(Span, String)>,
    /// Sibling of `temp_recv_elem_types` for `Map`/`Set` fresh-temp receivers
    /// (`make_map().get(k)`, `make_set().contains(x)`): span of the MethodCall →
    /// the receiver's whole `Map[K, V]` / `Set[T]` `TypeExpr` (codegen needs K+V
    /// for `compile_map_method`, so a single element type doesn't suffice — and
    /// the `Map`/`Set` handle drop is classified from the full type). Separate
    /// table (not the Vec one) so a `Vec[Map[..]]` element type can never be
    /// mistaken for a Map *receiver*. Scalar K/V/elem only (general-owned-temp
    /// spike, slice 3d).
    pub temp_recv_mapset_types: FxHashMap<SpanKey, TypeExpr>,
    /// Sibling of `temp_recv_elem_types` for the element-agnostic read
    /// terminals `len` / `is_empty` / `count` on a fresh-temp `Vec` receiver
    /// (`mk().len()`, `Env.args().len()`): span of the MethodCall → the
    /// receiver's element `TypeExpr`. A SEPARATE table because the parser
    /// gives a MethodCall its receiver's span, so a whole chain shares one
    /// span key — reusing `temp_recv_elem_types` would let a chain's
    /// `get`/`first` record and its `len` record clobber each other, and the
    /// two consumers materialize DIFFERENT values (the get-family receiver vs
    /// the len-family receiver). Recorded only for heap-bearing elements
    /// (String / Vec[scalar] / user struct / user enum) — a scalar element
    /// needs no walk, the outer-buffer free is already complete
    /// (B-2026-07-31-43).
    pub temp_recv_len_elem_types: FxHashMap<SpanKey, TypeExpr>,
    /// Channel-op element types: span of a `Sender.send` / `Receiver.recv` /
    /// `Receiver.try_recv` MethodCall → the channel element `T` `TypeExpr`.
    /// Same key shape / no-collision rationale as `method_unwrap_inner_types`
    /// (records the element type, not the receiver's whole type). Drives
    /// codegen's `karac_runtime_channel_*` `elem_size` + out-slot shape.
    pub channel_elem_types: FxHashMap<SpanKey, TypeExpr>,
    /// Numeric iterator-terminal element types: span of an `Iterator.sum()` /
    /// `Iterator.reduce(f)` MethodCall → the yielded element `TypeExpr`
    /// (`i64` / `f64` / …). Codegen reads it to seed the fused-loop
    /// accumulator with a correctly-typed zero (`sum`) so the reassignment
    /// `acc = acc + x` type-checks for every numeric width, not just the
    /// unsuffixed-literal i64 default. Same key shape / no-collision rationale
    /// as `channel_elem_types` (records the element type; exactly one such
    /// terminal writes a given MethodCall span). B-2026-07-11-19.
    pub iter_terminal_elem_types: FxHashMap<SpanKey, TypeExpr>,
    /// `Iterator.fold(init, f)` MethodCall span → the ACCUMULATOR `TypeExpr`
    /// (the type of `init`, i.e. the fold's result type). Codegen desugars a
    /// heap-accumulator fold (`fold(String.from(""), |acc,x| f"…")`) into a
    /// synthetic `{ let mut __facc = init; for … { __facc = body }; __facc }`
    /// block AFTER typecheck, so those synthetic nodes carry no
    /// `pattern_binding_types` — the accumulator binding never registers as a
    /// tracked `String`/`Vec` and the Assign move-machinery (eager-free of the
    /// old buffer + f-string staging-slot suppression) is skipped, double-freeing
    /// the buffer. Codegen reads this to stamp an explicit type annotation on the
    /// synthetic `let`, restoring the tracking a hand-written loop gets for free.
    /// Same key shape / no-collision rationale as `iter_terminal_elem_types`.
    /// B-2026-07-13-18.
    pub iter_terminal_acc_types: FxHashMap<SpanKey, TypeExpr>,
    /// `TaskHandle[T].join()` MethodCall span → the result type `T`. Drives
    /// codegen's cross-task result-transfer sizing so a non-scalar spawn
    /// return (`Vec`/`String`/struct) round-trips through `join` intact
    /// instead of being read as `i64`-shaped bytes (garbage + trap).
    pub task_join_return_types: FxHashMap<SpanKey, TypeExpr>,
    /// `Stats.<fn>(xs, …)` Call span → the slice's element `TypeExpr`
    /// (`i64` or `f64`), recorded by `infer_stats_call` (S5 — the non-f64
    /// element axis). Codegen reads it to pick the element LLVM type for
    /// the reduction; missing (older recorded programs / typecheck errors)
    /// defaults to `f64`. The interpreter reads the ARG expression's type
    /// from `expr_types` instead, so this table is codegen-only.
    pub stats_elem_types: FxHashMap<SpanKey, TypeExpr>,
    /// `gpu.dispatch(kernel, buffer)` kernel-argument span → the WGSL
    /// compute shader `gpu_wgsl::emit_kernel` generated from the `#[gpu]`
    /// kernel (spike slice-0c). The typechecker validates the kernel + buffer
    /// and bakes the shader text here; codegen reads it as a plain-data hint
    /// (preserving the codegen-containment invariant — `gpu_wgsl` imports
    /// `ast`, so the emit happens outside `codegen.rs`). The interpreter needs
    /// no entry — it runs the kernel element-wise on the CPU. Keyed on the
    /// kernel argument's span (a leaf, never aliased by the outer call span).
    pub gpu_dispatch_wgsl: FxHashMap<SpanKey, String>,
    /// Buffer-argument spans of `gpu.<reduce>` calls over an INTEGER element
    /// type, mapped to that type's spelling. Codegen reads it to pick the
    /// checked integer runtime entry point (which can trap on overflow) over
    /// the float one, and to zero- vs sign-extend the 32-bit result.
    pub gpu_reduce_int_elems: FxHashMap<SpanKey, String>,
    /// Buffer-argument spans of a `gpu.<reduce>` call over ONE FIELD of a
    /// RESIDENT `GpuBuffer[S]` — `gpu.sum(buf.mass)` — mapped to
    /// `(struct name, field name)` (GPU-SLIP-4b-3).
    ///
    /// The field's physical position is deliberately NOT resolved here.
    /// Turning a field name into `(group, stride, offset)` needs the
    /// `SoaLayout` for `S`, which lives in codegen and carries an inkwell
    /// type, so the typechecker records the NAME and codegen resolves it —
    /// which is also the only place that already computes the identical
    /// `group_strides` / `field_src` descriptors for `gpu.upload`. Recording a
    /// name rather than an offset keeps one layout authority instead of two
    /// that can drift.
    pub gpu_resident_field: FxHashMap<SpanKey, (String, String, bool)>,
    /// Bare-call dispatch resolutions: span of a `Call(Identifier(name))` →
    /// resolved target type name (e.g. `"Wrapper"`). Populated when expected-
    /// type inference resolves a bare associated-function call to a concrete
    /// type. Lowering rewrites the call to `Target.name(args)` so the
    /// interpreter / codegen dispatches via the existing impl table without
    /// further special-casing.
    pub bare_assoc_fn_targets: FxHashMap<SpanKey, String>,
    /// Call-expression spans for `Call(Path([X, method]))` shapes the
    /// typechecker dispatched as method calls on a value binding (local-scope
    /// or module-binding/const). The parser greedily wraps `X.method(args)`
    /// in `Call(Path)` when `X` starts uppercase (see `src/parser/exprs.rs`
    /// 1298–1326's "Type/Const-class idents root a path here" rule); the
    /// parser cannot tell at parse time whether the leading segment is a
    /// type or a value, so the typechecker disambiguates against the env
    /// and re-routes through `infer_method_call` when it resolves as a
    /// value. Lowering consults this set and rewrites the AST node to
    /// `MethodCall(Identifier(X), method, args)` so downstream phases
    /// (effect, ownership, codegen) see the uniform method-call shape and
    /// don't need their own type-or-value disambiguation. Keyed by the
    /// `Call` expression's span.
    pub path_call_method_dispatch: FxHashSet<SpanKey>,
    /// Per-call-site generic-param substitutions: call-expression span → name
    /// → resolved type name. Concrete entries (`"Wrapper"`) come from the
    /// typechecker's solver; abstract entries (`"T"`) propagate the caller's
    /// generic binding and are resolved against the runtime substitution
    /// stack at execution time. Consumed by the interpreter to dispatch
    /// `T.method()` calls inside generic function bodies.
    /// Spans of expressions that touch a `weak T` CONTAINER ELEMENT — the
    /// `Vec.push(..)` method-call spans that store one, and the `Index` spans
    /// that read one back. B-2026-08-08-14.
    ///
    /// Plain-data side channel for the INTERPRETER, which models `weak` per
    /// struct FIELD (dedicated maps on `SharedStructInner`, upgraded at the
    /// field-read site) and has no static element type of its own to consult.
    /// Codegen needs neither set — it reads the element `TypeExpr` directly —
    /// so this exists to keep the two backends agreeing rather than to inform
    /// lowering.
    /// B-2026-08-14-3 — spans of `x as T` expressions whose SOURCE type is an
    /// unsigned integer, so codegen's widening lane picks zext over sext.
    ///
    /// A dedicated table rather than an `expr_types` read, because the parser
    /// gives a `Cast` its operand's span verbatim: the cast's own target type
    /// is the last write at that key, and the operand's type is unrecoverable
    /// from it. Same collision `vector_method_receivers` exists to work around,
    /// and the same remedy.
    /// B-2026-08-14-6 — spans of expressions that sit in a FLOAT-typed slot
    /// while being an INTEGER themselves, i.e. the implicit int-to-float
    /// widening applies to them.
    ///
    /// Plain-data side channel for the INTERPRETER, which stores a container's
    /// elements as whatever `Value` the argument evaluated to and has no
    /// declared element type of its own to consult — the same wall
    /// `weak_elem_store_sites` exists for, and recorded the same way. Codegen
    /// needs none of it: it has `elem_ty` in hand at every one of these sites.
    ///
    /// Recorded broadly (every `check_expr` boundary plus the container-element
    /// checks that do not route through one) and consumed NARROWLY — only at
    /// the container store/probe sites listed in the fix. A span in this set is
    /// a fact about the program, not an instruction to convert.
    pub float_coerced_arg_sites: FxHashMap<SpanKey, types::FloatSize>,
    pub cast_source_unsigned: FxHashSet<SpanKey>,
    pub weak_elem_store_sites: FxHashSet<SpanKey>,
    pub weak_elem_read_sites: FxHashSet<SpanKey>,
    pub call_type_subs: FxHashMap<SpanKey, FxHashMap<String, String>>,
    /// v2 typed HIR (redesign M0): the FINAL type of every expression and
    /// pattern, keyed by its `NodeId` rather than its span, with inference
    /// variables resolved as far as inference got. Nodes still carrying
    /// `NodeId::DUMMY` are not recorded. Read by `crate::typed_hir`; no legacy
    /// phase consumes it.
    ///
    /// The `u32` indexes `node_generic_frames`: the ordered generic
    /// parameters (impl's, then the function's) in scope where the node was
    /// typed, so a `TypeParam` in its type can be placed by position.
    pub node_types: FxHashMap<crate::ids::NodeId, (Type, u32)>,
    /// The type a `match` / `if let` / `while let` binding holds when it
    /// binds its part by value, which [`Self::node_types`] does not record
    /// for it: the effect checker charges the part's drop where the arm
    /// leaves it (core semantics §12 default 3, B-2026-11-17-100).
    pub by_value_bindings: FxHashMap<crate::ids::NodeId, Type>,
    /// [`crate::ast::Program::default_copy_spans`]: where [`Self::expr_types`]
    /// holds only one of several copies' types. See [`Self::expr_type`].
    pub default_copy_spans: FxHashSet<SpanKey>,
    /// See `node_types`. Frame 0 is the empty frame (code outside any
    /// generic function).
    pub node_generic_frames: Vec<Vec<String>>,
    /// Parallel to `node_generic_frames`: for each frame, the trait a
    /// parameter's bounds name for each associated type they declare
    /// (`("T", "Output") -> "Add"` under `T: Add`), so `T.Output` at an
    /// instance reads `Add`'s binding rather than whichever impl of the
    /// solved type bound `Output` last (B-2026-10-18-1). A name two bound
    /// traits both declare is left out.
    pub node_generic_frame_proj_traits: Vec<ProjTraits>,
    /// v2 typed HIR: each generic call's solved type arguments by parameter
    /// name, keyed by the call expression's `NodeId`. The NodeId twin of
    /// `call_type_subs`, keeping the full `Type` instead of a head name.
    pub node_call_subs: FxHashMap<crate::ids::NodeId, FxHashMap<String, Type>>,
    /// v2 typed HIR: the `Type.method` callee key of each method call, keyed
    /// by the call's `NodeId`. The node twin of `method_callee_types`, which
    /// is keyed by a span the call SHARES with its receiver.
    pub node_method_callees: FxHashMap<crate::ids::NodeId, String>,
    /// The `Type.method` an operator runs on a program type, by the node of
    /// the operator: a binary or unary expression, `c[k]` (its `index`,
    /// `index_mut` or `index_set`), a `?` that converts its error (`from`),
    /// a compound assignment's statement, and an `assert_eq` call. `==` and
    /// `!=` are here with their `eq`, which [`Self::user_operator_calls`]
    /// does not hold. Keyed by node, so each copy of a trait default body
    /// has its own entry (B-2026-11-23-10).
    pub node_operator_calls: FxHashMap<crate::ids::NodeId, String>,
    /// v2 typed HIR: where the target of the impl a method call resolved to
    /// is written, keyed by the call's `NodeId`, for a type with two impls
    /// of the method (design.md §10's two `Result.context`s).
    pub node_method_impls: FxHashMap<crate::ids::NodeId, SpanKey>,
    /// v2 typed HIR: each free call's callee EXPRESSION, keyed by the call's
    /// `NodeId`, so the callee's name resolution (keyed by that expression's
    /// own node) can be read per call.
    pub node_call_callees: FxHashMap<crate::ids::NodeId, crate::ids::NodeId>,
    /// A bare name in a pattern that names a variant of the scrutinee's
    /// enum, keyed by the pattern's `NodeId`: the enum and the variant. The
    /// resolver cannot tell `Fn` in `match t { Fn => .. }` from a binding
    /// when the name also means something else in scope (the prelude's
    /// `Fn`), or nothing (a library enum's `NotFound`); the scrutinee's type
    /// says which (B-2026-10-22-31). Read by `crate::node_res`.
    pub variant_patterns: FxHashMap<crate::ids::NodeId, (String, String)>,
    /// Each function's declared return type (`Self` resolved), keyed by its
    /// impl block's span (`None` outside one) and the function's span, with
    /// the generic frame its parameters are placed in. The impl is part of
    /// the key because a trait's default method is copied into every impl
    /// that does not override it, and the copies share the trait's spans:
    /// `fn en(own self) -> En[Self]` returns `En[Tk[I]]` in one impl and
    /// `En[Counter]` in another.
    pub fn_return_types: FxHashMap<(Option<SpanKey>, SpanKey), (Type, u32)>,
    /// Each method's `self` type as its body was checked, keyed like
    /// `fn_return_types`, with the generic frame its parameters are placed in.
    /// A generic impl's target is usually recorded with its args erased
    /// (`Foo` for `impl[T] Foo[T]`); one that nests its params keeps them on
    /// the MIR pipeline (`Option[Option[T]]`), and that is the case a reader
    /// of this table is after.
    pub fn_self_types: FxHashMap<(Option<SpanKey>, SpanKey), (Type, u32)>,
    /// Per-call-site generic-param substitutions as ELEMENT-AWARE mono-mangle
    /// TOKENS (`T` → `"Vec_i64"` / `"Vec_String"` / `"String"`), the sibling of
    /// `call_type_subs` (which is head-only: both `Vec[i64]` and `Vec[String]`
    /// reduce to `"Vec"`). Built from the same solver solutions via
    /// `type_to_mono_mangle_token`. Codegen consults this to disambiguate a
    /// generic fn's mono SYMBOL for a whole builtin-collection type param
    /// (`fn echo[T](x: T)`, T = String vs Vec[i64] vs Vec[String]) — all three
    /// lower to the same opaque `{ptr,i64,i64}` LLVM shape and collided on one
    /// `$struct` symbol, sharing one element-erased body (B-2026-07-11-35 return
    /// leg exposed this via the element-typed return copy). Only consulted for
    /// the mangle; the interpreter ignores it.
    pub call_type_subs_mangle: FxHashMap<SpanKey, FxHashMap<String, String>>,
    /// Per-call-site generic-param substitutions as the FULL resolved
    /// `TypeExpr` (`T` → `Vec[i64]`, `Array[i64, 2]`, `Slice[i64]`, `(i64,
    /// i64)`), the third sibling of `call_type_subs` (head NAME only) and
    /// `call_type_subs_mangle` (a mangle token, not a type).
    ///
    /// Both existing channels are lossy where it matters to a monomorph body
    /// that reasons about `T` symbolically: the name channel reduces
    /// `Vec[i64]` to `"Vec"` and records NOTHING for a nameless type argument,
    /// and the token channel is a string built for symbol disambiguation, not
    /// a type anything can lower. `subst_monomorph_type_params` therefore
    /// resolved a bare `T` to half a type or to itself, which is why an
    /// `Option[T]` param inside `fn f[T: Display](x: Option[T])` could not be
    /// displayed at an aggregate instantiation while every CONCRETE spelling
    /// of the same `Option` rendered correctly (B-2026-08-31-39).
    ///
    /// A solution that is itself a bare type PARAM is omitted: it names no
    /// type, and the name channel already flattens those through the caller's
    /// active substitution. The interpreter ignores this map (it has no
    /// monomorphization).
    pub call_type_subs_te: FxHashMap<SpanKey, FxHashMap<String, crate::ast::TypeExpr>>,
    /// For each pattern-binding name introduced by `bind_pattern_types`, the
    /// canonical type name (e.g. `"MyError"`). Keyed by the pattern's span.
    /// Used by codegen to reconstitute struct payloads from the i64 word
    /// when binding match-arm variables: `Err(e)` where the variant payload
    /// is a struct, `e` is bound as i64 by the enum-payload codegen, and
    /// codegen uses this table to know the surface type of `e` so
    /// `e.field` field access can dispatch through the right struct shape.
    /// Only `Type::Named` types are recorded (primitives, refs, etc. don't
    /// need the reconstruction step).
    pub pattern_binding_types: FxHashMap<SpanKey, String>,
    /// Existential `origin` `SpanKey` -> the single concrete witness `TypeExpr`
    /// that flowed into it. Keyed by `Type::Existential::origin`, which is the
    /// `SpanKey` of the `impl Trait` `TypeExpr` in the AST — so `lowering.rs`
    /// can match a function's return type against this map directly.
    ///
    /// This is what lets a return-position `impl Trait` compile. The
    /// existential is a CALLER-SIDE abstraction, enforced entirely in the
    /// typechecker: `make().v` is a field error, the concrete name is
    /// unspeakable, `check_assignable` refuses a witness that does not
    /// implement the trait. Once typechecking has passed, the opacity has done
    /// its whole job, and design.md's "one concrete return per
    /// monomorphization" (`E_IMPL_TRAIT_MULTIPLE_WITNESSES`) says the hidden
    /// type is a single statically-known type — so lowering rewrites the
    /// return type to that type and every backend mechanism keyed on a
    /// concrete name works unchanged, with no existential-aware dispatch arm
    /// anywhere in codegen. Before this the backend had no arm at all and
    /// `make().get()` was check-green, interpreter-green and build-red
    /// (B-2026-08-22-12).
    ///
    /// An origin that saw two DISTINCT witnesses is absent rather than
    /// arbitrary: that program is already an
    /// `E_IMPL_TRAIT_MULTIPLE_WITNESSES` error, and leaving it unrewritten
    /// keeps codegen's loud fall-through instead of silently picking one.
    /// Absent, too, for an origin with no concrete witness at all — a TAIT
    /// (still `E_TAIT_NOT_IMPLEMENTED_YET` at witness-required sites), an RPITIT
    /// trait declaration, or a body that only ever re-returns another
    /// existential.
    pub impl_trait_return_witnesses: FxHashMap<SpanKey, TypeExpr>,
    /// `impl_trait_return_witnesses` as checker types, for the typed HIR.
    pub impl_trait_witness_types: FxHashMap<SpanKey, Type>,
    /// Each trait method's `-> impl Trait` by its origin in the trait:
    /// `(trait, method)` (B-2026-10-20-32).
    pub trait_rpit_origins: FxHashMap<SpanKey, (String, String)>,
    /// Each blanket trait impl over its own parameter (`impl[I: Iterator]
    /// IntoIterator for I`), as `(trait, parameter)`. Its bindings in
    /// `impl_trait_assoc_types` are keyed by the parameter's name; the MIR
    /// builder reads them at a receiver with no impl of its own.
    pub blanket_impls: Vec<(String, String)>,
    /// Sibling table to `pattern_binding_types` carrying the inner element
    /// `TypeExpr` for `Vec[T]` / `Slice[T]` pattern bindings only. Keyed by
    /// the same `SpanKey` (the pattern's span). Populated alongside the
    /// String-name entry in `bind_pattern_types` / `check_pattern_against`
    /// when the surface type is `Vec[T]` or `Slice[T]`. Consumed by codegen
    /// at `bind_pattern_values` to populate `vec_elem_types` /
    /// `slice_elem_types` keyed by the binding's variable name, so direct
    /// method dispatch on a pattern-bound `Vec` / `Slice` payload (`xs.len()`,
    /// `xs[0]`, `xs.push(...)`) routes through the right element-typed path
    /// without going through function-arg routing as a work-around. Empty
    /// for non-collection bindings (the existing String-name table is
    /// sufficient for those). PB sibling slice (2026-05-09).
    pub pattern_binding_inner_types: FxHashMap<SpanKey, TypeExpr>,
    /// Per-leaf-binding borrow mode under a `ref` / `mut ref` scrutinee.
    /// Keyed by the leaf binding pattern's span (or, for struct shorthand
    /// fields without a sub-pattern, the field's span). Owned bindings are
    /// absent. Forwarded to `Program.pattern_binding_borrow_modes` by the
    /// lowering pass and consumed by codegen at `bind_pattern_values` to
    /// emit the ref-binding shim — see `ast::PatternBindingBorrow`.
    pub pattern_binding_borrow_modes: FxHashMap<SpanKey, crate::ast::PatternBindingBorrow>,
    /// Names of functions declared with `#[compiler_builtin]` (CR-202
    /// slice 2). The signature lives in `env.functions`; the entry here
    /// flags the function as having its body replaced by Rust dispatch.
    /// Empty in user-only programs (slice 1's resolver gate `E0115`
    /// prevents the attribute outside stdlib source).
    pub compiler_builtins: FxHashSet<String>,
    /// `#[must_use]` annotations on free functions and impl methods
    /// (slice 4 of the `#[must_use]` mandate — see
    /// `docs/implementation_checklist/phase-5-diagnostics.md`). Snapshot
    /// of `TypeEnv.must_use_functions` at end-of-typecheck. Keyed by
    /// `"name"` for free functions and `"TargetType.method"` for impl
    /// methods (matching the canonical shape produced by
    /// `method_callee_types` / `bare_assoc_fn_targets`). Consumed by
    /// the discard-site walker in `src/must_use_lint.rs`.
    pub must_use_functions: FxHashMap<String, Option<String>>,
    /// Phase-8 stdlib-floor § Compiler queries channel sub-item 2.
    /// Empty in v1; future P1.2 catalogue entry (generic
    /// specialization on monomorphization tuple) pushes
    /// `CompilerQuery` values here.
    pub queries: Vec<crate::queries::CompilerQuery>,
}

/// One literal typed as a variable (B-2026-11-07-3): its nodes (a negation's
/// first, then the literal's) and, for an integer, the value they denote.
pub(super) struct LiteralVarSite {
    pub(super) id: types::TypeVarId,
    pub(super) kind: inference::LiteralKind,
    pub(super) nodes: Vec<(Span, crate::ids::NodeId)>,
    pub(super) value: Option<i128>,
}

impl TypeCheckResult {
    /// The type of `e`. At a span several copies of one trait default body
    /// share ([`Self::default_copy_spans`]), [`Self::expr_types`] holds the
    /// last impl's type, so the node's own is read: the copy in a
    /// `Pick[String]` impl moves a `String` where the `Pick[i64]` copy reads
    /// an `i64` (B-2026-10-28-9).
    /// The type a `let` binds from its initializer `value`: the `dyn` slot's
    /// when the value coerces into one (`let a: dyn Shape = Sq { .. }`,
    /// whose node type stays `Sq`), else the value's own. An owned `dyn`
    /// moves whatever it was made from (design.md § `dyn Trait`,
    /// B-2026-11-24-20).
    pub fn let_value_type(&self, value: &crate::ast::Expr) -> Option<&Type> {
        self.node_dyn_coercions
            .get(&value.id)
            .map(|(_, slot)| slot)
            .or_else(|| self.expr_type(value))
    }

    pub fn expr_type(&self, e: &crate::ast::Expr) -> Option<&Type> {
        let key = SpanKey::from_span(&e.span);
        if self.default_copy_spans.contains(&key) {
            if let Some((t, _)) = self.node_types.get(&e.id) {
                return Some(t);
            }
        }
        let by_span = self.expr_types.get(&key);
        // A value whose type a later use decides (`let mut x = None;
        // x = Some(5)`, a `[None; 4]` state) keeps the signature's `T`, or a
        // variable a closure's body solved later, in the span table, which
        // was written when it was checked, while its node took the solved
        // type: `Option[i64]`, which is `Copy`, where `Option[T]` is not
        // (B-2026-11-17-109). A node that still names a
        // parameter (a generic body's own `T`) changes nothing.
        if let (Some(span_ty), Some((node_ty, _))) = (by_span, self.node_types.get(&e.id)) {
            if (types::contains_type_param(span_ty) || exprs::contains_type_var(span_ty))
                && !types::contains_type_param(node_ty)
                && !exprs::contains_type_var(node_ty)
            {
                return Some(node_ty);
            }
        }
        by_span
    }

    /// The argument list the typechecker completed for the method call
    /// `call` (defaults filled in, named arguments in declaration order),
    /// read from its own node at a span copies of one default body share
    /// (see [`Self::expr_type`]). At such a span a call with no list of its
    /// own has none: the span's list is another copy's.
    pub fn method_default_fill(&self, call: &crate::ast::Expr) -> Option<&[crate::ast::CallArg]> {
        let crate::ast::ExprKind::MethodCall { method, .. } = &call.kind else {
            return None;
        };
        let key = SpanKey::from_span(&call.span);
        if self.default_copy_spans.contains(&key) {
            return self.node_default_fills.get(&call.id).map(Vec::as_slice);
        }
        self.method_default_fills
            .get(&(key, method.clone()))
            .map(Vec::as_slice)
    }

    /// The `Type.method` callee of the method call `call`, read from its own
    /// node at a span copies of one default body share (see
    /// [`Self::expr_type`]).
    pub fn method_callee(&self, call: &crate::ast::Expr) -> Option<&String> {
        let key = SpanKey::from_span(&call.span);
        if self.default_copy_spans.contains(&key) {
            if let Some(c) = self.node_method_callees.get(&call.id) {
                return Some(c);
            }
        }
        self.method_callee_types.get(&key)
    }
}

// ── Cross-module visibility helpers (CR-24 slice 6) ─────────────

/// Return the declared `Visibility` of a top-level item named `name` inside
/// `module`. Returns `None` when the item does not exist or is not a kind
/// that carries top-level visibility (impl blocks, layouts, etc).
pub(super) fn find_item_visibility(
    module: &crate::module::Module,
    name: &str,
) -> Option<Visibility> {
    for item in &module.items {
        match item {
            Item::Function(f) if f.name == name => return Some(f.visibility()),
            Item::StructDef(s) if s.name == name => return Some(s.visibility()),
            Item::EnumDef(e) if e.name == name => return Some(e.visibility()),
            Item::TraitDef(t) if t.name == name => return Some(t.visibility()),
            Item::ConstDecl(c) if c.name == name => return Some(c.visibility()),
            Item::TypeAlias(t) if t.name == name => return Some(t.visibility()),
            Item::DistinctType(d) if d.name == name => return Some(d.visibility()),
            Item::ExternFunction(e) if e.name == name => return Some(e.visibility()),
            Item::ExternBlock(b) => {
                for it in &b.items {
                    match it {
                        ExternItem::Function(f) if f.name == name => {
                            return Some(f.visibility());
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// Find the `StructDef` for a top-level struct named `name` in `module`, if
/// any. Used by `infer_field_access` to enforce cross-module field visibility.
pub(super) fn find_struct_def<'m>(
    module: &'m crate::module::Module,
    name: &str,
) -> Option<&'m StructDef> {
    for item in &module.items {
        if let Item::StructDef(s) = item {
            if s.name == name {
                return Some(s);
            }
        }
    }
    None
}

// ── Type Checker ────────────────────────────────────────────────

/// One closure literal's return-shape collector (B-2026-07-31-18 returns,
/// B-2026-07-31-19 `?` demands). See `closure_return_types`.
#[derive(Default)]
pub(super) struct ClosureReturnFrame {
    /// Types of `return E` statements in this closure body (Unit for bare
    /// `return;`), each with the span of the returned expression.
    ///
    /// B-2026-08-10-17 added the span: the CHECK-direction closure arm reports
    /// a mismatched `return` against the closure's expected return type, and
    /// without a per-return span every such error pointed at the whole closure
    /// body instead of the offending `return`.
    pub(super) returns: Vec<(Type, crate::token::Span)>,
    /// Err types demanded by Result-form `?` sites in this closure body —
    /// on Err the `?` returns `Err(e)` FROM THE CLOSURE, so the closure's
    /// return type must be `Result[_, E]` for each demanded `E`.
    pub(super) question_errs: Vec<Type>,
    /// True when an Option-form `?` fired in this body (demands the
    /// closure return `Option[_]`).
    pub(super) question_option: bool,
    /// The closure's return type when its context gives one: a `return E`
    /// is checked against it, so `E` is typed as it (B-2026-10-14-65).
    pub(super) expected: Option<Type>,
    /// The returned expressions, beside `returns`: once the closure's return
    /// type is known, one typed only partly (`return None`) records it
    /// (B-2026-10-14-59).
    pub(super) return_exprs: Vec<crate::ids::NodeId>,
    /// The `return E` whose `E` is an unsuffixed integer literal (or an
    /// operator tree of them), by its index in `returns`: with no expected
    /// type it was typed `i64`, and it takes the integer type the closure's
    /// other returns or tail give (B-2026-11-10-23).
    pub(super) literal_returns: Vec<(usize, crate::ast::Expr)>,
}

/// One element of a tuple-literal scrutinee, for
/// [`TypeChecker::scrutinee_tuple_parts_borrowed`]: whether it is a place the
/// function does not own, or a tuple literal of its own.
#[derive(Clone, Debug)]
pub(crate) enum ScrutineePart {
    Leaf(bool),
    Tuple(Vec<ScrutineePart>),
}

/// A bare `for` element whose loop iterates a bare parameter: the
/// parameter, where its `own` goes, where `.into_iter()` goes, and the
/// loop's scope depth (B-2026-11-20-136).
pub(super) type ForParamElement = (String, Span, Span, usize);

/// A bare `for` element of a bare parameter put into a local collection
/// (`map.insert(k, v)`, `out.push(v)`): the collection, the element, the
/// parameter, where its `own` goes and where `.into_iter()` goes. A mismatch
/// at a use of the collection that is only its `ref` elements takes both
/// edits as its fix (B-2026-11-23-63).
pub(super) type D5RefFill = (String, String, String, Span, Span);

/// A list cursor's step over a bare parameter (`cur = node.next` with `cur`
/// bound out of `head`), reported with `own` on the parameter until the
/// body is checked: a body that only reads through the cursor takes
/// `borrow` instead, which keeps the signature (B-2026-11-20-85).
pub(super) struct D5CursorStep {
    /// The stepped-to value, where both refusals are reported.
    pub(super) at: Span,
    /// The mismatch's message up to its remedy.
    pub(super) lead: String,
    pub(super) param: String,
    /// The borrow as the message shows it, and its edit.
    pub(super) borrow: (String, FixIt),
}

pub struct TypeChecker<'a> {
    pub(super) program: &'a Program,
    pub(super) resolve_result: &'a ResolveResult,
    /// Optional project-wide tree for cross-module checks (CR-24 slice 6b):
    /// extends `E0221 PrivateTypeInPublicSignature` to imported types and
    /// turns on field-access rejection for cross-module struct fields.
    pub(super) tree: Option<&'a crate::module::ProgramTree>,
    /// The id of the module being typechecked, when `tree` is set. Used to
    /// scope cross-module visibility checks — an access is "cross-module"
    /// when the accessed item's origin differs from `current_module`.
    pub(super) current_module: Option<crate::module::ModuleId>,
    /// The dependency traits not in scope, by where the code sits
    /// (`crate::trait_scope`, B-2026-11-16-180): one set for a module checked with its
    /// tree, one per file for a package's combined source.
    pub(super) trait_scopes: crate::trait_scope::HiddenTraits,
    /// Local name → (canonical origin module path, canonical item name,
    /// declared visibility) for items imported into the current module from
    /// elsewhere in the tree. Slice 7: re-exports collapse to the canonical
    /// entry — `import M.X` where M re-exports `a.b.X` records
    /// `("X" → (["a","b"], "X", ...))`, and an alias `import M.Y as Z` maps
    /// `"Z" → (["a","b"], "Y", ...)`. Populated during `build_type_env` when
    /// `tree` is set.
    pub(super) type_origins: FxHashMap<String, (Vec<String>, String, Visibility)>,
    pub(super) env: TypeEnv,
    pub(super) local_scope: LocalTypeScope,
    /// Stack of enclosing *consuming* `@`-binding outer names while
    /// recursing through `check_pattern_against` — `(name, span)` pushed
    /// when an `IDENT @ PATTERN` (not `ref`-annotated) binds a non-Copy
    /// value under an `Owned` scrutinee mode. Any by-move non-Copy
    /// binding reached inside fires `E_AT_BINDING_DOUBLE_CONSUME`
    /// against the nearest enclosing entry (design.md § @ Bindings,
    /// "Owned scrutinee" — the cannot-double-consume rule).
    pub(super) owned_at_binding_outers: Vec<(String, Span)>,
    /// B-2026-09-13-11 / -12 — the match arm currently being checked, so
    /// `reject_partial_move_variant_pattern` can ask whether the arm body
    /// actually CONSUMES a payload binding rather than rejecting on the
    /// binding's type alone. `None` outside a match arm (the `let` and
    /// let-else routes), where a binding outliving the statement is itself a
    /// move.
    pub(super) current_arm_body: Option<std::rc::Rc<Expr>>,
    /// The `if let` then-block / `while let` body sibling of
    /// [`Self::current_arm_body`]. Those two constructs scope their bindings to
    /// a `Block` rather than a single arm expression, and
    /// `consume_class::binding_only_borrowed_block` is the matching predicate.
    pub(super) current_arm_body_block: Option<std::rc::Rc<crate::ast::Block>>,

    /// B-2026-09-16-24 — set while checking the PATTERN of a construct whose
    /// SCRUTINEE is a projection off a borrow (`match h.e`, `if let .. = h.e`,
    /// `let .. = h.e else`). Plain data, carried in the same channel as
    /// [`Self::current_arm_body`] and for the same reason: the scrutinee
    /// EXPRESSION is not in scope where the rule needs it, because pattern
    /// checking recurses carrying only the pattern and the `ScrutineeMode`,
    /// and `ScrutineeMode` cannot answer this — a borrow projection classifies
    /// as `Owned` (its type is `E`, not `ref E`), which is exactly the
    /// misclassification `partial_move_of_drop_enum` fired on.
    ///
    /// Set around the pattern check only, never across an arm BODY, so a
    /// nested `match` inside an arm is judged on its own scrutinee.
    pub(super) current_scrutinee_borrow_projection: bool,
    /// v2 core (strict commands only): the scrutinee being destructured is a
    /// place the function does not own — a projection off a `ref`, a view
    /// (a bare `for` element, a `ref` binding) or an index. Its bindings are
    /// `ref`s (`docs/core-semantics.md` §4.6), so binding a part moves
    /// nothing. Set and restored beside
    /// [`Self::current_scrutinee_borrow_projection`].
    pub(super) current_scrutinee_core_borrowed: bool,
    /// The scrutinee being checked is an element (`s[i]`, `s[i].f`) of a
    /// local the function owns, reached through no reference or handle. An
    /// index place is a `ref` scrutinee whatever its root (core semantics
    /// §4.6), and here no `mut ref` on the way makes it writable, so a write
    /// through a plain binding needs `mut ref` (B-2026-11-18-47).
    pub(super) current_scrutinee_owned_index: Option<String>,
    /// Such bindings: the binding's span, its name, the scrutinee as
    /// written, and whether it is a struct field's shorthand. The core write
    /// pass reports those the arm writes through, with the `mut ref` edit.
    pub(super) core_index_ref_bindings: Vec<(Span, String, String, bool)>,
    /// Branch tails of a text argument lent as bytes where some tail is a
    /// temporary (B-2026-11-19-42): `.bytes()` there would view a value
    /// that drops at the tail (core-semantics §7.4), so each tail's fix is
    /// `.bytes().to_vec()`.
    pub(super) bytes_copy_tails: HashSet<SpanKey>,
    /// The scrutinee is a tuple literal (`match (m.get(a), m.get(b))`):
    /// whether each of its elements is a place the function does not own,
    /// so the matching sub-pattern binds `ref`s as it would against that
    /// element alone (B-2026-10-12-16). Read by the top-level tuple pattern
    /// only, and cleared once the scrutinee's pattern is checked.
    pub(super) scrutinee_tuple_parts_borrowed: Option<Vec<ScrutineePart>>,
    /// The scrutinee is `self` in a library `mut ref self` method, so its
    /// bindings are `mut ref` parts of the receiver (`Option.get_or_insert`).
    pub(super) current_scrutinee_mut_self: bool,
    /// The scrutinee is a `SortedMap.floor` / `ceiling` call on the MIR
    /// pipeline, whose natives hand out clones of the entry where the spec
    /// says `(ref K, ref V)`: a `Copy` part binds as a view so `*k` reads it.
    pub(super) current_scrutinee_clone_view: bool,
    /// The span and type of the scrutinee whose patterns are being checked,
    /// so an `Option` pattern over a `Result` scrutinee can offer `.ok()`
    /// on it (B-2026-10-12-6).
    pub(super) current_scrutinee_ok_fix: Option<(Span, Type)>,
    pub(super) current_scrutinee_map_index: Vec<Span>,
    pub(super) last_pattern_had_error: bool,
    /// Scrutinees already given that `.ok()` fix, so a `match` with a
    /// `Some` and a `None` arm gets one edit, not two.
    pub(super) scrutinees_given_ok: FxHashSet<SpanKey>,
    /// v2 core (strict commands only): while checking the parts of a
    /// pattern over a `shared` value or a type with a `Drop` body, a
    /// description of that type. A plain binding of a non-`Copy` part there
    /// would move it out, which §3.7 forbids; it must be `ref name`.
    pub(super) core_no_move_out: Vec<String>,
    /// Set while a struct pattern's shorthand field (`S { f }`) is checked
    /// as a synthetic binding, so the `ref` fix-it spells `f: ref f`.
    pub(super) core_shorthand_field: bool,
    /// The value spans of struct-literal shorthand fields (`E { kind }`),
    /// to the field's name: an edit after such a value writes
    /// `kind: kind<edit>` (B-2026-11-18-76).
    pub(super) shorthand_field_values: FxHashMap<SpanKey, String>,
    /// v2 core (strict commands only): how many `shared` types the pattern
    /// being checked has descended into. Above zero, every binding is a
    /// `ref` (`docs/core-semantics.md` §4.6).
    pub(super) core_shared_depth: usize,
    /// How many patterns over a `shared` type the current binding sits
    /// inside, whether or not the scrutinee is also a borrowed place: a
    /// part of a `shared` value binds a `ref` either way (core semantics
    /// §4.6, B-2026-11-05-40).
    pub(super) core_shared_part_depth: usize,
    /// See [`TypeCheckResult::core_ref_copy_spans`].
    pub(super) core_ref_copy_spans: FxHashSet<SpanKey>,
    /// See [`TypeCheckResult::rejected_assign_spans`].
    pub(super) rejected_assign_spans: Vec<Span>,
    /// See [`deprecated_variant`]; built on first use.
    pub(super) deprecated_variants: Option<deprecated_variant::DeprecatedVariants>,
    /// The `#[deprecated]` enums, by name (B-2026-11-18-26).
    pub(super) deprecated_enums: Option<rustc_hash::FxHashSet<String>>,
    /// The receivers of the builtin `Option.unwrap` in the program's source,
    /// by span (B-2026-11-05-3).
    pub(super) option_unwrap_receivers: FxHashSet<SpanKey>,
    /// See [`TypeCheckResult::option_unwrap_sites`].
    pub(super) option_unwrap_sites: Vec<Span>,
    /// See [`TypeCheckResult::mut_fn_closures`].
    pub(super) mut_fn_closures: FxHashSet<usize>,
    /// See [`TypeCheckResult::core_view_lets`].
    pub(super) core_view_lets: Vec<(Span, String)>,
    /// The start offset of the assignment a `match` arm holds without
    /// braces (`'L' => (dx, dy) = (-dy, dx),`), while its block is checked.
    /// The parser wraps such a body in a block whose span is the
    /// assignment's own, so no brace marks it; a fix-it that rewrites the
    /// assignment there must add the braces (B-2026-11-03-22).
    pub(super) braceless_arm_assign: Option<usize>,
    /// See [`TypeCheckResult::core_ref_copy_nodes`].
    pub(super) core_ref_copy_nodes: FxHashSet<crate::ids::NodeId>,
    /// See [`TypeCheckResult::lazy_run_calls`].
    pub(super) lazy_run_calls: FxHashSet<crate::ids::NodeId>,
    /// The `windows(k)` / `chunks(k)` calls whose receiver is a `Vec` or a
    /// `Slice`, by their closing paren, which an `into_iter` may make lazy.
    pub(super) builtin_run_calls: FxHashSet<SpanKey>,
    /// v2 core §4.6 (B-2026-10-28-25): the results of a `match`, `if` or
    /// block (a block's tail, a bare arm body) that are references, noted by
    /// [`Self::note_ref_result`] while the bindings they name are in scope.
    pub(super) core_ref_results: FxHashSet<crate::ids::NodeId>,
    /// See [`TypeCheckResult::core_consuming_for_iterables`].
    pub(super) core_consuming_for_iterables: FxHashSet<SpanKey>,
    /// The edit that copies each `Str` piece before a `collect` into a
    /// `Vec[String]`, by the call's span (B-2026-10-18-35).
    pub(super) collect_strings_fixes: FxHashMap<SpanKey, FixIt>,
    /// B-2026-11-18-70: each argument-less `collect()`, keyed by its span,
    /// to where its receiver ends, for a `.map(|c| c.to_vec())` when the
    /// items turn out to be slices of a `Vec` the target holds.
    pub(super) collect_receiver_ends: FxHashMap<SpanKey, Span>,
    /// Where a `collect` call's items can be widened, by the call's span:
    /// the end of its receiver, and the body of the receiver's `map`
    /// closure when that is one expression (B-2026-11-14-12).
    pub(super) collect_widen_sites: FxHashMap<SpanKey, (Span, Option<(Span, String)>)>,
    /// Each `collect()` call's receiver, rendered, for the fix that joins
    /// text pieces a `String` does not gather (B-2026-11-21-63), with the
    /// span the call is written over, from a parenthesized receiver's `(`
    /// (B-2026-11-26-13).
    pub(super) collect_receiver_texts: FxHashMap<SpanKey, (Span, String)>,
    /// The literal's type that makes a `collect`'s items the narrower
    /// integer its target holds, with why, by the call's span (kata 2055).
    pub(super) collect_literal_fixes: FxHashMap<SpanKey, (FixIt, String)>,
    /// Where `.into_iter()` goes when a call's type parameter must be an
    /// `Iterator` and is solved to a collection: the end of the argument, or
    /// of the closure body, that solves it, by the call's span and the
    /// parameter's name (B-2026-10-20-33).
    pub(super) into_iter_sites: FxHashMap<(SpanKey, String), Span>,
    /// Whether that hint was given, so the adapter's later methods do not
    /// repeat the same bound (B-2026-10-20-33).
    pub(super) into_iter_hinted: bool,
    /// A `flatten` over non-iterator items was already refused at the
    /// call, so the adapters chained on it stay quiet.
    pub(super) flatten_hinted: bool,
    /// Each `.flatten()` call, by its span: the source span from the end of
    /// its receiver to its `)`, which the `flat_map` fix rewrites
    /// (B-2026-11-04-52).
    pub(super) flatten_calls: FxHashMap<SpanKey, Span>,
    /// See [`TypeCheckResult::core_once_calls`].
    pub(super) core_once_calls: FxHashSet<SpanKey>,
    /// Each `usize` or `isize` the program writes as a type, by offset
    /// (B-2026-11-06-3). When the program mixes one with `i64`, each that is
    /// not in an FFI item gets a fix to `i64` (design.md §5).
    pub(super) written_pointer_ints: std::collections::BTreeMap<usize, Span>,
    /// Each `usize` / `isize` suffix on an integer literal (`0usize`), by
    /// the literal's offset, with the suffix's own span: the fix deletes it
    /// when the program mixes the pointer-sized integers with `i64`.
    pub(super) written_pointer_int_suffixes: std::collections::BTreeMap<usize, Span>,
    /// Whether an `i64` met a `usize` or `isize` in a coercion or comparison
    /// error.
    pub(super) pointer_int_mixed: bool,
    /// The `as i64` edits offered at a `usize` / `isize` use where an `i64`
    /// is wanted (B-2026-11-08-16), by the use's span. Dropped when the same
    /// check fixes a written root (`as usize`, a `usize` type or suffix) to
    /// `i64`, which leaves each such cast redundant; a use whose root is not
    /// fixed keeps its error and gets the edit on the next pass.
    pub(super) usize_use_site_fixes: Vec<SpanKey>,
    /// The arguments of `Duration.ns` / `us` / `ms` / `secs` calls, by span:
    /// Rust's `Duration::from_nanos` and its siblings take a `u64`, Kāra's
    /// an `i64`, so a `u64` there gets `as i64` as its fix.
    pub(super) duration_unit_args: std::collections::HashSet<SpanKey>,
    /// The `x` of a socket's `set_read_timeout(Some(x))`, by span: a `u64`
    /// there, as Rust's `Duration::from_millis` took it, gets `as i64`
    /// (B-2026-11-27-42).
    pub(super) timeout_ms_args: std::collections::HashSet<SpanKey>,
    /// Initializers `x as usize` of unannotated `let`s, whose binding is a
    /// `usize` that then meets `i64` (B-2026-11-06-3's remainder, kata 1058),
    /// and every other `as usize` the program writes: once the written
    /// `usize` types become `i64`, a cast left behind feeds a `usize` into
    /// them (B-2026-11-08-49).
    pub(super) usize_cast_lets: Vec<Expr>,
    pub(super) usize_let_cast_spans: std::collections::HashSet<usize>,
    /// The lint scope (`#[allow]` / `#[deny]` frames) each `as usize` /
    /// `as isize` cast was checked under, keyed by the cast's span:
    /// `usize_outside_ffi` is decided after every item is checked, when the
    /// stack is empty (B-2026-12-02-215).
    pub(super) usize_cast_lint_scopes:
        rustc_hash::FxHashMap<SpanKey, Vec<Vec<crate::lints::LintLevelOverride>>>,
    /// Each `checked_sub` / `saturating_sub` / `checked_add_signed` /
    /// `saturating_add_signed` on a `usize`, as (method, name span, closing
    /// parenthesis, call span): when the written `usize`s become `i64`, these
    /// lose the floor at 0 they had (Some(-1) where Rust gave None), so the
    /// fix keeps it ([`crate::ast::Program::unsigned_floor_names`], kata 1219).
    pub(super) usize_floor_calls: Vec<(String, Span, Span, Span)>,
    /// Rust's `*v.last_mut().unwrap() = x` (and `first_mut`, `expect`, a
    /// compound assignment) over a plain place `v`: the edit that writes
    /// `v[v.len() - 1]` / `v[0]` for the whole left side, keyed by the
    /// offset of `v`, for the "no method `last_mut`" error to carry
    /// (kata 1520).
    pub(super) last_mut_writes: std::collections::HashMap<usize, FixIt>,
    /// Each `s.parse()` no expected `Option[T]` named the target of, with
    /// the variable that stands for it: reported once the program is
    /// checked, with the fix `T.parse(s)` when a later use fixed `T` to a
    /// number type (`report_untargeted_parses`, kata 1058).
    pub(super) untargeted_parses: Vec<(Span, Type)>,
    /// See [`TypeCheckResult::fn_item_spans`].
    pub(super) fn_item_spans: FxHashSet<SpanKey>,
    /// core §14.9: which functions can start a branch or a task, computed on
    /// the first `with_provider` whose provider is not `CrossTask`.
    pub(super) forking: Option<provider_share::Forking>,
    /// See [`TypeCheckResult::core_moving_scrutinees`].
    pub(super) core_moving_scrutinees: FxHashMap<SpanKey, Vec<crate::resolver::TextEdit>>,
    /// `(type, method)` for each method an impl leaves out of its trait
    /// (E0203): a call of it is that error's, not one of its own
    /// (B-2026-11-25-62).
    pub(super) missing_required_methods: Vec<(String, String)>,
    /// See [`TypeCheckResult::mut_fn_local_calls`].
    pub(super) mut_fn_local_calls: FxHashSet<SpanKey>,
    /// See [`TypeCheckResult::mut_fn_place_calls`].
    pub(super) mut_fn_place_calls: FxHashSet<SpanKey>,
    /// See [`TypeCheckResult::receiver_write_calls`].
    pub(super) receiver_write_calls: FxHashMap<SpanKey, bool>,
    /// Set while a pattern binds a part that could move out of an owned
    /// scrutinee (a non-`Copy` value, or a bare type parameter's).
    pub(super) pattern_may_move: bool,
    /// The scrutinees such a binding was found under, so the closure-kind
    /// walker counts only their `match` as a move (B-2026-10-25-13).
    pub(super) moving_scrutinees: FxHashSet<SpanKey>,
    /// See [`TypeCheckResult::core_borrowed_receivers`].
    pub(super) core_borrowed_receivers: FxHashSet<SpanKey>,
    /// `collect` calls whose context type stores borrows
    /// (`let v: Vec[(ref K, ref V)] = m.iter().collect()`): the lent items
    /// are kept, not moved, so v2 core §5.10's move check skips them.
    pub(super) core_collect_keeps_refs: FxHashSet<SpanKey>,
    /// Set while a `try_<base>` call types its base method, so the base's
    /// strict rules can name the method as written (`try_append`).
    pub(super) core_try_companion: bool,
    /// See [`TypeCheckResult::core_for_into_iter_receivers`].
    pub(super) core_for_into_iter_receivers: FxHashMap<SpanKey, Span>,
    /// See [`TypeCheckResult::distinct_raw_receivers`].
    pub(super) distinct_raw_receivers: FxHashSet<SpanKey>,
    /// See [`TypeCheckResult::core_own_param_receivers`].
    pub(super) core_own_param_receivers: FxHashMap<SpanKey, (String, Span, bool)>,
    /// v2 core §3.7, checked per instantiation: inside a generic body, each
    /// move of a bare type parameter's value out of a borrowed place, keyed
    /// by the body's callee key (`f` or `Type.method`). Whether it is a move
    /// at all depends on the type argument, so the error is reported at each
    /// call whose argument is not `Copy` ([`Self::emit_core_generic_move_errors`]).
    pub(super) core_generic_moves: FxHashMap<String, Vec<(String, Span)>>,
    /// The callee key of the function being checked, for `core_generic_moves`.
    pub(super) current_fn_core_key: Option<String>,
    /// Set while the strict commands check an unannotated `let`'s
    /// initializer that is a named place or a projection of one: a move out
    /// of a borrowed place there can be fixed by borrowing it instead
    /// (`let x = ref s.f`, core-semantics.md §5.1).
    pub(super) core_let_ref_fix: bool,
    /// Under the strict commands, each bare `for` element in scope whose loop
    /// iterates an owned local collection, mapped to the end of that iterable:
    /// a move out of the element is fixed there by `.into_iter()` (§4.6).
    /// The depth is the loop's scope, so a shadowing binding of the same
    /// name is not mistaken for the element.
    pub(super) core_for_into_iter: FxHashMap<String, (Span, usize)>,
    /// Under the strict commands, each bare `for` element in scope whose loop
    /// iterates a bare parameter (`for h in headers`), mapped to that
    /// parameter, where its `own` goes, the end of the iterable and the
    /// loop's scope depth: moving the element out is fixed by both, the
    /// parameter's `own` and `.into_iter()` (§4.1, §4.6).
    pub(super) core_for_param_elements: FxHashMap<String, ForParamElement>,
    pub(super) d5_ref_fills: Vec<D5RefFill>,
    /// The `let` bindings in [`Self::core_for_into_iter`] that re-bind a
    /// `for` element (`let mut next = team;`): views by `view_let_bindings`
    /// rather than by the scope's own view marks.
    pub(super) core_for_into_iter_aliases: FxHashSet<String>,
    /// Each `let mut x = v;` in scope whose `v` is a view (a bare `for`
    /// element, a `ref` binding), mapped to the end of `v` and the `let`'s
    /// scope depth: a move of `x` takes its `.clone()` there, so the
    /// writes to `x` the `mut` is for act on the copy.
    pub(super) core_let_mut_views: FxHashMap<String, (Span, usize)>,
    /// Each loop an entry of [`Self::core_for_into_iter`] points into, by the
    /// offset of its `.into_iter()` site: the variable its iterable hangs
    /// off and the field of it the iterable starts with (`None` for a
    /// temporary), and the loop's span (B-2026-11-07-30).
    #[allow(clippy::type_complexity)]
    pub(super) core_into_iter_loops: FxHashMap<usize, (Option<(String, Option<String>)>, Span)>,
    /// A move out of a bare `for` element given the `.clone()` fix where
    /// `.into_iter()` on the loop's iterable would avoid the copy: the
    /// move's span and the `.into_iter()` site. Settled at the end of the
    /// function, once its later uses of the collection are known
    /// (B-2026-11-07-30).
    pub(super) core_clone_or_into_iter: Vec<(Span, Span)>,
    /// Kata 2121: `.clone()` fixes on an immutable `let` of a place, with
    /// the binding's name, that a `ref` may replace (`offer_let_ref_fixes`).
    pub(super) core_clone_or_let_ref: Vec<(Span, String)>,
    /// The name an immutable `let` binds while its initializer is judged.
    pub(super) core_let_ref_name: Option<String>,
    /// Every call under the strict commands: its node, its span, and the
    /// callee's name when it is a plain free-function call.
    pub(super) core_call_sites: Vec<(crate::ids::NodeId, Span, Option<String>)>,
    /// The `ref ` insertions for the by-value, non-`Copy` bindings found
    /// while a scrutinee's pattern is checked.
    pub(super) core_pattern_moves: Vec<crate::resolver::TextEdit>,
    /// The comparison standing on the left of a `??` being checked, and
    /// whether its mismatch was a wrapper on its right: `a > o ?? d` is
    /// `(a > o) ?? d`, and the `??` reports the precedence instead
    /// (B-2026-11-20-147).
    pub(super) nil_coalesce_compare: Option<(SpanKey, bool)>,
    pub(super) errors: Vec<TypeError>,
    pub(super) warnings: Vec<TypeError>,
    pub(super) expr_types: FxHashMap<SpanKey, Type>,
    /// Each empty list literal `[]` synthesis typed `Vec[Error]`, with
    /// nothing reported: a binding or an expected type usually fixes it
    /// later. One still `Vec[Error]` at the end is refused there
    /// (B-2026-11-26-75).
    pub(super) silent_empty_lists: Vec<Span>,
    /// Spans whose recorded type is a `TypeParam` carrying a callable
    /// `Clone` (B-2026-09-03-26). Populated at record time because
    /// `clone_receiver_self_type`'s `TypeParam` arm discharges against
    /// `enclosing_bounds` — live scope state that is gone by the end-of-check
    /// sweep which builds [`TypeCheckResult::clonable_expr_spans`]. Every
    /// other arm is a pure function of the type, so only this one needs
    /// capturing in flight.
    pub(super) typeparam_clone_bound_spans: FxHashSet<SpanKey>,
    /// User-declared VALUE enum names (non-`shared`, non-`par`) — the set
    /// [`Self::validate_enum_payload_no_nested_enum`] tests a declared payload
    /// head against, hoisted so its instantiation-side complement
    /// (B-2026-09-10-13) tests against the SAME set. Two independently built
    /// sets would be free to drift, and the whole point of the pair is that
    /// one rule covers both spellings of one shape.
    pub(super) nested_enum_value_names: FxHashSet<String>,
    /// Watch list for that complement: for each user generic value enum, the
    /// `(variant, generic-param INDEX)` of every single payload declared AS one
    /// of the enum's own parameters. Those are exactly the payloads the
    /// declaration-site pass cannot judge — their declared head is `T`, never an
    /// enum name — so their nesting is decided by the type ARGUMENT instead.
    /// The index is into [`EnumInfo::generic_params`], the same positional basis
    /// that builds a `Type::Named`'s `args` (see `user_variant_value_type`).
    ///
    /// Empty for a program with no generic value enum, which is what keeps the
    /// `record_expr_type` probe free on ordinary code.
    pub(super) nested_enum_param_payloads: FxHashMap<String, Vec<(String, usize)>>,
    /// Offending instantiations found in flight, keyed
    /// `(enum, variant, nested enum head)` -> `(EARLIEST span, rendered type
    /// argument)`. The argument is carried rather than re-derived because the
    /// key holds only its HEAD — enough to dedup one offending relationship, but
    /// `G[G[R2]]` and `G[G[i64]]` share it, and a message naming `G[G]` would
    /// tell the author nothing about which instantiation to change. Deduped on that key
    /// for the reason the declared pass dedups on `(variant, head)`: one
    /// offending relationship is one diagnostic, however many expressions carry
    /// the type. Emitted at the end of `check()` by
    /// [`Self::emit_nested_enum_inst_errors`].
    pub(super) nested_enum_inst_offenders: FxHashMap<NestedEnumInstKey, NestedEnumInstSite>,
    /// See [`TypeCheckResult::vector_method_receivers`]. Populated at vector
    /// instance-method inference; moved into the result at the end.
    pub(super) vector_method_receivers: FxHashMap<SpanKey, (Type, usize)>,
    /// See [`TypeCheckResult::pointer_method_receiver_pointees`]. Populated
    /// at raw-pointer instance-method inference; moved into the result.
    pub(super) pointer_method_receiver_pointees: FxHashMap<SpanKey, TypeExpr>,
    /// Lexical depth of enclosing `unsafe { ... }` blocks. Incremented
    /// on entry to `ExprKind::Unsafe`, decremented on exit. Read at the
    /// `E_UNION_READ_REQUIRES_UNSAFE` (line 549 slice 2a) field-read
    /// gate: a union field read with `unsafe_depth == 0` is rejected.
    /// Future slices for borrow / literal gating consult the same flag.
    pub(super) unsafe_depth: usize,
    /// Lexical depth of enclosing comptime contexts — a `comptime { ... }`
    /// block or a `comptime fn` body. Incremented on entry, decremented on
    /// exit. Read by `resolve_identifier_type`: a bare type name used as a
    /// value (a `Type` pseudovalue) is only legal at comptime, so one with
    /// `comptime_depth == 0` is rejected with `E_TYPE_VALUE_AT_RUNTIME`.
    /// Substrate 2 — deferred.md § Comptime — Types as first-class values.
    pub(super) comptime_depth: usize,
    /// True while typechecking the immediate LHS of a `StmtKind::Assign`
    /// (`u.f = x`). The flag is set only at the topmost call into
    /// `infer_expr(target)`; `infer_field_access` captures it on entry
    /// and resets it to `false` so nested field accesses (`a.b.c = x`,
    /// where `a.b` is a *read* of `a`) still fire the union read gate.
    /// Compound assignment (`u.f += 1`) does NOT set the flag — the
    /// read-modify-write sequence reads `u.f` first, so the gate must
    /// fire there. Line 549 slice 2a — "field assignment is
    /// unconditionally safe" per design.md § FFI Unions.
    pub(super) assigning_lhs: bool,
    /// The whole place being written by a plain or compound assignment.
    /// Only that dereference, not nested reads, may be an ambiguous Map
    /// entry-copy write (B-2026-12-24-8).
    pub(super) entry_copy_write_target: Option<SpanKey>,
    /// The `c[k]` that is the whole target of a plain `c[k] = v`, which
    /// stores through `IndexSet` when `c`'s type implements it (design.md
    /// § `Index` and `IndexMut`, B-2026-10-14-47).
    pub(super) index_set_target: Option<SpanKey>,
    /// `Some("ref")` / `Some("mut ref")` while typechecking a call
    /// argument whose callee parameter type is `Type::Ref(_)` /
    /// `Type::MutRef(_)`. Consumed by `infer_field_access`'s union arm
    /// (line 549 slice 2b — `E_UNION_BORROW_REQUIRES_UNSAFE`): when a
    /// union field access lands inside a borrow context outside an
    /// `unsafe { ... }` block, the borrow-flavored diagnostic fires
    /// instead of the slice 2a read-flavored one. The field is taken
    /// (cleared) on the first union access inside the arg so nested
    /// non-borrow union reads still route through slice 2a, and is
    /// saved/restored around each `check_expr` arg call so outer
    /// contexts don't leak across siblings.
    pub(super) borrow_context: Option<&'static str>,
    /// True while typechecking a call argument whose callee parameter MUTATES
    /// THROUGH it — `mut ref T` or `mut Slice[T]`. The shared/par
    /// write-permission gate in `infer_field_access` consumes it
    /// (B-2026-08-06-4).
    ///
    /// Distinct from `borrow_context` on purpose, and the distinction is the
    /// whole point. That field answers "which UNION diagnostic flavor applies",
    /// and its doc records that `mut Slice[T]` deliberately does not count
    /// there (the slice-assignment contract is write-only, so no union storage
    /// is read). This one answers "is this argument a write", where the two
    /// spellings are the same operation and must gate identically — keying the
    /// rule on `borrow_context` is what let `zap(mut h.v)` past a gate that
    /// correctly refused `h.v = …` and `bump(mut h.v)`.
    ///
    /// Taken (cleared) on the first field access and saved/restored around each
    /// argument, exactly like `borrow_context`, so a nested read inside the
    /// same argument does not inherit the write context.
    pub(super) mut_through_param_arg: bool,
    pub(super) current_return_type: Option<Type>,
    /// Return-position `impl Trait` single-witness pinning. `Some((origin,
    /// trait_name))` while checking a function whose declared return type is a
    /// return-position existential, where `origin` is that existential's
    /// `SpanKey`. Every concrete witness type that flows into the return
    /// position (each branch of an `if`/`match` tail, each `return <expr>`) is
    /// recorded into `return_impl_trait_witnesses` via `check_assignable`; at
    /// the end of the body `check_impl_trait_single_witness` rejects the
    /// function if two or more *distinct* concrete witnesses were seen. Per
    /// design.md § `impl Trait`: a return-position
    /// existential is "one concrete return per monomorphization" — a body that
    /// yields `Fast` on one branch and `Slow` on another is ill-typed (it
    /// would need `dyn Trait`, which is P1-deferred). Without this the
    /// typechecker accepted such programs; the interpreter ran them via
    /// dynamic dispatch while codegen could not lower them — a silent
    /// run-vs-build divergence (B-2026-07-08-1). Saved/restored around each
    /// function walk so nested items don't leak state.
    pub(super) current_return_impl_trait: Option<(crate::resolver::SpanKey, String)>,
    /// Concrete witness types (display name + span + the witness `Type`)
    /// collected for the current function's return-position `impl Trait`. See
    /// `current_return_impl_trait`. The display name drives the
    /// multiple-witness diagnostic; the `Type` is what codegen needs, and is
    /// published to `impl_trait_return_witnesses` once the function's single
    /// witness is known.
    pub(super) return_impl_trait_witnesses: Vec<(String, Span, Type)>,
    /// Accumulating map: existential `origin` `SpanKey` -> the single concrete
    /// witness that flowed into it. Held as a `Type` rather than the exported
    /// `TypeExpr` so two bodies under one origin can be compared for agreement
    /// (`Type` is `PartialEq`; `TypeKind` is not); converted once at export.
    /// Published on `TypeCheckResult` for `lowering.rs` — see the public
    /// field's doc for why the rewrite is sound and why a contested origin is
    /// dropped.
    pub(super) impl_trait_return_witnesses: FxHashMap<SpanKey, Type>,
    /// Call sites whose generic solution bound a type param to an EXISTENTIAL:
    /// `(call span, param name, existential origin)`. The witness for that
    /// origin is not necessarily known yet — the defining body may be checked
    /// after the call site — so the entry is parked here and resolved into
    /// `call_type_subs` / `call_type_subs_mangle` at export, once every body
    /// has been walked. B-2026-08-22-12.
    pub(super) pending_existential_call_subs: Vec<(SpanKey, String, SpanKey)>,
    /// Call sites whose type parameter a literal's variable solves, still
    /// open when the call was recorded: `(call span, param, variable)`. The
    /// literal takes its type when its body ends, and the call's frames are
    /// recorded then (`default_literal_vars`, B-2026-11-08-44).
    pub(super) pending_literal_call_subs: Vec<(Span, String, TypeVarId)>,
    /// A call's bounds on a type parameter a literal's variable solves,
    /// still open at the call: `(call span, parameter, variable, bounds)`.
    /// `min(1.5, 2.5)` under `T: Ord` binds `T` to the two literals'
    /// variable, which takes `f64` only when the body ends; the bounds are
    /// checked then, as a typed `f64` is at the call (B-2026-11-25-36).
    pub(super) pending_literal_bounds: Vec<(Span, String, TypeVarId, Vec<crate::ast::TraitBound>)>,
    /// `let` bindings whose type is an EXISTENTIAL: `(pattern span,
    /// existential origin)`. Same deferral, same reason, as
    /// `pending_existential_call_subs` — resolved into `pattern_binding_types`
    /// at export. B-2026-08-22-12.
    pub(super) pending_existential_pattern_bindings: Vec<(SpanKey, SpanKey)>,
    /// Method calls on an EXISTENTIAL receiver whose result still names one
    /// of the trait's associated types: `(call node, trait name, existential
    /// origin)`. The projection stays opaque to the checker; at export the
    /// node's typed-HIR type is resolved through the origin's witness.
    pub(super) pending_existential_projections: Vec<(crate::ids::NodeId, String, SpanKey)>,
    /// A trait method called on a return-position `impl Trait` value on the
    /// MIR pipeline: `(call, method, origin)`. The typed HIR calls the
    /// witness's own method, which is known once every body is walked
    /// (B-2026-10-20-35).
    /// The fourth part is the receiver's `scope`: what each generic name the
    /// witness is written over stands for at this use (B-2026-11-06-26).
    #[allow(clippy::type_complexity)]
    pub(super) pending_existential_method_callees:
        Vec<(crate::ids::NodeId, String, SpanKey, Vec<(String, Type)>)>,
    /// Origins that saw two or more DISTINCT witnesses across the program and
    /// so must never be rewritten. Tracked separately from the map above
    /// because a later single-witness function must not resurrect an origin an
    /// earlier one poisoned.
    pub(super) impl_trait_contested_origins: FxHashSet<SpanKey>,
    /// LB3 — per-label collector stack for labeled-block break-with-value
    /// LUB inference. Pushed at labeled-block entry; each `Break { label:
    /// Some(name), value: Some(e) }` site appends `infer_expr(e)` to the
    /// matching frame; bare `break label` (no value) appends `Type::Unit`.
    /// Popped at labeled-block exit; the labeled block's type is the LUB
    /// of `tail_type` and the collected break types. Saved/restored at
    /// closure boundaries (LB4) so labels are lexical to the function-
    /// body control flow.
    ///
    /// B-2026-08-24-10 promoted this from a label-keyed list to a frame
    /// stack covering EVERY `break` target, which is what design.md
    /// § `loop` type inference has always specified. A `loop` now pushes
    /// a frame of its own, so its type is the LUB of its break values
    /// rather than an unconditional `Never`.
    pub(super) break_value_types: Vec<BreakFrame>,
    /// B-2026-07-31-18 — closure-scoped `return` collector. One frame per
    /// closure literal currently being inferred (innermost last); each
    /// `return E` inside a closure body pushes E's type here instead of
    /// checking against `current_return_type` (the ENCLOSING FN's return
    /// type — the wrong scope: per design.md § with_provider signature and
    /// ordinary closure semantics, `return` inside a closure returns from
    /// the closure). The closure arm pops its frame after body inference
    /// and unifies the collected types with the body's tail type to
    /// produce the closure's return type. B-2026-07-31-19 extends the frame
    /// with `?`-demand collection: each `?` site in the body records its
    /// operand's Err type (Result form) or Option-ness, and the closure arm
    /// solves the closure's `Result[T, E]` / `Option[T]` from tail +
    /// returns + demands.
    pub(super) closure_return_types: Vec<ClosureReturnFrame>,
    pub(super) current_self_type: Option<Type>,
    /// Whether the current method's `self` is a borrow (`ref self`, or a
    /// bare `self` D5 made one): `self` is typed as the bare type.
    pub(super) current_self_borrowed: bool,
    /// B-2026-09-28-73 — inside `impl[T] G[T]` the receiver is typed as the
    /// ERASED `G` (see the fallback arm of `check_impl_block`'s `self_type`),
    /// while `G[T]` written in a signature, and a constructor like `G.Y` in
    /// the body, carry their args. This holds the impl target WITH its args,
    /// set only while that erasure is in effect in a GENERIC impl, so `check_assignable` can
    /// read the erased `G` as the `G[T]` it stands for.
    pub(super) current_impl_target: Option<Type>,
    /// B-2026-10-05-91 — inside a CONCRETE `impl G[i64]` the receiver is
    /// typed as the same erased `G`, so a field declared `v: T` read off it
    /// came back as the bare parameter `T` and every operation on it was
    /// refused. This holds the impl target WITH its concrete args, set only
    /// while that erasure is in effect in a fully-concrete impl over a
    /// generic struct, so a field read on the erased receiver can substitute
    /// them (`field_type_with_receiver_args`).
    pub(super) current_concrete_impl_target: Option<Type>,
    /// FE-3c — true while type-checking the body of a `#[gpu]` function, so
    /// the closure-capture hook (`closure_type_with_capture_inference`) can
    /// reject closures that capture host (non-`GpuSafe`) state. Saved/
    /// restored around each function body in `check_function`.
    pub(super) current_fn_is_gpu: bool,
    /// B-2026-08-08-2 — the `frozen` PARAMETER names of the function being
    /// checked.
    ///
    /// `frozen T` lowers to `ref T` in the parser, deliberately: that is what
    /// buys the borrow calling convention codegen needs (measured 0/0 refcount
    /// traffic, and it stays 0/0 with the rc-elide pass off, so the zero is the
    /// convention rather than an optimisation). The cost is that a frozen
    /// parameter reads as `ref Node` where the surface says `Node`, and a
    /// container store then fails on a mismatch the author never wrote.
    ///
    /// Consulted ONLY to strip that one `Ref` at a store site whose ownership
    /// side already admits the frozen handle. It is not a general `ref T` → `T`
    /// coercion: for an ordinary `ref` parameter that relaxation is a
    /// double-free (B-2026-07-18-31, the rule `types_compatible` still
    /// enforces), and it stays enforced because this set contains only
    /// parameters the escape checker governs.
    pub(super) current_fn_frozen_params: FxHashSet<String>,
    /// This function's `let x = freeze place;` bindings, saved and restored
    /// with the set above. Read only by the `par` cross-task check, which
    /// lets a `frozen` handle into a branch (B-2026-10-19-46).
    pub(super) current_fn_frozen_lets: FxHashSet<String>,
    /// This function's `let f = |..| ..;` bindings, saved and restored with
    /// the sets above: such a function value's environment is in sight, so
    /// its type is not erased and it may cross a task boundary unmarked,
    /// where `fn_env_cross_task.rs` checks the environment (core semantics
    /// §6.3, B-2026-11-01-26).
    pub(super) current_fn_closure_lets: FxHashSet<String>,
    /// For each of this function's bindings whose type is declared with an
    /// unmarked function type in sight (a parameter, a `let` annotation, the
    /// return type of the function a `let` is bound from), where `+
    /// CrossTask` goes: the `E_NOT_CROSS_TASK` fix-it.
    pub(super) current_fn_fn_markers: FxHashMap<String, Span>,
    /// Each use of a local binding by name, for a diagnostic that points
    /// back at the binding's declaration (B-2026-11-02-13).
    pub(super) local_ident_uses: FxHashMap<SpanKey, String>,
    /// Set while the constant-initializer walker checks a `const` under
    /// strict check (B-2026-10-22-19). design.md § Constants admits no calls,
    /// so the module-binding special forms (`Vec.new()`, `LazyLock.new`, ...)
    /// are refused, and the diagnostic speaks of a constant.
    pub(super) const_init_strict: bool,
    /// The strict walk is checking an `effect resource R: T = e;` default
    /// (core-semantics.md §14.14), which names the resource in its refusal.
    pub(super) const_init_resource_default: bool,
    /// Set while `check_module_binding_init` judges a field's
    /// `#[serde(default: expr)]`, which design.md §9 holds to the constant
    /// expressions a `const` initializer accepts (B-2026-11-06-27 item 11).
    pub(super) const_init_serde_default: bool,
    /// This function's BORROWED parameter names — every `ref T` / `mut ref T`
    /// parameter, plus `self` under `ref self` / `mut ref self`. B-2026-09-01-4.
    ///
    /// Saved and restored around each body check on exactly the terms
    /// `current_fn_frozen_params` above is, so a nested item walk (an impl
    /// method, a trait default body) does not inherit the enclosing
    /// signature's borrows.
    ///
    /// Read by `warn_borrow_projection_copy`, which needs the root of a
    /// projection chain to be a BORROW. It reads the declared parameter mode
    /// rather than the root expression's inferred type on purpose: `expr_types`
    /// is keyed by span, and a projection's root shares its start offset with
    /// the whole chain (the overwrite hazard `map_entry_lint` documents for the
    /// same reason), so `s` in `s.r` reads back as the type of `s.r`.
    pub(super) current_fn_ref_params: FxHashSet<String>,
    /// Arguments checked as a `ref`/`mut ref` to a function value handed to
    /// a function slot, which MIR forwards over the reference
    /// (`erase_operand`); the ownership pass checks their kind
    /// (B-2026-11-19-141).
    pub(super) fn_ref_slot_args: FxHashSet<SpanKey>,
    /// A function-valued binding handed to an owned function slot (not a
    /// bare, borrowed one): the slot calls what it is given, so the
    /// ownership pass refuses a borrowed `MutFn` there (B-2026-11-20-9).
    pub(super) fn_owned_slot_args: FxHashSet<SpanKey>,
    /// B-2026-10-14-27 — the `*r` operands of a comparison being inferred.
    /// `==` and `<` borrow `*r` (design.md § `*` and `ref` in expressions),
    /// so a deref there moves nothing out of the borrow.
    pub(super) borrowed_deref_operands: FxHashSet<SpanKey>,
    /// Whether the function being checked takes `mut ref self` (a library
    /// method that hands out `mut ref` parts of its receiver).
    pub(super) current_fn_mut_self: bool,
    /// Whether the function being checked is a `pub fn`, whose parameters'
    /// `own` is part of the package's API.
    pub(super) current_fn_is_pub: bool,
    /// This function's parameters (and `self`) that borrow only because D5
    /// reads a bare parameter as a borrow, each with where `own ` would be
    /// written to make it owned. Feeds the give-away diagnostic in
    /// `check_expr`.
    pub(super) current_fn_d5_params: FxHashMap<String, Span>,
    /// The cursor steps of the function being checked, settled once its
    /// body is ([`D5CursorStep`]).
    pub(super) d5_cursor_steps: Vec<D5CursorStep>,
    /// The names in `current_fn_d5_params` that are a closure literal's
    /// parameters, so the give-away diagnostic spells the fix `|x: own T|`.
    pub(super) closure_d5_params: FxHashSet<String>,
    /// For a binding of a closure's annotated tuple-pattern parameter, how
    /// its `own` fix is spelled (`|(stack, most): own (Vec[i64], i64)|`),
    /// in place of the single name's `|x: own T|` (B-2026-11-18-87).
    pub(super) closure_d5_spellings: FxHashMap<String, String>,
    /// Spans at which a `frozen` PARAMETER was read as a value. B-2026-08-08-11.
    ///
    /// `frozen T` lowers to `TypeKind::Ref(T)` at parse time (B-2026-08-01-33 —
    /// non-owning is what `ref` already means, and reusing the borrow vocabulary
    /// is what let codegen stay untouched), so every phase past the parser sees
    /// a borrow — INCLUDING the one that formats type names. A mismatch on such
    /// a parameter therefore read `found 'ref Node'`: a type the author never
    /// wrote and cannot find in their source. Recorded here so the renderer can
    /// name the surface spelling; nothing about lowering changes.
    pub(super) frozen_param_use_spans: FxHashSet<SpanKey>,
    /// True when type-checking inside a defer/errdefer block.
    pub(super) in_defer: bool,
    /// True while an `ensures` body is checked, where `old(e)` is `e`'s
    /// value at entry and so has `e`'s type (B-2026-10-31-30).
    pub(super) in_ensures: bool,
    /// B-2026-07-02-7: span of a suffixed integer literal that is the direct
    /// operand of a unary `-` (`-128i8`). The Unary arm validates the NEGATED
    /// value against the suffix's range; the Integer arm must then skip its
    /// positive-operand check for that span (bare `128i8` is out of range,
    /// `-128i8` is not).
    pub(super) neg_validated_suffixed_literal: Option<(usize, usize)>,
    /// Unsuffixed integer literals outside `i64` (B-2026-10-15-54). Such a
    /// literal is legal only where its type ends up wider or unsigned, which
    /// is known only once its expression's type is final, so `check` range-
    /// checks each one against the type recorded at its span after
    /// `check_items`.
    pub(super) wide_int_literals: Vec<(Span, i128)>,
    /// B-2026-11-16-340 — unsuffixed float literals past `f16`'s range,
    /// with their values. The lexer range-checks a literal against `f64` or
    /// its suffix's type; a context gives an unsuffixed one a narrower type
    /// only later, so `check` range-checks each against the type recorded
    /// at its span after `check_items`.
    pub(super) narrow_float_literals: Vec<(Span, f64)>,
    /// B-2026-11-07-3 — the literal variables of the bodies being checked,
    /// innermost body last: each body defaults its own when it ends
    /// ([`Self::default_literal_vars`]).
    pub(super) body_literal_vars: Vec<LiteralVarSite>,
    /// The `expr_types` spans recorded with a literal's variable in their
    /// type, re-read by [`Self::default_literal_vars`].
    pub(super) literal_typed_spans: Vec<SpanKey>,
    /// Comparisons that left a binding's literal open beside a narrower
    /// integer (`i < n` with `let i = 0;` and `n: i32`): judged for mixed
    /// signedness once the body's literals are settled (design.md §8
    /// Literals, B-2026-11-14-1). Left operand, right operand, operator span.
    pub(super) deferred_literal_compares: Vec<(Expr, Expr, Span)>,
    /// The expression whose literal variable [`Self::infer_expr`] leaves
    /// open ([`Self::infer_expr_open`]).
    pub(super) open_literal_expr: Option<crate::ids::NodeId>,
    /// Literal variables a generic call left open at a parameter its result
    /// carries (a `scan` state): while the call's other arguments (its
    /// closure) are checked, a read of one does not settle it, so the
    /// result's use fixes it (design.md §8 Literals, B-2026-11-11-61).
    pub(super) held_open_literals: Vec<TypeVarId>,
    /// Closure parameter names of the bodies being checked: an index by
    /// one settles as before (B-2026-12-04-24 rework).
    pub(super) closure_param_stack: Vec<Vec<String>>,
    /// Unannotated closure parameters' fresh variables in the body being
    /// checked, and the literals an operator made them share, held open
    /// until the body ends (design.md §8 Type variables, B-2026-11-24-15).
    pub(super) open_closure_param_vars: std::collections::HashSet<TypeVarId>,
    pub(super) open_closure_param_literals: Vec<TypeVarId>,
    /// The tuple literal whose numbers [`Self::infer_element_open`] opens.
    pub(super) open_tuple_literal: Option<crate::ids::NodeId>,
    /// The values a closure checked against a return type its callee
    /// leaves open gives (its tail, each branch of a tail `if` or `match`):
    /// a number among them, or a list of numbers, is open as a `let`'s
    /// value is (`TypeChecker::open_closure_values`, B-2026-11-11-86).
    pub(super) open_closure_values: FxHashSet<crate::ids::NodeId>,
    /// The result a `map` / `filter_map` closure gives, when the `collect`
    /// its adaptor feeds names an array element: `d.iter().map(|e| [..])`
    /// collected into a `Vec[Array[i64, 3]]` checks the closure's literal
    /// against `Array[i64, 3]` (design.md § List literals, B-2026-11-16-181).
    pub(super) closure_result_hints: FxHashMap<crate::ids::NodeId, Type>,
    /// `let job = ref o.job;` out of a bare parameter `o`, by binding name:
    /// the span of the `ref ` a give-away fix deletes when it takes `o`
    /// `own` (B-2026-11-16-206).
    pub(super) d5_ref_lets: FxHashMap<String, Span>,
    /// `let g = || w;` whose closure returns the bare parameter `w`, by
    /// binding name: `w`, which a give-away of `g()` takes `own`
    /// (B-2026-11-16-207).
    pub(super) d5_closure_returns: FxHashMap<String, String>,
    /// The arguments of every call and method call met so far: a
    /// `collect()` there may collect into a `Vec[T]` for a `Slice[T]` slot,
    /// since the temporary outlives the call (B-2026-11-15-21).
    pub(super) call_arg_exprs: FxHashSet<crate::ids::NodeId>,
    /// The `match` being inferred joins its arms' literals into one open
    /// variable (`TypeChecker::open_literal_join`, B-2026-11-10-49).
    pub(super) open_match_arms: bool,
    /// The target of the compound assignment being checked: an open literal
    /// operand takes its type when it is fixed (design.md §8, kata 2103).
    pub(super) compound_assign_target: Option<crate::ids::NodeId>,
    /// The spans of [`Self::wide_int_literals`] an integer context has
    /// already range-checked.
    pub(super) wide_int_literals_judged: FxHashSet<SpanKey>,
    /// Spans that already produced a `redundant_suffix` warning
    /// (B-2026-08-20-36). `infer_expr` is NOT memoized — bidirectional
    /// checking re-infers the same literal — so without this the same
    /// `42i64` warns once per visit. Keyed on `(offset, length)` like the
    /// other span-keyed state above.
    pub(super) redundant_suffix_reported: rustc_hash::FxHashSet<(usize, usize)>,
    /// Pattern bindings already reported as `BindingNameClass`, by offset:
    /// a pattern is re-checked under bidirectional inference.
    pub(super) binding_class_reported: rustc_hash::FxHashSet<usize>,
    /// `vec![..]` literals already warned on, by `(offset, length)`.
    pub(super) vec_macro_reported: rustc_hash::FxHashSet<(usize, usize)>,
    /// The trait aliases and type alias `impl Trait`s refused at their
    /// declaration (B-2026-11-16-298), whose uses are not reported again.
    pub(super) refused_deferred: rustc_hash::FxHashSet<String>,
    /// The `opt.is_ok()` / `opt.is_err()` calls already warned about, by the
    /// call's closing `)`, which a re-inference visits again
    /// (B-2026-11-09-21).
    pub(super) option_result_predicates_reported: rustc_hash::FxHashSet<usize>,
    /// The deprecated `s.slice(a, b)` calls already warned about, by the
    /// call's closing `)` (B-2026-11-25-63).
    pub(super) string_slice_reported: rustc_hash::FxHashSet<usize>,
    /// Casts `redundant_cast` / `lossless_cast` already reported, for the
    /// same reason.
    pub(super) cast_lints_reported: FxHashSet<SpanKey>,
    /// Casts whose operand was a literal no use had fixed yet when the cast
    /// was checked, with their types and slot: `redundant_cast` and
    /// `lossless_cast` judge them once the body's literals have their
    /// types (B-2026-11-26-1).
    pub(super) open_number_casts: Vec<(Expr, Type, Type, Option<Type>, OpenCastSite)>,
    /// The `x.clone()` arguments `redundant_clone` already reported, for the
    /// same reason (B-2026-11-14-3).
    pub(super) clone_lints_reported: FxHashSet<SpanKey>,
    /// The root name of each method call's receiver being inferred,
    /// innermost last (`None` for a receiver that is no named place):
    /// `redundant_clone` leaves `v.m(v.clone())` alone, since the call may
    /// write `v` while the argument borrows it.
    pub(super) call_receiver_roots: Vec<Option<String>>,
    /// The type `check_expr` wants of each `as` cast being checked, by span,
    /// so the cast can tell a lossless widening that happens implicitly
    /// there. A stack: a cast inside the operand of another (`f(c as i32)
    /// as i64`, kata 2105's adapter) is checked while the outer one waits,
    /// and a single slot lost the outer one's.
    pub(super) pending_cast_expected: Vec<(SpanKey, Type)>,
    /// Each `as` cast checked with no expected type, by node: its source and
    /// target types, for the `lossless_cast` lint on an operator operand
    /// (B-2026-11-03-12).
    pub(super) operand_casts: FxHashMap<crate::ids::NodeId, (Type, Type)>,
    /// Spans of inline associated-type bindings that already reported
    /// `E_UNKNOWN_ASSOC_TYPE_BINDING` (B-2026-08-22-4). A signature's return
    /// type is lowered more than once — once when the function's type is
    /// registered, again while checking its body — and the check lives in
    /// lowering, so without this the same typo reports once per lowering.
    /// Keyed on `(offset, length)` like `redundant_suffix_reported` above.
    pub(super) assoc_binding_typos_reported: rustc_hash::FxHashSet<(usize, usize)>,
    /// `?` cross-error From conversions (span → target error type name).
    pub(super) question_conversions: FxHashMap<SpanKey, String>,
    /// `?` unwrapped Ok/Some payload type (span → payload `TypeExpr`). See the
    /// public copy on `TypeCheckResult`. B-2026-07-13-19.
    pub(super) question_ok_payload_types: FxHashMap<SpanKey, TypeExpr>,
    /// B-2026-07-31-20 — `let`-RHS with_provider call result types
    /// (span of the wp CALL -> TypeExpr). See the public copy on
    /// `TypeCheckResult`.
    pub(super) wp_result_types: FxHashMap<SpanKey, TypeExpr>,
    /// B-2026-08-27-1 — a DIRECT `T.from(x)` / `T.try_from(x)` whose `(T,
    /// member)` group has more than one impl: the span of the CALL → the
    /// resolved impl's dispatch segment. Lowering rewrites the path's head
    /// segment to it so the backends reach the impl the argument selected.
    pub(super) assoc_conversion_dispatch: FxHashMap<SpanKey, String>,
    /// `x.into()` conversions (span of the MethodCall → target type name).
    pub(super) into_conversions: FxHashMap<SpanKey, String>,
    /// `x.try_into()` conversions (span of the MethodCall → target type name,
    /// where target is the `T` extracted from `Result[T, E]`).
    pub(super) try_into_conversions: FxHashMap<SpanKey, String>,
    /// String-receiver `s.parse()` conversions (span of the MethodCall → target
    /// numeric type name from the expected `Option[T]`). Lowering rewrites to
    /// `T.parse(s)`.
    pub(super) parse_conversions: FxHashMap<SpanKey, String>,
    /// Enum names that derive `Display(snake_case)`. Populated during
    /// `env_add_enum`; transferred to `TypeCheckResult`.
    pub(super) display_snake_case_enums: FxHashSet<String>,
    /// MethodCall span → `Type.method` canonical callee key. See the
    /// matching field on `TypeCheckResult` for the full rationale.
    pub(super) method_callee_types: FxHashMap<SpanKey, String>,
    /// See [`TypeCheckResult::user_operator_calls`].
    pub(super) user_operator_calls: FxHashMap<SpanKey, String>,
    /// See [`TypeCheckResult::user_operator_impls`].
    pub(super) user_operator_impls: FxHashMap<SpanKey, String>,
    /// Working half of `TypeCheckResult::method_impl_dispatch`.
    pub(super) method_impl_dispatch: FxHashMap<(SpanKey, String), String>,
    /// Working half of `TypeCheckResult::ufcs_calls`.
    pub(super) ufcs_calls: FxHashMap<SpanKey, String>,
    /// The expected type of the `Trait.name(..)` call being checked, by
    /// the call's span: its `Self` picks the impl
    /// (`method_ufcs::trait_call_by_expected`).
    pub(super) trait_call_expected: Option<(SpanKey, Type)>,
    /// Set while an unsuffixed literal operator tree is synthesized before
    /// its promotion to a narrower or wider context type, which judges its
    /// constant shift amounts at that type instead (B-2026-11-16-323).
    pub(super) promoting_literal_tree: bool,
    /// Constant shift amounts over a literal whose type is not settled yet,
    /// judged by [`Self::default_literal_vars`] (B-2026-11-16-323).
    pub(super) pending_const_shifts: Vec<(types::TypeVarId, i128, Span)>,
    /// The `Trait.name(..)` calls an expected type routed to an impl, and
    /// the `Trait.m(x)` / `Type.m(x)` calls typed as `x.m()`: their callee
    /// is the impl's, never the trait's declaration the path names.
    pub(super) routed_trait_calls: FxHashSet<crate::ids::NodeId>,
    /// `TypeCheckResult::node_dyn_coercions` by impl block and span, until
    /// `check` maps them to nodes (`dyn_coercion_nodes`).
    pub(super) dyn_coercion_spans: FxHashMap<dyn_trait::CoercionKey, (Type, Type)>,
    /// Working half of `TypeCheckResult::method_default_fills`.
    pub(super) method_default_fills: FxHashMap<(SpanKey, String), Vec<crate::ast::CallArg>>,
    /// Working half of `TypeCheckResult::node_default_fills`.
    pub(super) node_default_fills: FxHashMap<crate::ids::NodeId, Vec<crate::ast::CallArg>>,
    /// Working half of `TypeCheckResult::node_let_uninit_types`.
    pub(super) node_let_uninit_types: FxHashMap<crate::ids::NodeId, Type>,
    /// Declared defaults for every instance METHOD, keyed `"Type.method"`.
    /// Built once from the program (`default_args::method_default_table`);
    /// consulted only after the impl is resolved, so the key is exact.
    pub(super) method_defaults:
        std::collections::HashMap<String, crate::default_args::FnDefaultInfo>,
    /// Free and associated functions with named parameters, keyed `"f"` and
    /// `"Type.f"` (`default_args::named_param_table`), so a call the
    /// default fill declined gets a diagnostic about its labels rather than
    /// an arity count.
    pub(super) named_fns: std::collections::HashMap<String, crate::default_args::FnDefaultInfo>,
    /// `std.log`'s level functions by the names the program calls them
    /// ([`crate::log_calls`]): a call left with fields broke a label rule.
    pub(super) log_level_fns: std::collections::HashSet<String>,
    /// The `field` calls the `std.log` rewrite made, by span: the field's
    /// label, and its value's span and text (for the `Serialize` error).
    pub(super) log_fields: std::collections::HashMap<SpanKey, (String, Span, String)>,
    /// Working half of `TypeCheckResult::method_impl_type_subs`.
    pub(super) method_impl_type_subs: FxHashMap<(SpanKey, String), FxHashMap<String, String>>,
    /// B-2026-08-13-8 — qualified dispatch segments for impls whose head name is
    /// not a unique identity, computed once from the program AST via the same
    /// shared helper codegen and the interpreter use. Keyed by impl-target span.
    pub(super) impl_dispatch_names: crate::impl_dispatch::ImplDispatchNames,
    /// Container-path spans whose recorded USER hasher has already been
    /// validated (B-2026-08-22-6). One annotation can be lowered more than once
    /// — a `let`'s declared type is lowered again when inference re-visits the
    /// slot — and the "does not implement `BuildHasher`" error is attached to
    /// the path span, so without this the same misspelling reports twice.
    pub(super) checked_container_hashers: FxHashSet<SpanKey>,
    /// B-2026-10-27-25: `Map` / `Set` writes whose key has been judged
    /// against `Hash + Eq`, the type-parameter declarations already told
    /// they need it, and the concrete keys already refused (so a method
    /// call on the same table does not report the key twice). The check
    /// goes live once declarations have been judged.
    pub(super) checked_table_keys: FxHashSet<SpanKey>,
    /// B-2026-10-28-2: the bounded generic structs and enums, and the writes
    /// of one already judged.
    pub(super) adt_bounds: Option<std::rc::Rc<adt_bounds::AdtBounds>>,
    pub(super) checked_adt_writes: FxHashSet<SpanKey>,
    pub(super) reported_table_key_params: FxHashSet<SpanKey>,
    pub(super) reported_table_keys: FxHashSet<String>,
    pub(super) table_keys_live: bool,
    /// B-2026-10-27-33: type-parameter declarations already told they
    /// need `CrossTask`.
    pub(super) reported_cross_task_params: FxHashSet<SpanKey>,
    /// B-2026-11-18-25: the bounds a program function's body implies for its
    /// type parameters, by function key, checked at each call.
    pub(super) implied_param_bounds: FxHashMap<String, Vec<implied_param_bounds::ImpliedBound>>,
    /// See [`TypeCheckResult::direct_iter_terminals`].
    pub(super) direct_iter_terminals: FxHashSet<SpanKey>,
    /// MethodCall span → receiver type-parameter name. See the matching field
    /// on `TypeCheckResult` for the full rationale (B-2026-07-03-24).
    pub(super) method_typeparam_receiver: FxHashMap<SpanKey, String>,
    /// MethodCall span → resolved `"Trait.method"` key for a single-bound
    /// generic-receiver dispatch. See the matching `TypeCheckResult` field
    /// (B-2026-07-08-6 secondary — ownership arg-mode of a generic trait call).
    pub(super) method_typeparam_trait_key: FxHashMap<SpanKey, String>,
    /// Working half of `TypeCheckResult::method_typeparam_trait_args`.
    pub(super) method_typeparam_trait_args: FxHashMap<SpanKey, Vec<Type>>,
    /// Method calls on a concrete receiver answered by a blanket impl over
    /// its own parameter (`5.twice()` of `impl[T: Display] Twice for T`).
    /// They record no `Type.method` callee: the MIR builder finds the blanket
    /// impl through `method_typeparam_trait_key`, as under a bound.
    pub(super) blanket_method_spans: FxHashSet<SpanKey>,
    /// Call span → callee `Fn(..)` `TypeExpr` for a closure-VALUE call through
    /// a non-identifier callee. See the public copy on `TypeCheckResult` for
    /// the full rationale.
    pub(super) fn_value_callee_types: FxHashMap<SpanKey, TypeExpr>,
    pub(super) fn_value_param_types: FxHashMap<SpanKey, Vec<Type>>,
    pub(super) error_fix_diffs: FxHashMap<SpanKey, Vec<crate::resolver::TextEdit>>,
    /// See [`TypeCheckResult::trait_locked_params`].
    pub(super) trait_locked_params: FxHashMap<usize, Option<usize>>,
    /// See [`TypeCheckResult::fix_awaits_binding`].
    pub(super) fix_awaits_binding: FxHashMap<usize, usize>,
    /// B-2026-12-02-6: each index of an unannotated list of string literals:
    /// the index's object, the list's binding and its name.
    pub(super) literal_list_sites: Vec<(Span, Span, String)>,
    /// The bindings of those lists the annotation is already offered on.
    pub(super) literal_list_annotated: Vec<usize>,
    /// Where a closure's value is `opt.unwrap_or(default)` (or `opt ??
    /// default`), by the `.into_iter()` site recorded for it: the end of
    /// `opt` and the default's span (B-2026-11-21-47).
    pub(super) into_iter_default_sites: FxHashMap<usize, (Span, Span)>,
    /// The closure parameters in scope that hold items of literal ranges,
    /// innermost last, with each range's first literal
    /// (`range_literal_sources`, B-2026-11-19-29 / -33).
    pub(super) range_param_sources: Vec<(String, Vec<range_literal_sources::RangeLiteral>)>,
    /// `let` bindings of the current function whose value's items come from
    /// literal ranges (`let next = (0..16).find(..).unwrap();`), with those
    /// ranges' first literals, latest last (kata 1720, B-2026-11-20-46).
    pub(super) range_let_sources: Vec<(String, Vec<range_literal_sources::RangeLiteral>)>,
    /// A use of such a parameter, or a `collect` over such items, by span:
    /// a narrowing refused there offers the ranges' suffixes.
    pub(super) range_source_uses: FxHashMap<SpanKey, Vec<range_literal_sources::RangeLiteral>>,
    /// See [`TypeCheckResult::par_stmt_branches`].
    pub(super) par_stmt_branches: FxHashMap<SpanKey, ParStmtBranches>,
    /// Each tuple literal's elements by its span (B-2026-11-09-96).
    pub(super) tuple_literal_elems: FxHashMap<SpanKey, Vec<TupleElem>>,
    /// `let key = (start, name);` with no annotation: the binding's offset
    /// and the tuple literal's span, so a later use of `key` refused for a
    /// borrowed element is answered at the literal (kata 1396).
    pub(super) tuple_let_sites: FxHashMap<usize, Span>,
    /// A `match`/`if let` over `v.last_mut()` or `v.first_mut()`, keyed by
    /// the receiver's span: the whole expression's span and its rewrite
    /// through an index, which the refusal of the method carries
    /// (`rust_last_mut`, B-2026-11-08-46).
    pub(super) end_mut_rewrites: FxHashMap<SpanKey, (Span, String)>,
    /// B-2026-11-10-51: `let x = v.last_mut().unwrap();`'s rewrite, keyed
    /// by the receiver's span.
    pub(super) end_mut_let_rewrites: FxHashMap<SpanKey, Vec<crate::resolver::TextEdit>>,
    /// B-2026-11-20-12: `while c.is_some() { c = mut ref
    /// c.as_mut().unwrap().f; }`'s rewrite to the cursor walk, keyed by the
    /// `mut ref`'s span.
    pub(super) cursor_walk_rewrites: FxHashMap<SpanKey, Vec<crate::resolver::TextEdit>>,
    /// The `?`s in a `fn main()` that returns `()`, which `check_function`
    /// fixes by declaring a `Result` return (B-2026-11-07-43), each with its
    /// operand's error type and whether that converts to `AnyError`; `None`
    /// for an `Option` operand.
    pub(super) unit_main_questions: Vec<(Span, Option<(Type, bool)>)>,
    /// Spans of the expressions that bind looser than a postfix `.`
    /// (`*r`, `-x`, `a + b`, `x as T`, a range, a closure): a fix that
    /// appends `.to_string()` / `.clone()` to one of these must wrap it in
    /// parentheses first, or the call binds to its last operand
    /// (`*r.to_string()`, B-2026-11-03-24).
    pub(super) loose_expr_spans: FxHashSet<SpanKey>,
    /// The `mut` arguments of a generic `mut ref T` parameter whose `T` is
    /// a reference, by the argument's span: the slot collapsed to that
    /// `ref` (a borrow of a borrow is the borrow), the call is refused there,
    /// and §5.9's write check does not report the argument again
    /// (B-2026-11-20-6).
    pub(super) collapsed_mut_ref_args: FxHashSet<SpanKey>,
    /// Each `x.as_str()` call with no arguments, by the call's span: the
    /// receiver's span. Where a `ref String` is wanted and the receiver is a
    /// `String`, the fix drops the `.as_str()` rather than appending
    /// `.to_string()` to it, a copy of text the place already holds
    /// (B-2026-11-03-28).
    pub(super) as_str_calls: FxHashMap<SpanKey, Span>,
    /// Each `ref x` expression, by its span: the operand's span. Where a
    /// `Str` is wanted outside a call argument, the fix writes `x.as_str()`
    /// in its place (B-2026-11-13-74).
    pub(super) ref_operand_spans: FxHashMap<SpanKey, Span>,
    /// While a method call's arguments are checked: the receiver's
    /// substitution (`Self` and the impl's parameters), which a
    /// function-trait bound on the method (`F: MutFn(own Self.Item) -> U`)
    /// is read under.
    pub(super) call_bound_receiver_subs: Option<std::collections::HashMap<String, SubstValue>>,
    /// The method calls being checked, innermost last: where the receiver
    /// ends and where each argument ends, when an appended `.cloned()` can
    /// go there. A bound that ties an argument's `Item` to the receiver's
    /// (`chain`'s `J: Iterator[Item = Self.Item]`) offers `.cloned()` on
    /// the side that yields `ref T`.
    pub(super) method_call_ends: Vec<(Option<usize>, Vec<Option<usize>>)>,
    /// The enclosing function's type parameters a trait method's signature
    /// names through a type-parameter receiver (`Self` = `I`): the call's
    /// instantiation keeps them as they are rather than minting a variable
    /// for each (B-2026-10-21-60).
    pub(super) call_rigid_params: Vec<String>,
    /// B-2026-11-06-7: each generic call whose type kept a parameter
    /// nothing at the call fixed, with those variables, judged at the end of
    /// `check` (`report_unsolved_call_vars`).
    pub(super) unsolved_call_vars: Vec<(Span, Vec<(types::TypeVarId, String)>)>,
    /// Pointee variables a sized raw-pointer method already reported as
    /// `E_RAW_POINTER_UNRESOLVED_POINTEE`, so the end-of-body inference
    /// error does not repeat it.
    pub(super) reported_pointee_vars: HashSet<types::TypeVarId>,
    /// B-2026-11-17-144: method calls on a closure parameter nothing had
    /// typed yet, judged at the end of `check`.
    pub(super) open_receiver_calls: Vec<open_receiver::OpenReceiverCall>,
    /// B-2026-11-18-44: the `fold` calls whose arguments are being checked.
    pub(super) fold_seed_frames: Vec<fold_seed_widen::FoldSeedFrame>,
    /// B-2026-11-10-8: an operator whose operands are both a variable
    /// nothing has typed yet (`|x, n| x + n`, typed by a later `f(1, 2)`),
    /// judged at the end of `check` (`discharge_deferred_operand_vars`).
    pub(super) deferred_operand_vars: Vec<(BinOp, types::TypeVarId, Span)>,
    /// A cast whose operand is a variable nothing has typed yet
    /// (`Some(b) => b as i64` on a `fold` seeded with `None`, which the
    /// closure's own result types later), judged at the end of `check`
    /// (`discharge_deferred_casts`, B-2026-12-04-63). The flag records
    /// whether an error was already reported when the cast was set aside.
    pub(super) deferred_casts: Vec<(types::TypeVarId, Type, Span, bool)>,
    /// An index whose type is still an open inference variable
    /// (`ans[q]` with `q` popped from an unannotated `Vec.new()` whose
    /// element a later `push` fixes), judged at the end of `check`
    /// (`discharge_deferred_index_vars`, B-2026-12-02-210).
    pub(super) deferred_index_vars: Vec<(types::TypeVarId, Span)>,
    /// An array literal whose every element is a bare `collect()`: the
    /// shared element variable and the elements, bound at the end of
    /// `check` once a later use fixes the variable (B-2026-12-05-4).
    pub(super) deferred_collect_arrays: Vec<(types::TypeVarId, Vec<Expr>)>,
    /// A `Secret[T].ct_eq` call's receiver type, judged at the end of
    /// `check` once `T` is settled (`discharge_deferred_ct_eq`): `ct_eq` is
    /// defined only for `Secret[String]` and `Secret[Vec[u8]]`.
    pub(super) deferred_ct_eq: Vec<(Type, Span)>,
    /// B-2026-11-07-9: the same for a call's `const` parameters only its
    /// result names, judged with them.
    pub(super) unsolved_call_consts: Vec<(Span, Vec<(types::ConstVarId, String)>)>,
    /// The length of each `s.try_into_array()`, which only the expected
    /// type fixes; one nothing fixed is reported at the end (B-2026-11-15-77).
    pub(super) unsolved_array_lens: Vec<(Span, types::ConstVarId)>,
    /// A block's or a bare arm's tail that names a view binding (a `ref`
    /// pattern binding, a bare `for` element), by span: the binding's scope
    /// is gone when a lent call argument's tails are judged after the
    /// match (B-2026-11-15-133).
    pub(super) view_tail_spans: std::collections::HashSet<SpanKey>,
    /// B-2026-11-08-19: the variables standing for an unannotated
    /// collection's element, key or value (`Vec.new()`'s `T`). The first
    /// `ref T` with `T: Copy` that solves one solves it to `T` (design.md §8).
    pub(super) collection_vars: FxHashSet<types::TypeVarId>,
    /// `Atomic.new(v)` arguments still a variable at the call, judged at the
    /// end against library/concurrency.md's five (B-2026-11-07-21).
    pub(super) pending_atomic_inners: Vec<(Span, Type, Option<String>)>,
    /// The argument of each `BufReader.new` / `BufWriter.new` (or
    /// `with_capacity`), with whether it makes a reader, the body it sits
    /// in, and whether the D5 check already refused it as a borrowed
    /// parameter given away (B-2026-11-10-33), judged at the end once its
    /// type is fixed (B-2026-11-10-14).
    pub(super) pending_buf_sources: Vec<(Span, bool, Option<String>, bool)>,
    /// Inside a generic body, each buffer whose source is a bare type
    /// parameter, keyed by the body's callee key, with whether it reads:
    /// the source is judged at each call that instantiates it
    /// ([`Self::emit_buf_instance_errors`]; B-2026-11-10-28).
    pub(super) buf_generic_params: FxHashMap<String, Vec<(String, Span, bool)>>,
    /// Inside a generic body, each `Atomic.new(x)` whose element is a bare
    /// type parameter, keyed by the body's callee key: the element is judged
    /// at each call that instantiates it ([`Self::emit_atomic_instance_errors`];
    /// B-2026-11-07-35).
    pub(super) atomic_generic_params: FxHashMap<String, Vec<(String, Span)>>,
    /// The callee key of the body each strict-mode call sits in, by call node.
    pub(super) call_site_callers: FxHashMap<crate::ids::NodeId, String>,
    /// B-2026-11-06-11: a generic call's unfixed parameters spelled like a
    /// parameter in scope at the call; one still unsolved at the end names
    /// that parameter.
    pub(super) aliased_call_vars: Vec<(types::TypeVarId, String)>,
    /// B-2026-11-06-7: a method call whose receiver's type argument was
    /// still a variable, with the impl it resolved to, so the impl's bounds
    /// are checked once a later use has fixed it.
    pub(super) deferred_receiver_bounds: Vec<(Span, ImplInfo, Vec<Type>, String)>,
    /// The next call's [`Self::d5_borrowed_fn_params`], set just before
    /// `check_call_args_with_substitution_full` and taken at its entry.
    pub(super) call_borrowed_fn_params: Vec<bool>,
    /// The next call's parameters declared `MutFn(...)`, set beside
    /// [`Self::call_borrowed_fn_params`] and taken at the same entry.
    pub(super) call_mut_fn_params: Vec<bool>,
    /// Arguments whose parameter is declared `MutFn(...)`: the resolved
    /// function type carries no kind, so E0235 names such a slot from here
    /// (B-2026-11-27-69).
    pub(super) mut_fn_slot_args: FxHashSet<SpanKey>,
    /// Call bounds whose parameter only the context solves, checked at the
    /// end of `check` ([`Self::discharge_deferred_call_bounds`]).
    pub(super) deferred_call_bounds: Vec<DeferredCallBounds>,
    /// Associated calls `Type.f()` whose impl's bounds wait on a parameter
    /// only the call's result names: the type, the method, the argument
    /// types, the result, the call's node and its span (B-2026-11-06-25).
    #[allow(clippy::type_complexity)]
    pub(super) deferred_assoc_impl_bounds: Vec<(
        String,
        String,
        Vec<Type>,
        Type,
        Option<crate::ids::NodeId>,
        Span,
    )>,
    pub(super) dbg_arg_types: FxHashMap<SpanKey, Type>,
    /// Per-existential capture sets, keyed by the SpanKey of the
    /// `TypeKind::ImplTrait` AST node. See the public copy on
    /// `TypeCheckResult` for the full rationale.
    pub(super) impl_trait_captures: FxHashMap<SpanKey, ImplTraitCaptures>,
    /// MethodCall span → inner `TypeExpr` for `Option`/`Result` unwrap
    /// dispatch. See the public copy on `TypeCheckResult` for the full
    /// rationale.
    pub(super) method_unwrap_inner_types: FxHashMap<SpanKey, TypeExpr>,
    pub(super) optional_chain_lowering: FxHashMap<(SpanKey, String), (TypeExpr, TypeExpr)>,
    /// MethodCall span → `Err` (`E`) `TypeExpr` for the Result forms of the
    /// absent-closure combinators. See the public copy on `TypeCheckResult`.
    pub(super) method_unwrap_err_types: FxHashMap<SpanKey, TypeExpr>,
    /// B-2026-08-05-19 — the EXPECTED type at a check-mode call position, handed
    /// to `check_call_args_with_substitution_full` so a generic call can seed its
    /// type params from the expectation before solving them from arguments.
    /// `let b: Box[i32] = Box.new(5)` otherwise infers `T = i64` from the literal
    /// and never consults the annotation. Set immediately before the call's
    /// `infer_expr` and TAKEN by the first generic call that runs, so it cannot
    /// leak into a nested call inside an argument. Keyed by the call's span,
    /// so a call that does not seed (a non-generic enum's constructor) leaves
    /// it to no one rather than to the first generic call inside its
    /// arguments (B-2026-10-29-5).
    pub(super) pending_expected_call_return: Option<(SpanKey, Type)>,
    /// The type a `with_provider[R](p, f)` call is checked against, keyed by
    /// the call's span: a closure whose `Ok(v)` tail leaves the `Err` side
    /// open takes it from here, and the call is typed rather than left
    /// `Error` for MIR to refuse (B-2026-11-23-20).
    pub(super) pending_wp_expected: Option<(SpanKey, Type)>,
    /// B-2026-08-08-7 — the `Result`-wrapped expected type for the RECEIVER of a
    /// `Coll.try_with_capacity(n).unwrap()`. Set by `check_expr` immediately
    /// before that method call's `infer_expr` and TAKEN by `infer_method_call`
    /// at its receiver, so the fallible constructor is checked against
    /// `Result[Vec[i64], _]` instead of minting an unsolvable element typevar.
    /// A separate channel from `pending_expected_call_return` because it
    /// targets the receiver rather than the call's own return, and because
    /// pinning has to happen WITHOUT short-circuiting the method call — that is
    /// what populates codegen's `method_unwrap_inner_types`.
    pub(super) pending_unwrap_receiver_expectation: Option<Type>,
    /// B-2026-10-21-55 — the expected type of a `make().unwrap()` (or
    /// `.expect(..)`), keyed by the receiver call's span: that call's
    /// `Option[T]` / `Result[T, E]` return takes it as `T` before its
    /// arguments are solved, as a call checked against its whole return
    /// type does (`pending_expected_call_return`). Keyed so a call nested in
    /// the receiver's arguments cannot take it.
    pub(super) pending_expected_call_payload: Option<(SpanKey, Type)>,
    /// B-2026-10-21-64 — the expected type of a library method call (the
    /// binding's `Result[i64, i64]` for `b.or_else(|e| Ok(0))`), keyed by the
    /// call's span: a return of the same type constructor takes it before
    /// the arguments are solved, so a method generic fixed only by the
    /// context (`or_else`'s `F`) is fixed. The method-call twin of
    /// `pending_expected_call_return`.
    pub(super) pending_expected_method_return: Option<(SpanKey, Type)>,
    /// MethodCall span → scalar element `TypeExpr` of a fresh-temp
    /// `Vec`/`VecDeque` receiver. See the public copy on `TypeCheckResult`.
    pub(super) temp_recv_elem_types: FxHashMap<SpanKey, TypeExpr>,
    /// B-2026-08-14-17 — see `TypeCheckResult::tensor_index_recv_types`.
    pub(super) tensor_index_recv_types: FxHashMap<SpanKey, Type>,
    /// B-2026-08-14-38 — see `TypeCheckResult::index_recv_vec_types`.
    pub(super) index_recv_vec_types: FxHashMap<SpanKey, TypeExpr>,
    /// B-2026-08-21-10 — see `TypeCheckResult::enum_discriminants`.
    pub(super) enum_discriminants: crate::ast::EnumDiscriminantTable,
    /// See `TypeCheckResult::local_discriminant_calls`.
    pub(super) local_discriminant_calls: Vec<(Span, String)>,
    /// MethodCall span → `Map[K,V]` / `Set[T]` `TypeExpr` of a fresh-temp
    /// Map/Set receiver. See the public copy on `TypeCheckResult`.
    pub(super) temp_recv_mapset_types: FxHashMap<SpanKey, TypeExpr>,
    /// MethodCall span → heap-bearing element `TypeExpr` of a fresh-temp `Vec`
    /// receiver of `len`/`is_empty`/`count`. See the public copy on
    /// `TypeCheckResult` (B-2026-07-31-43).
    pub(super) temp_recv_len_elem_types: FxHashMap<SpanKey, TypeExpr>,
    /// MethodCall span → yielded element `TypeExpr` of a numeric
    /// `Iterator.sum()` / `Iterator.reduce(f)` terminal. See the public copy
    /// on `TypeCheckResult`.
    pub(super) iter_terminal_elem_types: FxHashMap<SpanKey, TypeExpr>,
    /// MethodCall span → the accumulator `TypeExpr` of an `Iterator.fold(init,
    /// f)` terminal. See the public copy on `TypeCheckResult`. B-2026-07-13-18.
    pub(super) iter_terminal_acc_types: FxHashMap<SpanKey, TypeExpr>,
    /// MethodCall span → channel element `TypeExpr` for `Sender.send` /
    /// `Receiver.recv` / `Receiver.try_recv`. See the public copy on
    /// `TypeCheckResult` for the full rationale.
    pub(super) channel_elem_types: FxHashMap<SpanKey, TypeExpr>,
    /// `Stats.<fn>` Call span → slice element `TypeExpr` (S5). See the
    /// public copy on `TypeCheckResult`.
    pub(super) stats_elem_types: FxHashMap<SpanKey, TypeExpr>,
    /// `gpu.dispatch` kernel-arg span → generated WGSL (slice-0c). See the
    /// public copy on `TypeCheckResult`.
    pub(super) gpu_dispatch_wgsl: FxHashMap<SpanKey, String>,
    pub(super) gpu_reduce_int_elems: FxHashMap<SpanKey, String>,
    /// `gpu.<reduce>(buf.field)` arg span → `(struct, field)`. See the public
    /// copy on `TypeCheckResult`.
    pub(super) gpu_resident_field: FxHashMap<SpanKey, (String, String, bool)>,
    /// `TaskHandle[T].join()` MethodCall span → result type `T`. See the
    /// public copy on `TypeCheckResult` for the full rationale.
    pub(super) task_join_return_types: FxHashMap<SpanKey, TypeExpr>,
    /// User-declared `effect resource` names → optional provider trait
    /// (`effect resource Store: KvStore;` → one bound; bare
    /// `effect resource Store;` → an empty list; the multi-bound
    /// `effect resource Store: KvStore + HealthCheckable;` → two, in source
    /// order, design.md:7216 / B-2026-08-19-3). Populated from
    /// `program.items` during env build. Consumed by
    /// `resolve_path_type` to type `R.method(args)` dispatch call
    /// sites — without it, an untyped `let got = Store.lookup(1)`
    /// binds `Type::Error` and the `is_some`/`unwrap` side-tables
    /// never populate (bugs.md "untyped `let` from an effect-resource
    /// method call").
    pub(super) user_effect_resources: FxHashMap<String, Vec<crate::ast::ProviderBound>>,
    /// Declared PARTITION KEY type per parameterized `effect resource`
    /// (`effect resource UserDB[user_id: i64];` -> `UserDB` -> `i64`), keyed by
    /// resource name. Absent for the unparameterized declarations, which is
    /// most of them. B-2026-08-18-50.
    ///
    /// Held as the written `TypeExpr` rather than a lowered `Type` because the
    /// consumer -- `check_effect_partition_keys`, run once the signature's
    /// parameters are in scope -- lowers it with the function's own generic
    /// parameters visible, and env build has no such scope.
    pub(super) resource_key_types: FxHashMap<String, crate::ast::TypeExpr>,
    /// Trait-less user resource name → concrete override type name,
    /// recovered syntactically from `with_provider[R](provider, ...)`
    /// sites during env build (struct-literal, `let`-bound, or
    /// constructor-call provider shapes — the same set codegen's eager
    /// ambient-vtable pre-pass resolves). The override type's inherent
    /// impl supplies the method signatures for `R.method(...)` dispatch
    /// typing; all overrides of a resource share their lowered method
    /// signatures (the vtable invariant), so any resolvable one is
    /// representative.
    pub(super) user_resource_override_types: FxHashMap<String, String>,
    /// Bare-call expected-type dispatch resolutions: call-expression span →
    /// resolved target type name (e.g. `"Wrapper"`). Populated when
    /// `try_apply_expected_assoc_fn_inference` resolves a bare `name(args)`
    /// call against a concrete expected type. The lowering pass rewrites
    /// these to `Target.name(args)` so the interpreter / codegen can dispatch
    /// through the existing `Type.method` impl table.
    pub(super) bare_assoc_fn_targets: FxHashMap<SpanKey, String>,
    /// Call-expression spans rewritten from `Call(Path([X, method]))` to
    /// method-call semantics when `X` resolves to a value binding. See the
    /// public copy on `TypeCheckResult` for the consumer doc.
    pub(super) path_call_method_dispatch: FxHashSet<SpanKey>,
    /// Per-call-site type substitutions: call-expression span → name → resolved
    /// type name (concrete struct/enum, or another generic param if the caller
    /// is itself generic and propagates the binding). Populated by `infer_call`
    /// after solving and by `check_expr`'s expected-type-driven pass for
    /// zero-arg generic calls. Consumed by the interpreter at each call: it
    /// pushes the resolved frame so `T.method()` and bare-method calls inside
    /// the callee's body can look up `T`'s concrete binding.
    pub(super) call_type_subs: FxHashMap<SpanKey, FxHashMap<String, String>>,
    /// See the public copies on `TypeCheckResult`.
    pub(super) node_types: FxHashMap<crate::ids::NodeId, (Type, u32)>,
    /// See [`TypeCheckResult::by_value_bindings`].
    pub(super) by_value_bindings: FxHashMap<crate::ids::NodeId, Type>,
    pub(super) node_generic_frames: Vec<Vec<String>>,
    pub(super) node_generic_frame_proj_traits: Vec<ProjTraits>,
    pub(super) current_generic_frame: u32,
    pub(super) node_call_subs: FxHashMap<crate::ids::NodeId, FxHashMap<String, Type>>,
    pub(super) fn_return_types: FxHashMap<(Option<SpanKey>, SpanKey), (Type, u32)>,
    pub(super) fn_self_types: FxHashMap<(Option<SpanKey>, SpanKey), (Type, u32)>,
    /// The span of the impl block whose methods are being checked; part of
    /// the `fn_return_types` / `fn_self_types` key.
    pub(super) current_impl_span: Option<SpanKey>,
    /// The trait whose default method body is being checked, in the copy a
    /// trait impl received; its `self.m()` prefers that trait's `m` over a
    /// same-named method of another trait (B-2026-11-04-40).
    pub(super) current_default_trait: Option<String>,
    /// `(part, whole, how)`: a node whose type is a projection of another's,
    /// in recording order (a whole after its parts). See
    /// `refine_node_types_from_wholes`.
    pub(super) node_type_links: Vec<(crate::ids::NodeId, crate::ids::NodeId, PartOf)>,
    /// `(arg, slot)`: a call passed as an argument whose own type still names
    /// a parameter nothing at that call decided (`Bag.new()` as `Bag[T]`),
    /// with the parameter type it was passed for. See
    /// `resolved_node_tables` (B-2026-10-18-18).
    pub(super) node_type_slots: Vec<(crate::ids::NodeId, Type)>,
    pub(super) node_method_callees: FxHashMap<crate::ids::NodeId, String>,
    pub(super) node_method_impls: FxHashMap<crate::ids::NodeId, SpanKey>,
    pub(super) node_call_callees: FxHashMap<crate::ids::NodeId, crate::ids::NodeId>,
    /// See [`TypeCheckResult::variant_patterns`].
    pub(super) variant_patterns: FxHashMap<crate::ids::NodeId, (String, String)>,
    /// The call expression `infer_expr` is inside, with its span, so
    /// `record_call_type_subs` can key a frame by node as well as by span.
    pub(super) current_call_node: Option<(crate::ids::NodeId, SpanKey)>,
    /// Working half of `TypeCheckResult::node_operator_calls`.
    pub(super) node_operator_calls: FxHashMap<crate::ids::NodeId, String>,
    /// The operator expression (or compound assignment) being checked, with
    /// its span, as `current_call_node` is for a call.
    pub(super) current_op_node: Option<(crate::ids::NodeId, SpanKey)>,
    /// B-2026-08-08-14 — see the public copies on `TypeCheckResult`.
    pub(super) float_coerced_arg_sites: FxHashMap<SpanKey, types::FloatSize>,
    pub(super) cast_source_unsigned: FxHashSet<SpanKey>,
    pub(super) weak_elem_store_sites: FxHashSet<SpanKey>,
    /// B-2026-10-14-68 — the spans of string literals typed by synthesis
    /// (`String`), so a slot that wants a `Str` can still take one as a
    /// `Str` wherever its check is an infer-then-compare.
    pub(super) string_literal_spans: FxHashMap<SpanKey, crate::ids::NodeId>,
    /// B-2026-10-20-1 — the tuple literals typed by synthesis, with their
    /// elements' spans, so a slot that wants a tuple with a `Str` in it can
    /// still take a literal there as a `Str`.
    pub(super) tuple_literal_spans: FxHashMap<SpanKey, (crate::ids::NodeId, Vec<Span>)>,
    /// B-2026-11-04-82 — the unsuffixed integer literals typed by
    /// synthesis (`i64`), a negated one included, with their value and
    /// nodes (the negation's, then the literal's), so a tuple literal whose
    /// slot wants narrower integers (`s.contains((1, 2))` on a
    /// `SortedSet[(i32, i32)]`) takes the slot's types.
    pub(super) int_literal_spans: FxHashMap<SpanKey, (Vec<(Span, crate::ids::NodeId)>, i128)>,
    /// B-2026-10-20-6 — the same for `Vec` and `Set` literals (`vec![..]`,
    /// `Vec[..]`, a bare `[..]`), with the collection's name.
    pub(super) collection_literal_spans:
        FxHashMap<SpanKey, (crate::ids::NodeId, &'static str, Vec<Span>)>,
    pub(super) weak_elem_read_sites: FxHashSet<SpanKey>,
    /// Reads of a `weak` slot (a local, parameter, field or element), each
    /// typed the `Option` it upgrades to: `.upgrade()` on one is that read
    /// (design.md § Cycles and `weak`, B-2026-10-26-4).
    pub(super) weak_slot_reads: FxHashSet<SpanKey>,
    /// B-2026-08-26-21 — index expressions whose read produces a FRESH
    /// value rather than an alias of a stored element: a range slice
    /// (`s[a..b]`, `v[a..b]`), a `Column` positional read
    /// (`c[i] -> Option[T]`), and a `weak` element upgrade
    /// (`w[i] -> Option[T]`). The index-move rejection must NOT fire on
    /// these: nothing is moved out of the container, because nothing in
    /// the container is what the expression evaluates to.
    ///
    /// Marked POSITIVELY at each such return, so the rejection is
    /// fail-safe by construction — an index path nobody thought to
    /// classify goes unmarked and is simply not rejected. A missed
    /// rejection is recoverable; a false one blocks valid code.
    pub(super) index_read_is_fresh_value: FxHashSet<SpanKey>,
    /// Element-aware mono-mangle tokens per call site. See the public copy on
    /// `TypeCheckResult` for the consumer doc.
    pub(super) call_type_subs_mangle: FxHashMap<SpanKey, FxHashMap<String, String>>,
    /// Element-aware `TypeExpr` sibling of `call_type_subs` — see the field of
    /// the same name on `TypeCheckResult`.
    pub(super) call_type_subs_te: FxHashMap<SpanKey, FxHashMap<String, crate::ast::TypeExpr>>,
    /// Pattern-binding name → canonical type name. See the public copy on
    /// `TypeCheckResult` for the consumer doc.
    pub(super) pattern_binding_types: FxHashMap<SpanKey, String>,
    /// Pattern-binding span → inner element `TypeExpr` for `Vec[T]` / `Slice[T]`
    /// bindings. Sibling to `pattern_binding_types`. See the public copy on
    /// `TypeCheckResult` for the full rationale (PB sibling slice 2026-05-09).
    pub(super) pattern_binding_inner_types: FxHashMap<SpanKey, TypeExpr>,
    /// Internal mirror of the public table; written by `check_pattern_against`
    /// at every leaf-binding site (and at struct shorthand fields) when
    /// the scrutinee mode is non-Owned. Surfaced in `check()`.
    pub(super) pattern_binding_borrow_modes: FxHashMap<SpanKey, crate::ast::PatternBindingBorrow>,
    /// B-2026-10-19-13: the `let` bindings that own a fresh value (a call,
    /// a literal), keyed by the binding's span, so an assignment of one into
    /// a local bound to a borrow can be told from a binding over a borrowed
    /// scrutinee, which the checker types by value too.
    pub(super) owned_let_bindings: FxHashSet<SpanKey>,
    /// B-2026-10-20-15: the `let` bindings whose initializer is a view of a
    /// non-`Copy` item (`let mut t = s;` with `s` the item of `for s in v`),
    /// keyed like `owned_let_bindings`. Such a local is a `ref` (§5.9),
    /// though the checker types it by value.
    pub(super) view_let_bindings: FxHashSet<SpanKey>,
    /// Parallel to `pattern_binding_inner_types`, storing the raw `Type`
    /// (which may contain unresolved `Type::TypeVar`) captured at the
    /// recording site. After body inference completes, `finalize_pattern_
    /// binding_inner_types` walks this map, resolves typevars against
    /// `env.substitutions`, and overwrites `pattern_binding_inner_types`
    /// with the substituted `TypeExpr`. Without this, `let mut q =
    /// VecDeque.new(); q.push_back(x);` writes the inner-type entry at
    /// the let site (where `?T0` is still unsolved), and the resulting
    /// `TypeKind::Error` strands codegen with the wrong element type.
    pub(super) pattern_binding_inner_unresolved: FxHashMap<SpanKey, Type>,
    /// B-2026-10-01-53. Match-arm payload bindings whose expected type was
    /// still an unsolved type variable when the arm was checked: the `Err(e)`
    /// arm of `match Result.Ok(a) { Ok(v) => v, Err(e) => e }` sees `E` only
    /// once the arm's own result unifies it with `Ok`'s. Nothing was recorded
    /// for such a binding, so codegen laid `e` out as one i64 word and the
    /// module failed to verify. Re-recorded at finalize against the solved
    /// substitutions.
    pub(super) pending_typevar_pattern_bindings: Vec<(Pattern, Type)>,
    /// B-2026-10-01-53. The variables `freshen_unsolved_scrutinee_params`
    /// minted for a `match` scrutinee's unsolved type params. Only these are
    /// solved by flowing into a declared slot (`check_assignable`), so no
    /// other inference changes.
    pub(super) freshened_scrutinee_vars: std::collections::HashSet<TypeVarId>,
    /// Trait bounds for the generic parameters in the current enclosing scope
    /// (impl-level + function/method-level). Indexed by the param's textual
    /// name so it pairs naturally with `Type::TypeParam(name)`. Populated on
    /// entering a generic-bearing scope and saved/restored on exit, mirroring
    /// the enclosing-generic-name list threaded through the lower / check
    /// path. Used to resolve bare `method(args)` calls at expected-type
    /// positions when the expected type is a generic param.
    pub(super) enclosing_bounds: FxHashMap<String, Vec<crate::ast::TraitBound>>,
    /// Where each enclosing type parameter is declared (its span, through
    /// its inline bounds) and whether it has inline bounds, for a fix-it
    /// that adds a missing bound there (`T` -> `T: Clone`, `T: Ord` ->
    /// `T: Ord + Clone`). Saved and restored with `enclosing_bounds`; a
    /// parameter with a default (`Rhs = Self`) has no entry.
    pub(super) enclosing_param_sites: FxHashMap<String, (Span, bool)>,
    /// Inside a blanket impl (`impl[T: Display] Shout for T`), its parameter
    /// and the impl's own trait: a method call on a value of `T` finds that
    /// trait's methods beside those of `T`'s bounds (B-2026-11-04-49,
    /// B-2026-11-08-32). Kept apart from `enclosing_bounds` so a projection
    /// `T.Item` does not see the impl's trait as a second bound.
    pub(super) blanket_impl_bound: Option<(String, crate::ast::TraitBound)>,
    /// The associated-type equalities in scope, `(param, assoc, trait) ->
    /// type`: the `Item = i64` of `I: Iterator[Item = i64]`, which the
    /// desugar pass hoists into a `where I.Item = i64`. Saved and restored
    /// with `enclosing_bounds`, and read to normalize `I.Item` in a method's
    /// signature when the receiver is that parameter. The trait is the one
    /// whose type the equality fixes (B-2026-10-27-18).
    pub(super) enclosing_assoc_eqs: FxHashMap<AssocEqKey, crate::ast::TypeExpr>,
    /// Where an ambiguous `T.Name` was reported, so a type written once and
    /// lowered several times is reported once (B-2026-10-27-18).
    pub(super) ambiguous_assoc_reported: FxHashSet<SpanKey>,
    /// The projection bounds in scope, `(param, assoc) -> bounds`: the
    /// `Clone` of `where I.Item: Clone`, read to dispatch a method on a
    /// value of that projection (B-2026-10-19-8). Saved and restored with
    /// `enclosing_bounds`.
    pub(super) enclosing_proj_bounds: FxHashMap<(String, String), Vec<crate::ast::TraitBound>>,
    /// Generic-parameter names that are DIM/const params (appear in a shape
    /// position `[D]` in the current function's signature, or are declared
    /// `const` / `...S`) — the subset whose body-annotation resolution needs
    /// the generic scope. Set by `check_function` (save/restore). Type params
    /// are deliberately EXCLUDED: in function bodies they use the bare
    /// `Named{"T"}` spelling (bounds resolve via `enclosing_bounds`), so
    /// scoping them would flip a `let x: T` annotation to `TypeParam` and break
    /// operator/method resolution — the Named-vs-TypeParam trap. Scoping only
    /// dim params lets `let p: Tensor[f32, [D]]` resolve `D` while `let x: T`
    /// keeps `Named` (B-2026-07-13-5 leg B).
    pub(super) current_body_dim_scope: Vec<String>,
    /// The enclosing function's `const` generic parameters with their declared
    /// types: `N` in `fn cap[const N: i64](a: Array[i64, N]) -> i64 { N }` is a
    /// value of type `i64` in the body (design.md § Const generic parameters;
    /// B-2026-11-06-14). Set by `check_function` (save/restore).
    pub(super) current_fn_const_params: Vec<(String, Type)>,
    /// The `const` generic parameters of the impl whose methods are being
    /// checked (`impl[const N: i64] Buf[N]`): each is a value in a method
    /// body, as a function's own are (B-2026-11-13-80).
    pub(super) current_impl_const_params: Vec<(String, Type)>,
    /// Name of the enclosing trait declaration when type-checking a default
    /// method body. Populated on entering `check_trait_def`, cleared on exit.
    /// Consumed by `dispatch_self_receiver_method` (slice 3.5 of the
    /// method-resolution CR — see `phase-4-interpreter.md` item 8): when a
    /// receiver-form `self.method()` call appears in a default body, the
    /// candidate methods are the enclosing trait's own methods plus every
    /// method on traits in its supertrait closure. Outside trait bodies this
    /// is `None` and `Self` falls through to the silent pre-existing path
    /// (impl-method bodies bind `Self` to the impl's target type via
    /// `current_self_type`, a different mechanism).
    pub(super) enclosing_trait: Option<String>,
    /// The type `Self` names in the function being checked: the `impl`'s
    /// type, or the trait's `Self` in a default body, whether or not the
    /// function has a receiver (B-2026-11-18-40). `None` outside both.
    pub(super) fn_self_type: Option<Type>,
    /// Closure expression span → reason that closure became once-callable.
    /// Populated by `closure_type_with_capture_inference` when the body walk
    /// finds a captured-non-Copy consume; consumed by `check_assignable` so
    /// `E_ONCE_FN_INTO_FN_SLOT` can name the consumed binding when a closure
    /// literal is rejected at a `Fn` slot. Round 12.45 (Step 3).
    pub(super) closure_once_reasons: FxHashMap<SpanKey, OnceReason>,
    /// The statement being checked, for a fix that inserts a line before it.
    pub(super) current_stmt: Option<Span>,
    /// The `OnceFn` types refused at a slot with the `ref` remedy: the trait
    /// bound errors the same closure raises at the adaptor repeat it.
    pub(super) once_slot_types: Vec<String>,
    /// The closures the body being walked for its closure kind returns, and
    /// how many of them the walk is inside: there every capture moves
    /// (core §9.3, B-2026-10-26-9).
    pub(super) returned_closure_spans: std::cell::RefCell<HashSet<SpanKey>>,
    pub(super) capture_walk_by_move: std::cell::Cell<u32>,
    /// B-2026-07-15-16 — pre-seeds for a closure literal's UN-annotated
    /// params, keyed by the closure expression's span. Set just before
    /// `infer_expr` on a closure argument of a direct collection/Result method
    /// (`Vec.retain(|x| …)`, `Result.and_then(|x| …)`) whose param type is
    /// known from the receiver's element/payload type but which is checked in
    /// SYNTH mode (so the body can infer its return freely). The synth-mode
    /// closure arm consults this by index instead of minting a fresh var, so
    /// the body sees the concrete param type — the same effect the check-mode
    /// `Fn(A) -> R` pushdown gives, without forcing a return-type expectation.
    /// An explicit param annotation still wins.
    pub(super) closure_param_seeds: FxHashMap<SpanKey, Vec<Type>>,
    /// v2 core §4.6: closures handed to an adaptor over `.iter()`, with the
    /// index of the parameter that receives the lent element.
    pub(super) core_view_closure_params: FxHashMap<SpanKey, usize>,
    /// core-semantics.md §5.10: closures handed to an adaptor over an
    /// iterator that yields values (a range, `chars()`, a `map`), with the
    /// index of the parameter that receives the item. A `Copy` item reaches
    /// that parameter as a copy (B-2026-10-13-32).
    pub(super) copy_item_closure_params: FxHashMap<SpanKey, usize>,
    /// `stdlib_origin` of the function whose body we're currently
    /// checking. Saved/restored across `check_function` so nested
    /// item-checks (e.g. impl method bodies inside a stdlib-origin
    /// impl block) see the right value. Consumed by
    /// `#[non_exhaustive]` slice 4's cross-package check at struct
    /// literal sites — a stdlib-defined `#[non_exhaustive]` struct
    /// constructed from a user-origin fn body fires
    /// `E_NON_EXHAUSTIVE_CROSS_PACKAGE_LITERAL`. Defaults to `false`
    /// (the safer assumption — fires the check uniformly when we're
    /// outside any function context, e.g. at module-const init exprs).
    pub(super) current_fn_stdlib_origin: bool,
    /// True when this checker is compiling a baked stdlib module *as its own
    /// program* (`lower_stdlib_source` → [`crate::typecheck_stdlib_module`]).
    /// Gates the always-injected-stdlib collision-skip in `register_baked_stdlib`
    /// (#34): the user program collision-skips a module it redefines, but a
    /// stdlib module self-compiling must NOT skip itself (its own types match
    /// the injected copy, and the skip corrupted its lowering — broke the
    /// `e2e_tracing_*` / `ordering` codegen).
    pub(super) compiling_stdlib: bool,
    /// A library type's method that a source `impl` declares is typed
    /// through that impl, ahead of the hard-coded arms (redesign A2; set by
    /// the MIR pipeline, which appends the library's Kāra source).
    pub(super) library_methods_from_source: bool,
    /// Methods the MIR pipeline left out of the appended library because the
    /// program cannot reach them (`mir::library_prune`), by rendered impl
    /// target: they still count as restated, so a baked impl the full
    /// library replaces stays replaced.
    pub(super) pruned_library_methods: std::collections::HashMap<String, HashSet<String>>,
    /// The spans of the `recv` calls typed `Option[T]` on the MIR pipeline
    /// (B-2026-10-15-11): an error at one of them gets a `.unwrap()` fix.
    pub(super) option_recv_spans: FxHashSet<SpanKey>,
    /// An unannotated `let`'s initializer that is a prefix `Array[..]` or
    /// `VecDeque[..]` literal, by the literal's span: where its pattern
    /// ends. With nothing expecting the type, the bare literal would build
    /// a `Vec`, so `karac fix` writes the type on the `let` instead
    /// (`prefix_let_fixes`, B-2026-11-17-112).
    pub(super) prefix_let_sites: FxHashMap<SpanKey, usize>,
    /// A `let` binding, by its pattern's span: where the pattern ends when
    /// the `let` has no annotation, so a fix can write the binding's type
    /// there (B-2026-11-25-22).
    pub(super) let_binding_ends: FxHashMap<SpanKey, Option<usize>>,
    /// A pattern binding over a borrowed or shared scrutinee that the
    /// strict check reads as a view (core semantics §4.6), by its span. A
    /// shared handle bound so is counted in the MIR (B-2026-11-25-22).
    pub(super) pattern_view_bindings: FxHashSet<SpanKey>,
    /// Where the body of the function being checked begins: a name
    /// declared before it is a parameter (B-2026-11-25-22).
    pub(super) current_fn_body_offset: usize,
    /// The value of `name = value` being checked against `name`'s type, by
    /// the value's span, when `name` is an unannotated `let`: its name and
    /// where its pattern ends, for the fix that widens the binding
    /// (B-2026-11-25-20).
    pub(super) assign_widen_let: Option<(SpanKey, String, usize)>,
    /// The fills of `literal_lets` an `i64` no literal typed was stored
    /// into (`parent[v] = u` into `Vec.filled(n, 0)`), by the literal's
    /// offset: a narrowing at a later read is not fixed by the literal's
    /// suffix, which would refuse the store (B-2026-11-25-20).
    pub(super) literal_fills_written_wide: FxHashSet<usize>,
    /// `let x = <library iterator>` with no annotation, by name: where
    /// `karac fix` writes `: Vec[T]` and `.collect()` when `x` is used as a
    /// `Vec` (B-2026-10-12-7).
    pub(super) iter_lets: FxHashMap<String, IterLet>,
    /// `let name = value` with no annotation, by the value's span: the
    /// name's span, where a fix writes the annotation nothing else gives.
    pub(super) untyped_let_names: FxHashMap<SpanKey, Span>,
    /// A `.collect()` on a library iterator, by the call's span: the
    /// iterator's item, so a `collect` whose target nothing fixes can be
    /// annotated as the `Vec` Rust's `collect::<Vec<_>>()` meant.
    pub(super) collect_items: FxHashMap<SpanKey, Type>,
    /// A `let v = it.collect();` used as a receiver or an indexed base before
    /// anything fixed its target: the let's span to the first such use
    /// (B-2026-11-09-56).
    pub(super) collect_early_uses: FxHashMap<SpanKey, (Span, types::TypeVarId)>,
    /// `Name(a, b)` calling a program struct, by the callee's span: the
    /// edits that make it the struct literal (see `note_struct_called`).
    pub(super) struct_call_literals: FxHashMap<SpanKey, Vec<crate::resolver::TextEdit>>,
    /// The spans of identifiers that read an [`IterLet`] binding.
    pub(super) iter_let_uses: FxHashMap<SpanKey, String>,
    /// `let x = "text"` with no annotation, by name: a use of `x` as a
    /// `Str` names the binding, and `karac fix` writes `: Str` on it when
    /// it only ever holds literals (B-2026-10-24-33).
    pub(super) str_lit_lets: FxHashMap<String, StrLitLet>,
    /// `let a = [127u8, 0, 0, 1]` with no annotation, by name: a `Vec`, so a
    /// use as an `Array` of its length names the binding, and `karac fix`
    /// writes `: Array[T, N]` on it (B-2026-11-10-47).
    pub(super) list_lit_lets: FxHashMap<String, ListLitLet>,
    /// The spans of identifiers that read a [`ListLitLet`] binding.
    pub(super) list_lit_let_uses: FxHashMap<SpanKey, String>,
    /// `let res = Vec.new()` / `Vec.with_capacity(n)` with no annotation,
    /// by name, with the bound name's span: its element type is whatever
    /// its first `push` gives it, so a use refused for a number nested in
    /// that type offers the binding's annotation (kata 1178).
    pub(super) open_collection_lets: FxHashMap<String, Span>,
    /// The spans of identifiers that read an `open_collection_lets` binding.
    pub(super) open_collection_let_uses: FxHashMap<SpanKey, String>,
    /// `v.append(x)` arguments already refused as Python's one-element
    /// append, with `push` (B-2026-11-20-72): `Vec.append`'s own type check
    /// says nothing more about them.
    pub(super) append_is_push: FxHashSet<SpanKey>,
    /// `let name = ["a", "b"]` / `Vec.filled(n, "a")` with no annotation:
    /// a list of string literals, whose elements take `String`. A use as a
    /// `Slice[Str]` offers `: Vec[Str]` on the binding (B-2026-11-19-83).
    pub(super) str_list_lets: FxHashMap<String, Span>,
    /// The spans of identifiers that read a `str_list_lets` binding.
    pub(super) str_list_let_uses: FxHashMap<SpanKey, String>,
    /// A function's result (its tail, or a `return`'s value) whose
    /// expression starts at a list of string literals: the name of the
    /// `str_list_lets` binding it reads (`names[i]`), or `None` for a
    /// literal written in place (`[("a", 1)].iter()..`). A `Str` view of
    /// such a list cannot outlive the function, so the `.as_str()` fix is
    /// not offered there (kata 2525).
    pub(super) str_list_results: FxHashMap<SpanKey, Option<String>>,
    /// The `Peekable[I]` writes already refused (a signature is lowered
    /// more than once).
    pub(super) peekable_arity_reported: FxHashSet<SpanKey>,
    /// The `Array[T]` paths, written with no length, already reported, as
    /// for `peekable_arity_reported`: a type is lowered more than once.
    pub(super) array_arity_reported: FxHashSet<SpanKey>,
    /// `let x = 0` with no annotation, by name, and the literals a binding's
    /// type comes from in `let (a, b) = (0, 0)` and `let v = [0; n]` /
    /// `Vec.filled(n, 0)`. A narrowing or a `min`/`max` argument refused at
    /// a use after the literal kept its default names the binding and
    /// offers its annotation or the literal's suffix (B-2026-11-08-20,
    /// B-2026-11-08-53). A copy, `let y = x`, is
    /// noted with `x`'s entry, whose `root` names `x` as the binding to fix.
    pub(super) literal_lets: FxHashMap<String, LiteralLet>,
    /// A closure bound by an unannotated `let` whose body's tail is a
    /// literal binding of `literal_lets`, by the closure's name, with that
    /// binding's entry: a narrowing refused at a call of the closure is
    /// fixed on the binding inside it (B-2026-11-18-80).
    pub(super) closure_tail_lets: FxHashMap<String, LiteralLet>,
    /// The literal bindings an assignment to a literal binding reads, by the
    /// assigned binding's fix offset: `best = best.max(positive)` notes
    /// `positive` under `best`. Typing `best` makes each of them refused in
    /// turn, so one fix carries them all (B-2026-11-14-18).
    pub(super) literal_feeds: FxHashMap<usize, Vec<LiteralLet>>,
    /// A collection a `literal_lets` binding was pushed into, by the name of
    /// the collection's root binding (`left` of `left[k].push(a)`): `a`'s
    /// entry, so a `for x in left[k]` that reads it back as `x` names `a`
    /// as the binding to fix (B-2026-11-09-15).
    pub(super) literal_pushes: FxHashMap<String, LiteralLet>,
    /// A tuple literal pushed into a collection, by the collection's root
    /// binding: for each position, the first unsuffixed integer literal
    /// written there (`graph[a].push((b, 0))`). A `for (next, color) in
    /// graph[n]` reads the position back, so a refusal at a use of `color`
    /// offers that literal's suffix, which types the position of every
    /// tuple pushed (kata 1129, B-2026-11-12-2).
    pub(super) literal_tuple_pushes: FxHashMap<String, Vec<Option<Expr>>>,
    /// The first unsuffixed integer literal a map's values were written
    /// with, by the map's binding: `0` of `*count.entry(x).or_insert(0) +=
    /// 1` or `count.insert(k, 0)`. A `for c in count.values()` or `for (k,
    /// c) in count.iter()` reads it back, so a refusal at a use of `c`
    /// offers the literal's suffix (kata 2475's Rust arm).
    pub(super) literal_map_values: FxHashMap<String, Expr>,
    /// `let moves = [(p + a, false)]` with `p` a [`LiteralLet`]: each
    /// tuple position's first element that reads one, by the binding's
    /// name, for `for (q, dir) in moves` to read back (kata 1654).
    pub(super) literal_tuple_sources: FxHashMap<String, Vec<Option<LiteralLet>>>,
    /// `let pair = (1, -1)` with no annotation: each position's unsuffixed
    /// integer literal, by the binding's name, for `pair.0` and `let (s, t)
    /// = pair` to read back as `dirs[d].0` reads [`Self::literal_tuple_pushes`]
    /// (B-2026-11-18-92).
    pub(super) literal_tuple_lets: FxHashMap<String, Vec<Option<Expr>>>,
    /// `let x = <view>` with no annotation whose value is a read-only
    /// `Slice[T]` written as a postfix expression other than a range
    /// subscript (`s.bytes()`), by name: the initializer's span, where
    /// `.to_vec()` makes `x` a `Vec` of its own when a method that changes
    /// a slice in place is called on it (B-2026-11-08-64).
    pub(super) read_only_slice_lets: FxHashMap<String, Span>,
    /// The spans of identifiers that read a binding in
    /// `read_only_slice_lets`, by span: a `mut` argument naming one where
    /// a `mut ref Vec[T]` is wanted is offered `.to_vec()` on the binding's
    /// initializer (B-2026-11-14-29).
    pub(super) read_only_slice_let_uses: FxHashMap<SpanKey, String>,
    /// The `Some(d)` argument of a `set_read_timeout` call, by `d`'s span,
    /// with the edits that turn `d` into milliseconds (B-2026-11-15-153).
    pub(super) timeout_duration_args: FxHashMap<SpanKey, Vec<crate::resolver::TextEdit>>,
    /// The value of the unannotated `let` being inferred, when it is a
    /// repeat literal (`[0; 26]`) or `Vec.filled(n, 0)`: its element's
    /// number literal stays open for a later use to fix (B-2026-11-08-57).
    pub(super) open_collection_let: Option<crate::ids::NodeId>,
    /// A list literal iterated and collected where it is written,
    /// `[('a', "eiu")].into_iter().collect()` into a `Map[char, Str]`: its
    /// id and the `Vec` of the target's items it is checked against, so a
    /// string literal is a `Str` and a number takes its type, as in `let v:
    /// Vec[(char, Str)] = [('a', "eiu")];` (design.md §8 Literals).
    pub(super) pinned_into_iter_literal: Option<(crate::ids::NodeId, Type)>,
    /// The list literal of an `[..].iter()` call that is itself the
    /// receiver of another method (`[1, 2].iter().map(..)`), whose list literal is kept
    /// open for the chain's end to fix (B-2026-11-18-71).
    pub(super) iter_literal_chain: Option<crate::ids::NodeId>,
    /// The element type an array literal takes from the `Vec[E]` its
    /// `.to_vec()` is checked against, keyed by the literal's node
    /// (B-2026-11-09-49).
    pub(super) array_element_hint: Option<(crate::ids::NodeId, Type)>,
    /// The spans of identifiers that read a fill's binding in
    /// `literal_lets` (`cnt` of `let cnt = [0; 26]`), by span: a refusal
    /// at the whole collection names it (B-2026-11-08-57).
    pub(super) literal_collection_uses: FxHashMap<SpanKey, String>,
    /// The spans of identifiers that read a [`StrLitLet`] binding.
    pub(super) str_lit_let_uses: FxHashMap<SpanKey, String>,
    /// The uses reported for a [`StrLitLet`] that is offered `: Str`.
    pub(super) str_retyped_uses: FxHashSet<SpanKey>,
    /// The type of a value just checked into a `weak` slot, for typed HIR
    /// (B-2026-10-13-23).
    pub(super) weak_store_actual: Option<Type>,
    /// B-2026-11-04-82 — a literal whose integers `retype_literal` gave
    /// its slot's narrower types, with that type: `check_expr` hands the
    /// slot's type back for it rather than the synthesised one.
    pub(super) retyped_int_literal: Option<(SpanKey, Type)>,
    /// Indices into `env.impls` of the baked stdlib's impls, which a library
    /// source's re-statement replaces (redesign A2).
    pub(super) baked_impls: FxHashSet<usize>,
    /// Each source impl's `Self` type as lowered at registration, by its
    /// index in `env.impls`: the blanket-overlap check asks whether it
    /// meets a blanket impl's bounds (B-2026-11-17-17).
    pub(super) impl_self_types: FxHashMap<usize, Type>,
    /// While the baked library's impls register: their spans are the baked
    /// text's, not past `library_start`, so they cannot be told from a
    /// program's by offset.
    pub(super) registering_baked: bool,
    /// Whether the impl being registered is the program's own, read by the
    /// overlap check: a program's impl may not replace a baked library impl
    /// the way a library source's restatement does (B-2026-11-09-31).
    pub(super) overlap_from_program: bool,
    /// Set once [`Self::report_empty_prefix_literal`] has reported an
    /// un-inferrable empty collection literal, so the bound-discharge path
    /// does not report the SAME root cause a second time in different words
    /// (B-2026-08-25-26). An un-inferred element type becomes `Type::Error`,
    /// which then flows into every downstream bound check; without this the
    /// user sees the accurate literal-anchored diagnostic followed by a
    /// `` `<error>` does not implement `Ord` `` that names the wrong problem.
    pub(super) reported_uninferrable_empty_literal: bool,
    /// One-shot: the expression about to be inferred is the CALLEE of a
    /// `Call`, so a path naming a tuple-shaped enum variant is the legal
    /// construction form `Col.A(3)` rather than the illegal value form
    /// `let g = Col.A` (B-2026-09-14-3).
    ///
    /// Set by `infer_call` immediately before it infers the callee and
    /// consumed by `infer_expr`, which hands it on ONLY when the node is
    /// itself a `Path` — every other node kind swallows it, so a variant
    /// constructor nested somewhere INSIDE a callee expression
    /// (`foo(Col.A)(3)`) is still in value position and still rejected.
    pub(super) variant_ctor_in_callee: bool,
    /// The variant constructor calls `check_expr` is checking against an
    /// expectation, whose stored-view lint waits for that expectation
    /// (B-2026-11-07-39): `Some(x)` into `Option[ref String]` lends `x`.
    pub(super) variant_lint_deferred: FxHashSet<crate::ids::NodeId>,
    /// Set with `variant_ctor_in_callee` and handed on only to a bare
    /// identifier: a generic function item named as the callee keeps its
    /// declared parameters for the call's own instantiation, while one
    /// named as a value gets fresh ones (B-2026-11-07-2).
    pub(super) fn_item_in_callee: bool,
    /// Binding name → span of the bare `[]` literal that left that binding's
    /// type un-inferrable (B-2026-08-25-31).
    ///
    /// A bare empty `[]` in synthesis mode yields `Vec[Type::Error]`, and
    /// `Type::Error` is payload-free, so by the time the un-inferred `T`
    /// surfaces — at the first call that has to discharge a bound on it — the
    /// literal that caused it is unrecoverable and the caret lands on the use,
    /// arbitrarily far from the edit the message asks for.
    ///
    /// This records the link at the ONE place both halves are in hand: the
    /// `let` that binds the literal's type. It is exact, not a proximity
    /// guess — a "nearest empty literal" table would happily blame an
    /// unrelated literal elsewhere in the function, and a confidently wrong
    /// caret reads worse than a correct-but-distant one. So an entry is
    /// written only when the initializer contains EXACTLY ONE bare empty
    /// literal, and a binding that fails that test REMOVES any stale entry
    /// under its name rather than leaving one to be misread.
    pub(super) uninferrable_binding_origins: FxHashMap<String, Span>,
    /// When `Some(name)`, `register_baked_stdlib` skips the [`crate::prelude::STDLIB_PROGRAMS`]
    /// entry whose key is `name` (e.g. `"cli.kara"`), so a baked module
    /// type-checked as its own program does not see an INJECTED SECOND COPY of
    /// itself. Only the verification pass sets this
    /// ([`crate::typecheck_stdlib_module_excluding_self`]); the lowering pass
    /// leaves it `None` and registers the full prelude exactly as before.
    ///
    /// Without the exclusion the module's own `struct Parser` + `impl Parser`
    /// coexist with the identical injected pair, and every method call on the
    /// type reports `AmbiguousMethod` against two IDENTICAL candidates (or, for
    /// a `Drop` impl, `E_DROP_DUPLICATE_IMPL`) — artifacts of the double
    /// registration, not defects in the module. B-2026-08-25-13.
    pub(super) stdlib_self_module: Option<String>,
    /// Stack of `lint_overrides` frames for the items currently being
    /// type-checked (slice 4b of the lint-level entry). Frame
    /// pushed at every item-walk entry (`check_function`,
    /// `check_impl_block`, `check_trait_def`); popped on exit. The
    /// cascade reader [`Self::effective_lint_level`] walks the stack
    /// innermost-first and returns the first matching override's
    /// level, falling through to the lint's registered default. The
    /// emission site [`Self::type_lint_warning`] consults the
    /// effective level: `Allow` → skip, `Warn` → push to `warnings`,
    /// `Deny` → push to `errors`, `Expect` → push to `warnings`
    /// (fulfilment tracking lands in slice 5).
    pub(super) lint_override_stack: Vec<Vec<crate::lints::LintLevelOverride>>,
    /// Build-wide lint level overrides set via CLI flags
    /// (`-A NAME` / `-W NAME` / `-D NAME` / `-F NAME` / `-D warnings`).
    /// Slice 4b polish. Consulted by
    /// [`Self::effective_lint_level`] on cascade fall-through (after
    /// the `lint_override_stack` misses, before the registry
    /// default). Defaults empty for the in-process API path
    /// (`crate::typecheck`); the CLI entry point
    /// (`crate::typecheck_with_lint_overrides`) populates from the
    /// parsed flags. The `forbidden` set drives
    /// [`Self::emit_forbidden_lint_allow_errors`] — a pre-pass that
    /// emits a hard error at every inner `#[allow(NAME)]` whose name
    /// the CLI marked `-F`.
    pub(super) cli_lint_overrides: crate::lints::CliLintOverrides,
    /// Fulfilment bookkeeping for `#[expect(NAME)]` overrides
    /// (slice 5). Each entry is keyed by `(span.offset, lint_name)`
    /// of the originating `LintLevelOverride`. An entry is inserted
    /// from [`Self::type_lint_warning`] whenever the cascade returns
    /// `Expect` for the named lint — the innermost matching override
    /// is the one whose expectation got fulfilled. At end of
    /// [`Self::check`], [`Self::emit_unfulfilled_lint_expectations`]
    /// walks every item's `lint_overrides` and emits
    /// `unfulfilled_lint_expectation` for any `Expect` override whose
    /// key is absent. Byte-offset alone is unique-enough as a key —
    /// each lint-name token in the source has a distinct offset.
    pub(super) fulfilled_expectations: FxHashSet<(usize, String)>,
    /// Active `[profile]`-table knob carrier (phase-8-stdlib-floor items 3–5).
    /// Defaulted to the knobless `default` profile in [`Self::new`]; threaded
    /// from `Pipeline.profile_config` via [`Self::with_profile_config`]. Its
    /// `panics_on_alloc_failure()` accessor gates the `E_PANICKING_ALLOC_REJECTED`
    /// pass (item 4) and the `E_DERIVE_CLONE_ALLOCATES` derive check (item 5).
    pub(super) profile_config: crate::manifest::ProfileConfig,
    /// Spans already flagged by the panicking-alloc rejection pass (item 4),
    /// so re-inference of the same expression doesn't double-report.
    pub(super) alloc_rejected_spans: FxHashSet<SpanKey>,
    /// Method-call span → builtin-collection receiver name (`"Vec"` / … /
    /// `"String"`), recorded during inference when the receiver resolves to a
    /// builtin collection. The panicking-alloc rejection pass (item 4) reads
    /// this because a `MethodCall`'s span equals its *receiver's* span, so the
    /// receiver type cannot be recovered from `expr_types` at that span (the
    /// method's return type is recorded there instead).
    pub(super) method_receiver_collections: FxHashMap<SpanKey, String>,
    /// `Type.method` for every impl method that takes `self` in some form
    /// and is not deprecated: the ones a `.` after a value can name. Exported with the impl table
    /// for editor completion ([`TypeCheckResult::receiver_methods`]).
    pub(super) receiver_methods: FxHashSet<String>,
}

/// Why a closure is `OnceFunction`-typed: which captured outer binding the
/// body consumed, and where in the body the consume happened. Populated by
/// the once-callability walker when it flips its first identifier-leaf in
/// `Consuming` mode that resolves to an outer non-Copy binding.
#[derive(Debug, Clone)]
pub(super) struct OnceReason {
    /// The outer binding name (or `"self"`) that the closure body consumed.
    pub(super) consumed_binding: String,
    /// The body span where the consume occurred (the identifier-leaf, not
    /// the enclosing call). Used for diagnostics; not currently surfaced in
    /// the rejection message but kept for future polish in Step 5.
    #[allow(dead_code)]
    pub(super) consumed_span: Span,
    /// The capture is only read, by a closure this one returns, which takes
    /// it by move (core semantics §9.3, B-2026-11-15-32): borrowing it
    /// before the closure (`let x = ref x;`) keeps this one repeatable.
    pub(super) into_returned: bool,
}

impl<'a> TypeChecker<'a> {
    pub fn new(program: &'a Program, resolve_result: &'a ResolveResult) -> Self {
        TypeChecker {
            program,
            resolve_result,
            tree: None,
            current_module: None,
            trait_scopes: Default::default(),
            type_origins: FxHashMap::default(),
            env: TypeEnv::new(),
            local_scope: LocalTypeScope::new(),
            owned_at_binding_outers: Vec::new(),
            current_arm_body: None,
            current_arm_body_block: None,
            current_scrutinee_borrow_projection: false,
            current_scrutinee_core_borrowed: false,
            current_scrutinee_owned_index: None,
            core_index_ref_bindings: Vec::new(),
            bytes_copy_tails: HashSet::new(),
            scrutinee_tuple_parts_borrowed: None,
            current_scrutinee_mut_self: false,
            current_scrutinee_clone_view: false,
            current_scrutinee_ok_fix: None,
            current_scrutinee_map_index: Vec::new(),
            last_pattern_had_error: false,
            scrutinees_given_ok: FxHashSet::default(),
            core_no_move_out: Vec::new(),
            core_shorthand_field: false,
            shorthand_field_values: FxHashMap::default(),
            core_shared_depth: 0,
            core_shared_part_depth: 0,
            core_ref_copy_spans: FxHashSet::default(),
            rejected_assign_spans: Vec::new(),
            deprecated_variants: None,
            deprecated_enums: None,
            option_unwrap_receivers: FxHashSet::default(),
            option_unwrap_sites: Vec::new(),
            mut_fn_closures: FxHashSet::default(),
            core_view_lets: Vec::new(),
            braceless_arm_assign: None,
            core_ref_copy_nodes: FxHashSet::default(),
            lazy_run_calls: FxHashSet::default(),
            builtin_run_calls: FxHashSet::default(),
            core_ref_results: FxHashSet::default(),
            core_consuming_for_iterables: FxHashSet::default(),
            collect_strings_fixes: FxHashMap::default(),
            collect_receiver_ends: FxHashMap::default(),
            collect_widen_sites: FxHashMap::default(),
            collect_receiver_texts: FxHashMap::default(),
            collect_literal_fixes: FxHashMap::default(),
            into_iter_sites: FxHashMap::default(),
            into_iter_hinted: false,
            flatten_hinted: false,
            flatten_calls: FxHashMap::default(),
            core_once_calls: FxHashSet::default(),
            written_pointer_ints: Default::default(),
            written_pointer_int_suffixes: Default::default(),
            pointer_int_mixed: false,
            usize_use_site_fixes: Vec::new(),
            duration_unit_args: std::collections::HashSet::new(),
            timeout_ms_args: std::collections::HashSet::new(),
            usize_cast_lets: Vec::new(),
            usize_let_cast_spans: Default::default(),
            usize_cast_lint_scopes: Default::default(),
            usize_floor_calls: Vec::new(),
            last_mut_writes: Default::default(),
            untargeted_parses: Vec::new(),
            fn_item_spans: FxHashSet::default(),
            forking: None,
            core_moving_scrutinees: FxHashMap::default(),
            missing_required_methods: Vec::new(),
            mut_fn_local_calls: FxHashSet::default(),
            mut_fn_place_calls: FxHashSet::default(),
            receiver_write_calls: FxHashMap::default(),
            pattern_may_move: false,
            moving_scrutinees: FxHashSet::default(),
            core_borrowed_receivers: FxHashSet::default(),
            core_collect_keeps_refs: FxHashSet::default(),
            core_try_companion: false,
            core_for_into_iter_receivers: FxHashMap::default(),
            distinct_raw_receivers: FxHashSet::default(),
            core_own_param_receivers: FxHashMap::default(),
            core_generic_moves: FxHashMap::default(),
            current_fn_core_key: None,
            core_let_ref_fix: false,
            core_for_into_iter: FxHashMap::default(),
            core_for_param_elements: FxHashMap::default(),
            d5_ref_fills: Vec::new(),
            core_for_into_iter_aliases: FxHashSet::default(),
            core_let_mut_views: FxHashMap::default(),
            core_into_iter_loops: FxHashMap::default(),
            core_clone_or_into_iter: Vec::new(),
            core_clone_or_let_ref: Vec::new(),
            core_let_ref_name: None,
            core_call_sites: Vec::new(),
            core_pattern_moves: Vec::new(),
            nil_coalesce_compare: None,
            errors: Vec::new(),
            warnings: Vec::new(),
            expr_types: FxHashMap::default(),
            silent_empty_lists: Vec::new(),
            typeparam_clone_bound_spans: FxHashSet::default(),
            nested_enum_value_names: FxHashSet::default(),
            nested_enum_param_payloads: FxHashMap::default(),
            nested_enum_inst_offenders: FxHashMap::default(),
            vector_method_receivers: FxHashMap::default(),
            pointer_method_receiver_pointees: FxHashMap::default(),
            unsafe_depth: 0,
            comptime_depth: 0,
            assigning_lhs: false,
            entry_copy_write_target: None,
            index_set_target: None,
            borrow_context: None,
            mut_through_param_arg: false,
            current_return_type: None,
            current_return_impl_trait: None,
            impl_trait_return_witnesses: FxHashMap::default(),
            pending_existential_call_subs: Vec::new(),
            pending_literal_call_subs: Vec::new(),
            pending_literal_bounds: Vec::new(),
            pending_existential_projections: Vec::new(),
            pending_existential_method_callees: Vec::new(),
            pending_existential_pattern_bindings: Vec::new(),
            impl_trait_contested_origins: FxHashSet::default(),
            return_impl_trait_witnesses: Vec::new(),
            current_fn_is_gpu: false,
            current_fn_frozen_params: FxHashSet::default(),
            current_fn_frozen_lets: FxHashSet::default(),
            current_fn_closure_lets: FxHashSet::default(),
            current_fn_fn_markers: FxHashMap::default(),
            local_ident_uses: FxHashMap::default(),
            const_init_strict: false,
            const_init_resource_default: false,
            const_init_serde_default: false,
            current_fn_ref_params: FxHashSet::default(),
            fn_ref_slot_args: FxHashSet::default(),
            fn_owned_slot_args: FxHashSet::default(),
            borrowed_deref_operands: FxHashSet::default(),
            current_fn_mut_self: false,
            current_fn_is_pub: false,
            current_fn_d5_params: FxHashMap::default(),
            d5_cursor_steps: Vec::new(),
            closure_d5_params: FxHashSet::default(),
            closure_d5_spellings: FxHashMap::default(),
            frozen_param_use_spans: FxHashSet::default(),
            break_value_types: Vec::new(),
            closure_return_types: Vec::new(),
            current_self_type: None,
            current_self_borrowed: false,
            current_impl_target: None,
            current_concrete_impl_target: None,
            in_defer: false,
            in_ensures: false,
            neg_validated_suffixed_literal: None,
            wide_int_literals: Vec::new(),
            narrow_float_literals: Vec::new(),
            body_literal_vars: Vec::new(),
            literal_typed_spans: Vec::new(),
            deferred_literal_compares: Vec::new(),
            open_literal_expr: None,
            held_open_literals: Vec::new(),
            closure_param_stack: Vec::new(),
            open_closure_param_vars: std::collections::HashSet::new(),
            open_closure_param_literals: Vec::new(),
            open_tuple_literal: None,
            open_closure_values: FxHashSet::default(),
            closure_result_hints: FxHashMap::default(),
            d5_ref_lets: FxHashMap::default(),
            d5_closure_returns: FxHashMap::default(),
            call_arg_exprs: FxHashSet::default(),
            open_match_arms: false,
            compound_assign_target: None,
            wide_int_literals_judged: FxHashSet::default(),
            redundant_suffix_reported: rustc_hash::FxHashSet::default(),
            binding_class_reported: rustc_hash::FxHashSet::default(),
            vec_macro_reported: rustc_hash::FxHashSet::default(),
            refused_deferred: rustc_hash::FxHashSet::default(),
            option_result_predicates_reported: rustc_hash::FxHashSet::default(),
            string_slice_reported: rustc_hash::FxHashSet::default(),
            cast_lints_reported: FxHashSet::default(),
            open_number_casts: Vec::new(),
            clone_lints_reported: FxHashSet::default(),
            call_receiver_roots: Vec::new(),
            pending_cast_expected: Vec::new(),
            operand_casts: FxHashMap::default(),
            assoc_binding_typos_reported: rustc_hash::FxHashSet::default(),
            question_conversions: FxHashMap::default(),
            assoc_conversion_dispatch: FxHashMap::default(),
            question_ok_payload_types: FxHashMap::default(),
            wp_result_types: FxHashMap::default(),
            into_conversions: FxHashMap::default(),
            parse_conversions: FxHashMap::default(),
            try_into_conversions: FxHashMap::default(),
            display_snake_case_enums: FxHashSet::default(),
            method_callee_types: FxHashMap::default(),
            user_operator_calls: FxHashMap::default(),
            user_operator_impls: FxHashMap::default(),
            method_impl_dispatch: FxHashMap::default(),
            ufcs_calls: FxHashMap::default(),
            trait_call_expected: None,
            promoting_literal_tree: false,
            pending_const_shifts: Vec::new(),
            routed_trait_calls: FxHashSet::default(),
            dyn_coercion_spans: FxHashMap::default(),
            method_default_fills: FxHashMap::default(),
            node_default_fills: FxHashMap::default(),
            node_let_uninit_types: FxHashMap::default(),
            method_defaults: crate::default_args::method_default_table(program),
            named_fns: crate::default_args::named_param_table(program),
            log_level_fns: crate::log_calls::level_fns(program).into_keys().collect(),
            log_fields: std::collections::HashMap::new(),
            method_impl_type_subs: FxHashMap::default(),
            impl_dispatch_names: crate::impl_dispatch::ImplDispatchNames::default(),
            checked_container_hashers: FxHashSet::default(),
            checked_table_keys: FxHashSet::default(),
            adt_bounds: None,
            checked_adt_writes: FxHashSet::default(),
            reported_table_key_params: FxHashSet::default(),
            reported_table_keys: FxHashSet::default(),
            table_keys_live: false,
            reported_cross_task_params: FxHashSet::default(),
            implied_param_bounds: FxHashMap::default(),
            direct_iter_terminals: FxHashSet::default(),
            method_typeparam_receiver: FxHashMap::default(),
            method_typeparam_trait_key: FxHashMap::default(),
            method_typeparam_trait_args: FxHashMap::default(),
            blanket_method_spans: FxHashSet::default(),
            fn_value_callee_types: FxHashMap::default(),
            fn_value_param_types: FxHashMap::default(),
            error_fix_diffs: FxHashMap::default(),
            trait_locked_params: FxHashMap::default(),
            fix_awaits_binding: FxHashMap::default(),
            literal_list_sites: Vec::new(),
            literal_list_annotated: Vec::new(),
            into_iter_default_sites: FxHashMap::default(),
            range_param_sources: Vec::new(),
            range_let_sources: Vec::new(),
            range_source_uses: FxHashMap::default(),
            par_stmt_branches: FxHashMap::default(),
            tuple_literal_elems: FxHashMap::default(),
            tuple_let_sites: FxHashMap::default(),
            end_mut_rewrites: FxHashMap::default(),
            end_mut_let_rewrites: FxHashMap::default(),
            cursor_walk_rewrites: FxHashMap::default(),
            unit_main_questions: Vec::new(),
            loose_expr_spans: FxHashSet::default(),
            collapsed_mut_ref_args: FxHashSet::default(),
            as_str_calls: FxHashMap::default(),
            ref_operand_spans: FxHashMap::default(),
            call_bound_receiver_subs: None,
            method_call_ends: Vec::new(),
            call_rigid_params: Vec::new(),
            unsolved_call_vars: Vec::new(),
            reported_pointee_vars: HashSet::new(),
            open_receiver_calls: Vec::new(),
            fold_seed_frames: Vec::new(),
            deferred_operand_vars: Vec::new(),
            deferred_casts: Vec::new(),
            deferred_index_vars: Vec::new(),
            deferred_collect_arrays: Vec::new(),
            deferred_ct_eq: Vec::new(),
            unsolved_call_consts: Vec::new(),
            unsolved_array_lens: Vec::new(),
            view_tail_spans: std::collections::HashSet::new(),
            collection_vars: FxHashSet::default(),
            pending_atomic_inners: Vec::new(),
            pending_buf_sources: Vec::new(),
            atomic_generic_params: FxHashMap::default(),
            buf_generic_params: FxHashMap::default(),
            call_site_callers: FxHashMap::default(),
            aliased_call_vars: Vec::new(),
            deferred_receiver_bounds: Vec::new(),
            call_borrowed_fn_params: Vec::new(),
            call_mut_fn_params: Vec::new(),
            mut_fn_slot_args: FxHashSet::default(),
            deferred_call_bounds: Vec::new(),
            deferred_assoc_impl_bounds: Vec::new(),
            dbg_arg_types: FxHashMap::default(),
            impl_trait_captures: FxHashMap::default(),
            method_unwrap_inner_types: FxHashMap::default(),
            optional_chain_lowering: FxHashMap::default(),
            method_unwrap_err_types: FxHashMap::default(),
            pending_expected_call_return: None,
            pending_wp_expected: None,
            pending_unwrap_receiver_expectation: None,
            pending_expected_call_payload: None,
            pending_expected_method_return: None,
            temp_recv_elem_types: FxHashMap::default(),
            tensor_index_recv_types: FxHashMap::default(),
            index_recv_vec_types: FxHashMap::default(),
            enum_discriminants: crate::ast::EnumDiscriminantTable::default(),
            local_discriminant_calls: Vec::new(),
            temp_recv_mapset_types: FxHashMap::default(),
            temp_recv_len_elem_types: FxHashMap::default(),
            iter_terminal_elem_types: FxHashMap::default(),
            iter_terminal_acc_types: FxHashMap::default(),
            channel_elem_types: FxHashMap::default(),
            stats_elem_types: FxHashMap::default(),
            gpu_dispatch_wgsl: FxHashMap::default(),
            gpu_reduce_int_elems: FxHashMap::default(),
            gpu_resident_field: FxHashMap::default(),
            task_join_return_types: FxHashMap::default(),
            user_effect_resources: FxHashMap::default(),
            resource_key_types: FxHashMap::default(),
            user_resource_override_types: FxHashMap::default(),
            bare_assoc_fn_targets: FxHashMap::default(),
            path_call_method_dispatch: FxHashSet::default(),
            call_type_subs: FxHashMap::default(),
            node_types: FxHashMap::default(),
            by_value_bindings: FxHashMap::default(),
            node_generic_frames: vec![Vec::new()],
            node_generic_frame_proj_traits: vec![ProjTraits::default()],
            current_generic_frame: 0,
            node_call_subs: FxHashMap::default(),
            node_type_links: Vec::new(),
            node_type_slots: Vec::new(),
            fn_return_types: FxHashMap::default(),
            fn_self_types: FxHashMap::default(),
            current_impl_span: None,
            current_default_trait: None,
            node_method_callees: FxHashMap::default(),
            node_method_impls: FxHashMap::default(),
            node_call_callees: FxHashMap::default(),
            variant_patterns: FxHashMap::default(),
            current_call_node: None,
            node_operator_calls: FxHashMap::default(),
            current_op_node: None,
            float_coerced_arg_sites: FxHashMap::default(),
            cast_source_unsigned: FxHashSet::default(),
            weak_elem_store_sites: FxHashSet::default(),
            string_literal_spans: FxHashMap::default(),
            tuple_literal_spans: FxHashMap::default(),
            int_literal_spans: FxHashMap::default(),
            collection_literal_spans: FxHashMap::default(),
            weak_slot_reads: FxHashSet::default(),
            weak_elem_read_sites: FxHashSet::default(),
            index_read_is_fresh_value: FxHashSet::default(),
            call_type_subs_mangle: FxHashMap::default(),
            call_type_subs_te: FxHashMap::default(),
            pattern_binding_types: FxHashMap::default(),
            pattern_binding_inner_types: FxHashMap::default(),
            pattern_binding_borrow_modes: FxHashMap::default(),
            owned_let_bindings: FxHashSet::default(),
            view_let_bindings: FxHashSet::default(),
            pattern_binding_inner_unresolved: FxHashMap::default(),
            pending_typevar_pattern_bindings: Vec::new(),
            freshened_scrutinee_vars: std::collections::HashSet::new(),
            enclosing_bounds: FxHashMap::default(),
            enclosing_param_sites: FxHashMap::default(),
            blanket_impl_bound: None,
            enclosing_assoc_eqs: FxHashMap::default(),
            ambiguous_assoc_reported: FxHashSet::default(),
            enclosing_proj_bounds: FxHashMap::default(),
            current_body_dim_scope: Vec::new(),
            current_fn_const_params: Vec::new(),
            current_impl_const_params: Vec::new(),
            enclosing_trait: None,
            fn_self_type: None,
            closure_once_reasons: FxHashMap::default(),
            current_stmt: None,
            once_slot_types: Vec::new(),
            returned_closure_spans: Default::default(),
            capture_walk_by_move: Default::default(),
            closure_param_seeds: FxHashMap::default(),
            core_view_closure_params: FxHashMap::default(),
            copy_item_closure_params: FxHashMap::default(),
            current_fn_stdlib_origin: false,
            compiling_stdlib: false,
            library_methods_from_source: false,
            pruned_library_methods: std::collections::HashMap::new(),
            option_recv_spans: FxHashSet::default(),
            prefix_let_sites: FxHashMap::default(),
            let_binding_ends: FxHashMap::default(),
            pattern_view_bindings: FxHashSet::default(),
            current_fn_body_offset: 0,
            assign_widen_let: None,
            literal_fills_written_wide: FxHashSet::default(),
            iter_lets: FxHashMap::default(),
            untyped_let_names: FxHashMap::default(),
            collect_items: FxHashMap::default(),
            collect_early_uses: FxHashMap::default(),
            struct_call_literals: FxHashMap::default(),
            iter_let_uses: FxHashMap::default(),
            str_lit_lets: FxHashMap::default(),
            literal_lets: FxHashMap::default(),
            closure_tail_lets: FxHashMap::default(),
            literal_feeds: FxHashMap::default(),
            literal_pushes: FxHashMap::default(),
            literal_tuple_pushes: FxHashMap::default(),
            literal_map_values: FxHashMap::default(),
            literal_tuple_sources: FxHashMap::default(),
            literal_tuple_lets: FxHashMap::default(),
            read_only_slice_lets: FxHashMap::default(),
            read_only_slice_let_uses: FxHashMap::default(),
            timeout_duration_args: FxHashMap::default(),
            open_collection_let: None,
            pinned_into_iter_literal: None,
            iter_literal_chain: None,
            array_element_hint: None,
            literal_collection_uses: FxHashMap::default(),
            str_lit_let_uses: FxHashMap::default(),
            list_lit_lets: FxHashMap::default(),
            list_lit_let_uses: FxHashMap::default(),
            open_collection_lets: FxHashMap::default(),
            open_collection_let_uses: FxHashMap::default(),
            append_is_push: FxHashSet::default(),
            str_list_lets: FxHashMap::default(),
            str_list_let_uses: FxHashMap::default(),
            str_list_results: FxHashMap::default(),
            peekable_arity_reported: FxHashSet::default(),
            array_arity_reported: FxHashSet::default(),
            str_retyped_uses: FxHashSet::default(),
            weak_store_actual: None,
            retyped_int_literal: None,
            baked_impls: FxHashSet::default(),
            impl_self_types: FxHashMap::default(),
            registering_baked: false,
            overlap_from_program: false,
            reported_uninferrable_empty_literal: false,
            variant_ctor_in_callee: false,
            variant_lint_deferred: FxHashSet::default(),
            fn_item_in_callee: false,
            uninferrable_binding_origins: FxHashMap::default(),
            stdlib_self_module: None,
            lint_override_stack: Vec::new(),
            cli_lint_overrides: crate::lints::CliLintOverrides::default(),
            fulfilled_expectations: FxHashSet::default(),
            profile_config: crate::manifest::ProfileConfig::default(),
            alloc_rejected_spans: FxHashSet::default(),
            method_receiver_collections: FxHashMap::default(),
            receiver_methods: FxHashSet::default(),
        }
    }

    /// Attach the manifest's `[profile]`-table knob carrier (phase-8-stdlib-floor
    /// item 3). Builder method, defaulted to the knobless `default` profile in
    /// [`Self::new`]. Accepts a bare [`crate::manifest::CompileProfile`] (via
    /// `From`) or the full [`crate::manifest::ProfileConfig`], mirroring the
    /// effect-checker's `impl Into<ProfileConfig>` thread. Read by the
    /// `panic_on_alloc_failure`-gated rejection passes (items 4–5).
    pub fn with_profile_config(
        mut self,
        config: impl Into<crate::manifest::ProfileConfig>,
    ) -> Self {
        self.profile_config = config.into();
        self
    }

    /// Attach CLI-driven build-wide lint level overrides (slice 4b
    /// polish — `-A NAME` / `-W NAME` / `-D NAME` / `-F NAME` /
    /// `-D warnings`). Builder method, defaulted empty in
    /// [`Self::new`]. See [`crate::lints::CliLintOverrides`] for the
    /// resolution rule.
    pub fn with_cli_lint_overrides(mut self, overrides: crate::lints::CliLintOverrides) -> Self {
        if overrides.strict_core {
            self.env.vec_is_ord = true;
        }
        self.cli_lint_overrides = overrides;
        self
    }

    /// Mark this checker as compiling a baked stdlib module standalone
    /// (`lower_stdlib_source`), so `register_baked_stdlib` does NOT apply the
    /// always-injected-stdlib collision-skip to it (#34). A user program leaves
    /// this `false` and collision-skips any module it redefines.
    pub fn compiling_stdlib(mut self) -> Self {
        self.compiling_stdlib = true;
        self
    }

    /// Type a call of a library type's method through the source `impl`
    /// that declares it, when there is one, rather than through the
    /// hard-coded arms. See [`crate::prelude::LIBRARY_SOURCES`].
    /// See [`Self::pruned_library_methods`].
    pub fn with_pruned_library_methods(
        mut self,
        pruned: std::collections::HashMap<String, HashSet<String>>,
    ) -> Self {
        self.pruned_library_methods = pruned;
        self
    }

    /// The dependency traits each file of the source does not import
    /// ([`crate::trait_scope`]); none, unless a package's check sets them.
    pub fn with_trait_scopes(mut self, scopes: crate::trait_scope::HiddenTraits) -> Self {
        self.trait_scopes = scopes;
        self
    }

    pub fn library_methods_from_source(mut self) -> Self {
        self.library_methods_from_source = true;
        self.env.vec_is_ord = true;
        self
    }

    /// Exclude the baked-stdlib entry named `module` (e.g. `"cli.kara"`) from
    /// the prelude injection, so a stdlib module type-checked as its own
    /// program is not confronted with a duplicate of itself. Pairs with
    /// [`Self::compiling_stdlib`]; see [`Self::stdlib_self_module`] for why the
    /// duplicate is not merely redundant but actively error-producing.
    pub fn excluding_stdlib_self_copy(mut self, module: &str) -> Self {
        self.stdlib_self_module = Some(module.to_string());
        self
    }

    /// Attach a project-wide `ProgramTree` so cross-module visibility checks
    /// (CR-24 slice 6) can consult origin modules. Without the tree, the
    /// typechecker runs in single-file mode exactly as before.
    pub fn with_tree(
        mut self,
        tree: &'a crate::module::ProgramTree,
        module_id: crate::module::ModuleId,
    ) -> Self {
        self.tree = Some(tree);
        self.current_module = Some(module_id);
        self.trait_scopes = crate::trait_scope::HiddenTraits::whole(
            crate::trait_scope::hidden_traits(tree, module_id),
        );
        self
    }

    pub fn check(mut self) -> TypeCheckResult {
        inference::clear_literal_vars();
        if self.trait_scopes.is_empty() {
            self.trait_scopes = self.cli_lint_overrides.hidden_traits.clone();
        }
        // A lone file has no tree to ask: its imports were spliced away, and
        // the splice recorded which gated traits they left out.
        if !self.trait_scopes.computed && self.tree.is_none() {
            let hidden: crate::trait_scope::Hidden = self
                .program
                .unimported_gated_traits
                .iter()
                .cloned()
                .collect();
            self.trait_scopes.push(
                0,
                self.program.library_start.unwrap_or(usize::MAX / 4),
                hidden,
            );
        }
        self.build_type_env();
        self.validate_derive_copy();
        // Fallible-allocation: under `panic_on_alloc_failure = false`, reject a
        // `#[derive(Clone)]` whose synthesized clone may panic on OOM
        // (phase-8-stdlib-floor item 5). No-op in the default mode.
        self.validate_derive_clone_allocates();
        self.validate_derived_traits_recursive();
        self.validate_derive_lists();
        self.validate_derive_names();
        self.validate_bound_assoc_bindings();
        self.validate_serde_default_constants();
        self.warn_implied_derives();
        self.warn_derived_field_traits();
        self.warn_recursive_enums_through_wrappers();
        self.refuse_uninferable_type_params();
        self.warn_discarded_doc_comments();
        self.validate_enum_payload_no_nested_enum();
        self.validate_derive_arithmetic();
        self.check_signature_visibility();
        self.check_inherent_impl_locality();
        self.check_package_coherence();
        // Phase 6 line 218 slice 2 — reject ScopeLocal-marked types
        // (e.g. `TaskHandle[T]`) appearing in escape positions:
        // function/method return type, struct/enum field type. The
        // channel-send escape check fires from
        // `stdlib_io::infer_channel_method`'s Sender.send arm.
        self.check_scope_local_escape();
        if self.cli_lint_overrides.strict_core {
            self.check_archived_exports();
        }
        // Lint-level slice 4b follow-up — synthesize `unknown_lint`
        // warnings for every override naming a lint not in the
        // central registry. Runs as a pre-pass so the per-item
        // cascade-aware emission path is already wired (see
        // `emit_unknown_lint_warnings`).
        self.emit_unknown_lint_warnings();
        // Lint-level slice 4b polish — CLI `-F NAME` (forbid mode)
        // rejects inner `#[allow(NAME)]` with a hard error. Pre-pass
        // runs before per-item checks so a downstream emission site
        // that the forbidden `#[allow]` *would* have suppressed
        // still surfaces (the inner attribute is invalid; the lint
        // should fire). See `emit_forbidden_lint_allow_errors`.
        self.emit_forbidden_lint_allow_errors();
        // Lint-level slice 5 — `#[expect(unfulfilled_lint_expectation)]`
        // is rejected at typecheck time (would be circular — the
        // expect would silence its own unfulfilled warning, which is
        // its own fulfilling event). Pre-pass mirrors the forbid
        // shape: walks every item's `lint_overrides` and emits the
        // hard error before any other slice-5 machinery runs.
        self.emit_expect_on_unfulfilled_errors();
        // `#[non_exhaustive]` slice 6 — stdlib hygiene lint. Runs as a
        // pre-pass for the same reason: cascade-aware emission needs
        // each enum's own `lint_overrides` pushed as the innermost
        // frame before `type_lint_warning` consults the stack.
        self.emit_missing_non_exhaustive_warnings();
        // B-2026-08-13-8 — must be computed BEFORE `check_items`, which is
        // where method calls resolve and where the winning impl's qualified
        // name is recorded. Reads the program AST through the same shared
        // helper codegen and the interpreter call, so all three agree on which
        // impls need more than a head name and on what that name is.
        self.impl_dispatch_names = crate::impl_dispatch::collect_impl_dispatch_names(self.program);
        // B-2026-08-18-13 — the corner the qualified-name machinery above
        // cannot rename its way out of. A colliding group whose targets carry
        // CONST arguments (`Array[i64, 3]`, `Tensor[f32, [4]]`) cannot be
        // rendered, so the group is deliberately left unqualified and collapses
        // onto one `Head.method` symbol — after which the two backends disagree
        // about which member owns it. Measured on two `impl Head for
        // Tensor[f32, [2]]` / `Tensor[f64, [2]]` blocks with an `f32` receiver:
        // `--interp` printed `F64`, `karac build` printed `F32`, and `karac
        // check` accepted the program. Refusing it is the only honest answer
        // available, and it is what keeps `Array` — newly dispatchable in this
        // row — from joining that class.
        self.reject_blanket_impl_overlaps();
        self.reject_unqualifiable_impl_collisions();
        self.check_declared_table_keys();
        self.check_items();
        self.check_implied_param_bounds();
        // Literals outside any function body (a `const`, a `static`).
        self.default_literal_vars(0);
        self.lint_open_number_casts(0);
        self.check_wide_int_literals();
        self.check_narrow_float_literals();
        self.finalize_typevar_pattern_bindings();
        self.finalize_pattern_binding_inner_types();
        self.finalize_closure_expr_types();
        self.report_silent_empty_lists();
        // Fallible-allocation: under `panic_on_alloc_failure = false`, reject
        // every panicking heap-allocating site (phase-8-stdlib-floor item 4).
        // Runs after `check_items` so `expr_types` (the receiver-type source)
        // is fully populated; a no-op in the default mode.
        self.check_panicking_alloc_rejections();
        // FE-3 — `#[gpu]` call-graph validation (recursion rejection). Runs
        // after `check_items` so `method_callee_types` (the precise method
        // resolution the call graph joins on) is fully populated. See
        // `gpu_call_graph.rs` and design.md § GPU Subset Constraints.
        self.check_gpu_call_graph();
        // Lint-level slice 5 — end-of-typecheck sweep. Walks every
        // item's `lint_overrides` and emits `unfulfilled_lint_expectation`
        // for any `Expect` override that wasn't fulfilled during
        // `check_items`. Runs AFTER `check_items` because the
        // fulfilment bookkeeping needs every emission site to have
        // executed; runs BEFORE the TypeCheckResult is returned so
        // the new warnings flow through the normal channel.
        self.emit_unfulfilled_lint_expectations();
        self.unwrap_recv_fixes();
        self.prefix_let_fixes();
        let trait_impls: FxHashSet<(String, String)> = self
            .env
            .impls
            .iter()
            .filter_map(|imp| imp.trait_name.clone().map(|t| (t, imp.target_type.clone())))
            .collect();
        // Companion to `trait_impls`: which method bodies each trait impl
        // supplies. See the field doc on `trait_impl_methods` for why the
        // operator-lowering pass needs the method names and not just the
        // trait names.
        let trait_impl_methods: FxHashSet<(String, String)> = self
            .env
            .impls
            .iter()
            .filter(|imp| imp.trait_name.is_some())
            .flat_map(|imp| {
                imp.methods
                    .keys()
                    .map(|m| (imp.target_type.clone(), m.clone()))
            })
            .collect();
        // The same, for the impls the program wrote: the appended library's
        // are left out (B-2026-11-23-15).
        let library = self.program.library_start.unwrap_or(usize::MAX);
        let program_trait_impl_methods: FxHashSet<(String, String)> = self
            .env
            .impls
            .iter()
            .filter(|imp| {
                imp.trait_name.is_some() && imp.target_span.is_some_and(|s| s.offset < library)
            })
            .flat_map(|imp| {
                imp.methods
                    .keys()
                    .map(|m| (imp.target_type.clone(), m.clone()))
            })
            .collect();
        // Phase 7 user-`impl Drop` dispatch — Prereq.1. Surface the
        // `Type → "Type.drop"` mapping for every `impl Drop for Type`
        // that passed `env_add_impl`'s focused signature validation.
        // Reads from `self.env.impls` (the same source `trait_impls`
        // filters above) so an impl block that errored out early
        // never appears here. The method key shape (`Type.drop`)
        // mirrors the registration shape used by `must_use_functions`
        // and `method_callee_types`, so downstream phases can index
        // into the same impl-method table.
        let drop_method_keys: FxHashMap<String, String> = self
            .env
            .impls
            .iter()
            .filter(|imp| imp.trait_name.as_deref() == Some("Drop"))
            .map(|imp| (imp.target_type.clone(), format!("{}.drop", imp.target_type)))
            .collect();
        // Resolve the parked existential type-arg bindings now that every
        // body has been walked and `impl_trait_return_witnesses` is complete
        // (B-2026-08-22-12). `record_call_type_subs` could not do this inline:
        // a call site is often checked BEFORE the function whose body reveals
        // the witness, so at record time the answer did not exist yet. An
        // origin still without a single witness — contested, or a TAIT — is
        // skipped, leaving codegen's loud fall-through rather than a guess.
        for (call, param, origin) in std::mem::take(&mut self.pending_existential_call_subs) {
            let Some(witness) = self.impl_trait_return_witnesses.get(&origin) else {
                continue;
            };
            if let Some(name) = crate::typechecker::types::type_to_concrete_or_param_name(witness) {
                self.call_type_subs
                    .entry(call)
                    .or_default()
                    .insert(param.clone(), name);
            }
            if let Some(tok) = crate::typechecker::types::type_to_mono_mangle_token(witness) {
                self.call_type_subs_mangle
                    .entry(call)
                    .or_default()
                    .insert(param, tok);
            }
        }
        for (node, trait_name, origin) in std::mem::take(&mut self.pending_existential_projections)
        {
            let Some(witness) = self.impl_trait_return_witnesses.get(&origin).cloned() else {
                continue;
            };
            if let Some((ty, frame)) = self.node_types.get(&node).cloned() {
                let ty = self.project_through_witness(&ty, &trait_name, &witness);
                self.node_types.insert(node, (ty, frame));
            }
        }
        for (node, method, origin, scope) in
            std::mem::take(&mut self.pending_existential_method_callees)
        {
            let Some(witness) = self.impl_trait_return_witnesses.get(&origin).cloned() else {
                continue;
            };
            // The witness is written over the defining function's generics
            // (`VecIntoIter[T]` for `fn evs[T](..) -> impl Iterator[Item = T]`);
            // the callee's receiver substitutions are the caller's, so read it
            // at this use's arguments, as its type lowers (B-2026-11-06-26).
            let at_use: std::collections::HashMap<String, SubstValue> = scope
                .iter()
                .filter(|(n, t)| !matches!(t, Type::TypeParam(p) if p == n))
                .map(|(n, t)| (n.clone(), SubstValue::Type(t.clone())))
                .collect();
            let witness = inference::substitute_type_params(&witness, &at_use);
            // An inherent library method names its owner; a trait method
            // (`sum`, `map`, a provided body) is keyed on the witness type,
            // as the same call on a concretely typed receiver is.
            let Some(owner) = self
                .library_source_method_owner(&witness, &method)
                .or_else(|| crate::typechecker::types::method_callee_type_name(&witness))
            else {
                continue;
            };
            self.node_method_callees
                .entry(node)
                .or_insert_with(|| format!("{owner}.{method}"));
            self.record_receiver_impl_subs_at(node, &witness, &owner, &method);
        }
        for (binding, origin) in std::mem::take(&mut self.pending_existential_pattern_bindings) {
            let Some(witness) = self.impl_trait_return_witnesses.get(&origin) else {
                continue;
            };
            if let Some(name) = crate::typechecker::types::method_callee_type_name(witness) {
                self.pattern_binding_types.insert(binding, name);
            }
        }
        // B-2026-09-03-26: resolve the clone predicate against the FINAL
        // `expr_types`. It must run here rather than incrementally at record
        // time, because `record_declared_type_for_polymorphic_rhs` and the
        // substitution-resolution pass in `patterns.rs` both rewrite spans
        // after the fact — an incrementally-built set would disagree with the
        // map the ownership pass actually reads. The one arm that cannot be
        // resolved late is `TypeParam`, whose bounds are scope state; it was
        // captured in flight and is consulted here only when the span's FINAL
        // type is still a type parameter.
        let clonable_expr_spans: FxHashSet<SpanKey> = self
            .expr_types
            .iter()
            .filter(|(key, ty)| match ty {
                Type::TypeParam(_) => self.typeparam_clone_bound_spans.contains(*key),
                // `.clone()` resolves on any `Vec`, but it only checks when
                // the elements clone too; a fix that writes it on a `Vec` of
                // a type with no `.clone()` starts a cascade of derives where
                // the right repair is elsewhere (B-2026-11-04-2).
                // A type whose `.clone()` is its own `impl Clone` (a
                // library hasher's, or a program's) resolves through impl
                // dispatch, so `clone_receiver_self_type` answers None for
                // it; the impl still makes `.clone()` the fix to suggest.
                // A tuple, `Option` or `Result` whose parts clone resolves
                // too (B-2026-12-03-16).
                _ => self.clone_resolves_on(ty) && self.type_supports_clone(ty),
            })
            .map(|(key, _)| *key)
            .collect();
        let (copy_derivable_expr_spans, copy_derive_first_steps) =
            if self.cli_lint_overrides.strict_core {
                self.copy_derivable_expr_spans(&clonable_expr_spans)
            } else {
                Default::default()
            };
        // B-2026-09-10-13 — drain the instantiation-side nested-enum-payload
        // offenders gathered during body inference. Must run before `errors`
        // moves into the result below.
        self.emit_nested_enum_inst_errors();
        self.settle_deferred_call_vars();
        let bounds_from = self.errors.len();
        self.discharge_deferred_call_bounds();
        self.annotate_literal_list_refusals(bounds_from);
        self.report_pending_atomic_inners();
        self.report_pending_buf_sources();
        self.discharge_deferred_operand_vars();
        self.discharge_deferred_casts();
        self.discharge_deferred_index_vars();
        self.discharge_deferred_collect_arrays();
        self.discharge_deferred_ct_eq();
        self.report_unsolved_call_vars();
        self.report_open_receiver_calls();
        self.discharge_deferred_assoc_impl_bounds();
        let distinct_type_traits = self.env.distinct_types.clone();
        let copy_traits = self.copy_traits();
        let distinct_bases = self.env.distinct_bases.clone();
        let distinct_params = self.env.distinct_params.clone();
        let impl_trait_assoc_types = self.impl_trait_assoc_types();
        let node_dyn_coercions = self.dyn_coercion_nodes();
        let trait_rpit_origins = self.trait_rpit_origins();
        let blanket_impls = self
            .env
            .impls
            .iter()
            .filter_map(|imp| {
                let tr = imp.trait_name.as_ref()?;
                let gp = imp.generic_params.as_ref()?;
                gp.params
                    .iter()
                    .any(|p| p.name == imp.target_type)
                    .then(|| (tr.clone(), imp.target_type.clone()))
            })
            .collect();
        let compiler_builtins = self.env.compiler_builtins.clone();
        let must_use_functions = self.env.must_use_functions.clone();
        let (node_types, node_call_subs) = self.resolved_node_tables();
        self.emit_atomic_instance_errors(&node_call_subs);
        self.emit_buf_instance_errors(&node_call_subs);
        self.emit_core_generic_move_errors(&node_call_subs);
        if self.cli_lint_overrides.strict_core || self.library_methods_from_source {
            self.fn_env_cross_task_pass(&node_types, &node_call_subs);
        }
        let mut core_task_moved_captures = FxHashMap::default();
        if self.library_methods_from_source && !self.cli_lint_overrides.strict_core {
            // The MIR builder reads which captures move from this table; its
            // own borrow check reports the rest.
            core_task_moved_captures = self.core_taskgroup_pass(&node_types, false);
        }
        if self.cli_lint_overrides.strict_core {
            core_task_moved_captures = self.core_taskgroup_pass(&node_types, true);
            self.core_once_calls = self.emit_core_ref_write_errors(&node_types);
        }
        let (core_escaping_closures, core_closure_result_only) =
            if self.cli_lint_overrides.strict_core {
                let esc = crate::core_escape::analyze(self.program, Some(&node_types));
                for (span, message) in esc.errors {
                    self.type_error(message, span, TypeErrorKind::TypeMismatch);
                }
                (esc.escaping_closures, esc.closure_result_only)
            } else {
                Default::default()
            };
        self.parenthesize_suffix_fixes();
        self.emit_written_pointer_int_fixes();
        self.report_untargeted_parses();
        // A library type kept private to its module reads by its path
        // (`std.time.Duration`, B-2026-10-19-10).
        for e in &mut self.errors {
            if let std::borrow::Cow::Owned(m) = crate::prelude::display_private_names(&e.message) {
                e.message = m;
            }
        }
        // The string view is `Str` in the source and the pages; `StringSlice`
        // is the checker's name for it (B-2026-10-21-79).
        for e in self.errors.iter_mut().chain(self.warnings.iter_mut()) {
            for text in [Some(&mut e.message), e.expected.as_mut(), e.got.as_mut()]
                .into_iter()
                .flatten()
            {
                if let std::borrow::Cow::Owned(m) = display_str_view(text) {
                    *text = m;
                }
            }
        }
        if !self.once_slot_types.is_empty() {
            let once = std::mem::take(&mut self.once_slot_types);
            self.errors.retain(|e| {
                !once
                    .iter()
                    .any(|t| e.message.contains(&format!("`{t}` does not implement")))
            });
        }
        // A call of a method its impl left out (E0203, which is reported) is
        // not a missing method of its own: the trait's default bodies and
        // the program's calls all name it (B-2026-11-25-62).
        if !self.missing_required_methods.is_empty() {
            let missing = std::mem::take(&mut self.missing_required_methods);
            self.errors.retain(|e| {
                !matches!(e.kind, TypeErrorKind::NoMethodFound)
                    || !missing.iter().any(|(ty, m)| {
                        let head = format!("no method '{m}' on type '{ty}");
                        e.message
                            .strip_prefix(&head)
                            .is_some_and(|rest| rest.starts_with('\'') || rest.starts_with('['))
                    })
            });
        }
        // One finding at one place is reported once, however many passes
        // reached it: `fn f(x: dyn Iterator)` lowers its parameter type for
        // the signature and again for the body, and printed the unbound
        // `Item` twice.
        let mut seen = FxHashSet::default();
        self.errors
            .retain(|e| seen.insert((e.span.offset, e.span.length, e.message.clone())));
        // A refusal of a method deferred.md schedules says where it is.
        for e in &mut self.errors {
            if crate::deferred_surface::annotate(&mut e.message) {
                e.fix_it = None;
            }
        }
        TypeCheckResult {
            impls: std::mem::take(&mut self.env.impls),
            receiver_methods: std::mem::take(&mut self.receiver_methods),
            errors: self.errors,
            warnings: self.warnings,
            expr_types: self.expr_types,
            clonable_expr_spans,
            copy_derivable_expr_spans,
            copy_derive_first_steps,
            str_retyped_uses: std::mem::take(&mut self.str_retyped_uses),
            core_once_calls: std::mem::take(&mut self.core_once_calls),
            once_closure_reasons: self
                .closure_once_reasons
                .iter()
                .map(|(k, r)| (*k, (r.consumed_binding.clone(), r.consumed_span)))
                .collect(),
            fn_item_spans: std::mem::take(&mut self.fn_item_spans),
            core_ref_copy_spans: self.core_ref_copy_spans,
            rejected_assign_spans: self.rejected_assign_spans,
            core_ref_copy_nodes: self.core_ref_copy_nodes,
            lazy_run_calls: self.lazy_run_calls,
            core_consuming_for_iterables: self.core_consuming_for_iterables,
            core_moving_scrutinees: self.core_moving_scrutinees,
            mut_fn_local_calls: self.mut_fn_local_calls,
            mut_fn_place_calls: self.mut_fn_place_calls,
            receiver_write_calls: self.receiver_write_calls,
            core_borrowed_receivers: self.core_borrowed_receivers,
            core_for_into_iter_receivers: self.core_for_into_iter_receivers,
            distinct_raw_receivers: self.distinct_raw_receivers,
            core_own_param_receivers: self.core_own_param_receivers,
            core_fresh_index_reads: self.index_read_is_fresh_value.clone(),
            core_escaping_closures,
            option_unwrap_sites: self.option_unwrap_sites,
            mut_fn_closures: self.mut_fn_closures,
            core_view_lets: self.core_view_lets,
            core_closure_result_only,
            core_task_moved_captures,
            vector_method_receivers: self.vector_method_receivers,
            pointer_method_receiver_pointees: self.pointer_method_receiver_pointees,
            impl_assoc_types: self
                .env
                .impl_assoc_types
                .iter()
                .filter(|(_, e)| e.gat_params.is_empty())
                .map(|(k, e)| (k.clone(), e.ty.clone()))
                .collect(),
            impl_trait_assoc_types,
            struct_info: self.env.structs,
            enum_info: self.env.enums,
            union_info: self.env.unions,
            distinct_type_traits,
            copy_traits,
            distinct_bases,
            distinct_params,
            question_conversions: self.question_conversions,
            assoc_conversion_dispatch: self.assoc_conversion_dispatch,
            question_ok_payload_types: self.question_ok_payload_types,
            wp_result_types: self.wp_result_types,
            trait_impls,
            trait_impl_methods,
            program_trait_impl_methods,
            drop_method_keys,
            into_conversions: self.into_conversions,
            parse_conversions: self.parse_conversions,
            try_into_conversions: self.try_into_conversions,
            display_snake_case_enums: self.display_snake_case_enums,
            method_callee_types: self.method_callee_types,
            user_operator_calls: self.user_operator_calls,
            user_operator_impls: self.user_operator_impls,
            method_impl_dispatch: self.method_impl_dispatch,
            ufcs_calls: self.ufcs_calls,
            node_dyn_coercions,
            method_default_fills: self.method_default_fills,
            node_default_fills: self.node_default_fills,
            node_let_uninit_types: self.node_let_uninit_types,
            method_impl_type_subs: self.method_impl_type_subs,
            direct_iter_terminals: self.direct_iter_terminals,
            method_typeparam_receiver: self.method_typeparam_receiver,
            method_typeparam_trait_key: self.method_typeparam_trait_key,
            method_typeparam_trait_args: self.method_typeparam_trait_args,
            fn_value_callee_types: self.fn_value_callee_types,
            fn_value_param_types: self.fn_value_param_types,
            error_fix_diffs: self.error_fix_diffs,
            trait_locked_params: self.trait_locked_params,
            fix_awaits_binding: self.fix_awaits_binding,
            par_stmt_branches: self.par_stmt_branches,
            dbg_arg_types: self.dbg_arg_types,
            impl_trait_captures: self.impl_trait_captures,
            method_unwrap_inner_types: self.method_unwrap_inner_types,
            optional_chain_lowering: self.optional_chain_lowering,
            method_unwrap_err_types: self.method_unwrap_err_types,
            temp_recv_elem_types: self.temp_recv_elem_types,
            tensor_index_recv_types: self.tensor_index_recv_types,
            index_recv_vec_types: self.index_recv_vec_types,
            enum_discriminants: self.enum_discriminants,
            local_discriminant_calls: self.local_discriminant_calls,
            temp_recv_mapset_types: self.temp_recv_mapset_types,
            temp_recv_len_elem_types: self.temp_recv_len_elem_types,
            iter_terminal_elem_types: self.iter_terminal_elem_types,
            iter_terminal_acc_types: self.iter_terminal_acc_types,
            channel_elem_types: self.channel_elem_types,
            stats_elem_types: self.stats_elem_types,
            gpu_dispatch_wgsl: self.gpu_dispatch_wgsl,
            gpu_reduce_int_elems: self.gpu_reduce_int_elems,
            gpu_resident_field: self.gpu_resident_field,
            task_join_return_types: self.task_join_return_types,
            bare_assoc_fn_targets: self.bare_assoc_fn_targets,
            path_call_method_dispatch: self.path_call_method_dispatch,
            call_type_subs: self.call_type_subs,
            node_types,
            by_value_bindings: std::mem::take(&mut self.by_value_bindings),
            default_copy_spans: self.program.default_copy_spans.clone(),
            node_generic_frames: std::mem::take(&mut self.node_generic_frames),
            node_generic_frame_proj_traits: std::mem::take(
                &mut self.node_generic_frame_proj_traits,
            ),
            node_call_subs,
            node_method_callees: std::mem::take(&mut self.node_method_callees),
            node_operator_calls: std::mem::take(&mut self.node_operator_calls),
            node_method_impls: std::mem::take(&mut self.node_method_impls),
            node_call_callees: std::mem::take(&mut self.node_call_callees),
            variant_patterns: std::mem::take(&mut self.variant_patterns),
            fn_return_types: std::mem::take(&mut self.fn_return_types),
            fn_self_types: std::mem::take(&mut self.fn_self_types),
            float_coerced_arg_sites: self.float_coerced_arg_sites,
            cast_source_unsigned: self.cast_source_unsigned,
            weak_elem_store_sites: self.weak_elem_store_sites,
            weak_elem_read_sites: self.weak_elem_read_sites,
            call_type_subs_mangle: self.call_type_subs_mangle,
            call_type_subs_te: self.call_type_subs_te,
            pattern_binding_types: self.pattern_binding_types,
            impl_trait_witness_types: self.impl_trait_return_witnesses.clone(),
            trait_rpit_origins,
            blanket_impls,
            impl_trait_return_witnesses: self
                .impl_trait_return_witnesses
                .iter()
                .map(|(k, v)| (*k, Self::type_to_type_expr(v)))
                .collect(),
            pattern_binding_inner_types: self.pattern_binding_inner_types,
            pattern_binding_borrow_modes: self.pattern_binding_borrow_modes,
            compiler_builtins,
            must_use_functions,
            queries: Vec::new(),
        }
    }

    /// Walk every top-level item's `lint_overrides` (and impl-block
    /// methods' overrides) and emit `unknown_lint` warnings for any
    /// lint name not in the central registry. Each emission pushes
    /// the originating item's frame (and the surrounding impl-block
    /// frame for methods) onto `lint_override_stack` first, so the
    /// generic `type_lint_warning` cascade lookup sees the item's
    /// own overrides as the innermost scope — that's how
    /// `#[allow(unknown_lint, removed_lint)]` self-suppresses (the
    /// synthesized warning's span lives inside the attribute slot,
    /// which sits outside the item's body-span, so a span-based
    /// cascade walker would otherwise fail to find the item).
    ///
    /// Slice 4b follow-up — slice 4b core left this on the
    /// deferred-polish list; this method ships it.
    fn emit_unknown_lint_warnings(&mut self) {
        // Collect (outer_frame, inner_frame) pairs to emit against.
        // `outer_frame` is the surrounding impl block's overrides for
        // an impl-method; empty otherwise. `inner_frame` is the item's
        // own overrides, which become the innermost cascade frame at
        // emission time (so `#[allow(unknown_lint, ...)]` on the same
        // item self-suppresses).
        let mut emissions: Vec<(
            Vec<crate::lints::LintLevelOverride>,
            Vec<crate::lints::LintLevelOverride>,
        )> = Vec::new();
        for item in &self.program.items {
            if let Some(overs) = item_own_lint_overrides(item) {
                if has_unknown_lint(overs) {
                    emissions.push((Vec::new(), overs.to_vec()));
                }
            }
            if let Item::ImplBlock(imp) = item {
                for impl_item in &imp.items {
                    if let ImplItem::Method(f) = impl_item {
                        if has_unknown_lint(&f.lint_overrides) {
                            emissions.push((imp.lint_overrides.clone(), f.lint_overrides.clone()));
                        }
                    }
                }
            }
        }
        // A statement's own attributes, under the levels around it
        // (B-2026-11-13-26), in span order for a stable emission sequence.
        let mut stmt_overrides: Vec<_> = self.program.stmt_lint_overrides.iter().collect();
        stmt_overrides.sort_by_key(|(k, _)| (k.0, k.1));
        for (key, overs) in &stmt_overrides {
            if has_unknown_lint(overs) {
                let outer = enclosing_lint_levels(self.program, &stmt_overrides, key);
                emissions.push((outer, (*overs).clone()));
            }
        }
        // A file's `#![allow(..)]` heads every item's levels
        // (B-2026-11-19-52): an unknown name in it is reported once.
        let mut seen = FxHashSet::default();
        for (outer, inner) in emissions {
            // Push the cascade frames (impl block first, then item /
            // method) so the innermost frame is the item's own
            // overrides and `#[allow(unknown_lint)]` self-suppresses.
            let pushed_outer = !outer.is_empty();
            if pushed_outer {
                self.lint_override_stack.push(outer);
            }
            self.lint_override_stack.push(inner.clone());
            for ov in &inner {
                if crate::lints::lint_by_name(&ov.lint).is_none()
                    && seen.insert((ov.span.offset, ov.lint.clone()))
                {
                    // A name within did-you-mean distance of a
                    // registered lint is a typo of it, and the fix
                    // renames it; a far name keeps the registry advice,
                    // since renaming it would guess the intent (an
                    // `#[allow(removed_lint)]` from older code must keep
                    // building, warning only).
                    let close = crate::lints::close_lint_name(&ov.lint);
                    let (message, fix_it) = match close {
                        Some(candidate) => (
                            format!(
                                "unknown lint name `{}` in lint-level attribute; did you \
                                 mean `{candidate}`?",
                                ov.lint,
                            ),
                            Some(FixIt {
                                span: ov.span,
                                replacement: candidate.to_string(),
                            }),
                        ),
                        None => (
                            format!(
                                "unknown lint name `{}` in lint-level attribute; remove the \
                                 attribute or check the lint registry (`karac lint --list`)",
                                ov.lint,
                            ),
                            None,
                        ),
                    };
                    self.type_lint_warning_with_fix(
                        message,
                        ov.span,
                        TypeErrorKind::UnknownLint,
                        "unknown_lint",
                        fix_it,
                    );
                }
            }
            self.lint_override_stack.pop();
            if pushed_outer {
                self.lint_override_stack.pop();
            }
        }
    }

    /// Lint-level slice 4b polish — emit
    /// `error[E_FORBIDDEN_LINT_ALLOW]` at every inner
    /// `#[allow(NAME)]` whose `NAME` was set forbidden by a CLI
    /// `-F NAME` flag. Walks the same item-level lint-override
    /// surface as `emit_unknown_lint_warnings`: top-level items via
    /// `item_own_lint_overrides`, plus impl-block methods explicitly
    /// (their `lint_overrides` live one level inside the impl).
    ///
    /// The diagnostic is a hard `type_error` (not routed through
    /// the lint cascade), because forbid mode is the CLI author's
    /// load-bearing guarantee: a forbidden lint cannot be silenced
    /// anywhere in the build. Routing it through the cascade would
    /// let `#[allow(forbidden_lint_allow)]` defeat its own purpose
    /// — there is no such lint, and adding one would be a footgun.
    ///
    /// **What this pre-pass does *not* do.** Statement / expression
    /// block / module-level overrides are not walked because those
    /// AST nodes don't carry `lint_overrides` today (the spec's
    /// inner-scope cascade is item-level only at v1). When that
    /// surface grows, this walker grows with it — same shape, more
    /// nodes.
    fn emit_forbidden_lint_allow_errors(&mut self) {
        if self.cli_lint_overrides.forbidden.is_empty() {
            return; // no -F flag set; fast-path skip.
        }
        // Collect (span, lint_name) emissions first, then drain;
        // `type_error` borrows `&mut self` so we can't hold a
        // borrow of `self.program.items` across the call.
        let mut emissions: Vec<(Span, String)> = Vec::new();
        for item in &self.program.items {
            if let Some(overs) = item_own_lint_overrides(item) {
                collect_forbidden_allows(overs, &self.cli_lint_overrides, &mut emissions);
            }
            if let Item::ImplBlock(imp) = item {
                for impl_item in &imp.items {
                    if let ImplItem::Method(f) = impl_item {
                        collect_forbidden_allows(
                            &f.lint_overrides,
                            &self.cli_lint_overrides,
                            &mut emissions,
                        );
                    }
                }
            }
        }
        // A file's `#![allow(..)]` stands at the head of every item's levels
        // (B-2026-11-19-52): one attribute, one error.
        let mut seen = FxHashSet::default();
        emissions.retain(|(span, lint)| seen.insert((span.offset, lint.clone())));
        for (span, lint_name) in emissions {
            let message = format!(
                "error[E_FORBIDDEN_LINT_ALLOW]: lint `{lint_name}` was set to `forbid` \
                 on the command line (`-F {lint_name}`); inner `#[allow({lint_name})]` is \
                 rejected — forbid mode disallows any source-level suppression of the lint",
            );
            self.type_error(message, span, TypeErrorKind::ForbiddenLintAllow);
        }
    }

    /// Lint-level slice 5 — reject `#[expect(unfulfilled_lint_expectation)]`
    /// at typecheck pre-pass time with `error[E_EXPECT_ON_UNFULFILLED]`.
    /// The cycle would be inert: an `#[expect(unfulfilled_lint_expectation)]`
    /// scope would silence its own unfulfilled warning, which is
    /// itself the firing event that fulfils the expect, so the
    /// expectation is fulfilled silently — the user gets no signal
    /// either way. Spec rejects the form outright.
    ///
    /// Walks the same item-level surface as
    /// `emit_forbidden_lint_allow_errors` (top-level items via
    /// `item_own_lint_overrides` plus impl-block methods
    /// explicitly). Emitted via `type_error` (not the cascade) so
    /// the rejection cannot itself be suppressed.
    fn emit_expect_on_unfulfilled_errors(&mut self) {
        // Collect (span, lint_name) pairs first, then drain;
        // `type_error` borrows `&mut self` so we can't hold a
        // borrow of `self.program.items` across the call.
        let mut emissions: Vec<Span> = Vec::new();
        for item in &self.program.items {
            if let Some(overs) = item_own_lint_overrides(item) {
                collect_expect_on_unfulfilled(overs, &mut emissions);
            }
            if let Item::ImplBlock(imp) = item {
                for impl_item in &imp.items {
                    if let ImplItem::Method(f) = impl_item {
                        collect_expect_on_unfulfilled(&f.lint_overrides, &mut emissions);
                    }
                }
            }
        }
        // A statement's own `#[expect(unfulfilled_lint_expectation)]` too
        // (B-2026-11-13-26).
        let mut stmt_overrides: Vec<_> = self.program.stmt_lint_overrides.iter().collect();
        stmt_overrides.sort_by_key(|(k, _)| (k.0, k.1));
        for (_, overs) in stmt_overrides {
            collect_expect_on_unfulfilled(overs, &mut emissions);
        }
        let mut seen = FxHashSet::default();
        emissions.retain(|span| seen.insert(span.offset));
        for span in emissions {
            let message = String::from(
                "error[E_EXPECT_ON_UNFULFILLED]: `#[expect(unfulfilled_lint_expectation)]` \
                 is rejected — the form would be circular (an unfulfilled `#[expect]` \
                 fires this very lint, which the outer `#[expect]` would silence, \
                 fulfilling itself, so the user gets no signal either way)",
            );
            self.type_error_with_help(
                message,
                span,
                TypeErrorKind::ExpectOnUnfulfilled,
                "remove `unfulfilled_lint_expectation` from the `#[expect(...)]`; an \
                 unfulfilled `#[expect]` is reported on its own"
                    .to_string(),
            );
        }
    }

    /// Lint-level slice 5 — end-of-typecheck sweep. Walks every
    /// item's `lint_overrides` (and impl-block methods' overrides)
    /// and emits `unfulfilled_lint_expectation` for every `Expect`
    /// override whose `(span.offset, lint_name)` key is absent from
    /// `fulfilled_expectations`. Fulfilment is populated by
    /// [`Self::type_lint_warning`]'s `Expect` arm as a side effect
    /// of normal lint emission; an `Expect` override whose key is
    /// still absent at end-of-typecheck means the named lint never
    /// fired in the attributed scope.
    ///
    /// The emission routes through `type_lint_warning` so the
    /// `unfulfilled_lint_expectation` lint participates in the
    /// normal cascade — `#[allow(unfulfilled_lint_expectation)]`
    /// suppresses, `#[deny(...)]` promotes. The originating item's
    /// own `lint_overrides` are pushed as the innermost cascade
    /// frame before emission so a same-item `#[allow]` suppresses.
    /// Same shape as `emit_unknown_lint_warnings`.
    ///
    /// **Note.** `#[expect(unfulfilled_lint_expectation)]` is
    /// already rejected by the slice-5 pre-pass
    /// `emit_expect_on_unfulfilled_errors`, so no risk of recursion
    /// at this site.
    fn emit_unfulfilled_lint_expectations(&mut self) {
        // Collect (outer impl-block frame, inner item frame, span, lint_name)
        // pairs so the per-emission cascade walks the same shape as
        // `emit_unknown_lint_warnings`.
        let mut emissions: Vec<(
            Vec<crate::lints::LintLevelOverride>,
            Vec<crate::lints::LintLevelOverride>,
            Span,
            String,
        )> = Vec::new();
        for item in &self.program.items {
            if let Some(overs) = item_own_lint_overrides(item) {
                collect_unfulfilled_expects(
                    overs,
                    &self.fulfilled_expectations,
                    Vec::new(),
                    overs.to_vec(),
                    &mut emissions,
                );
            }
            if let Item::ImplBlock(imp) = item {
                for impl_item in &imp.items {
                    if let ImplItem::Method(f) = impl_item {
                        collect_unfulfilled_expects(
                            &f.lint_overrides,
                            &self.fulfilled_expectations,
                            imp.lint_overrides.clone(),
                            f.lint_overrides.clone(),
                            &mut emissions,
                        );
                    }
                }
            }
        }
        // Statement-position `#[expect(...)]` (B-2026-08-21-12). The overrides
        // live beside the tree rather than on `Stmt`, so the item walk above
        // cannot see them, and without this an unfulfilled statement-level
        // expectation would be silently accepted — the one outcome `#[expect]`
        // exists to rule out. Iterated in span order so the emission sequence
        // is deterministic; `FxHashMap` is not.
        let mut stmt_overrides: Vec<_> = self.program.stmt_lint_overrides.iter().collect();
        stmt_overrides.sort_by_key(|(k, _)| (k.0, k.1));
        for (key, overs) in &stmt_overrides {
            // The levels around the statement, outermost first, so an
            // `#[allow(unfulfilled_lint_expectation)]` on its function (or an
            // enclosing statement) covers it, as it covers an item-level
            // `#[expect]` (B-2026-11-05-17).
            let outer = enclosing_lint_levels(self.program, &stmt_overrides, key);
            collect_unfulfilled_expects(
                overs,
                &self.fulfilled_expectations,
                outer,
                (*overs).clone(),
                &mut emissions,
            );
        }
        // A file's `#![expect(..)]` heads every item's levels
        // (B-2026-11-19-52): it is one expectation, reported once.
        let mut seen = FxHashSet::default();
        emissions.retain(|(_, _, span, lint)| seen.insert((span.offset, lint.clone())));
        for (outer, inner, span, lint_name) in emissions {
            let pushed_outer = !outer.is_empty();
            if pushed_outer {
                self.lint_override_stack.push(outer);
            }
            self.lint_override_stack.push(inner);
            let message = format!(
                "the lint `{lint_name}` did not fire \
                 anywhere in the scope of this `#[expect({lint_name})]` — either the lint \
                 has been fixed (remove the attribute) or the attribute was attached to the \
                 wrong scope",
            );
            self.type_lint_warning(
                message,
                span,
                TypeErrorKind::UnfulfilledLintExpectation,
                "unfulfilled_lint_expectation",
            );
            self.lint_override_stack.pop();
            if pushed_outer {
                self.lint_override_stack.pop();
            }
        }
    }

    /// `#[non_exhaustive]` slice 6 — walk every top-level `EnumDef`
    /// and emit the `missing_non_exhaustive` lint on a stdlib `pub
    /// enum` whose name ends in `Error` and which lacks the attribute.
    /// The lint is `Deny`-by-default in the registry, so the typical
    /// firing surfaces as an error; cross-package consumers' `match`
    /// arms can't include a wildcard against a non-`#[non_exhaustive]`
    /// stdlib error enum because the strict exhaustiveness rule would
    /// flag the wildcard arm as unreachable — so adding a new variant
    /// later is a source break, exactly what the lint prevents.
    ///
    /// Same shape as `emit_unknown_lint_warnings`: push the enum's
    /// own `lint_overrides` frame so the cascade walker sees
    /// `#[allow(missing_non_exhaustive)]` on the enum as the
    /// innermost matching override and self-suppresses.
    ///
    /// User code (`!stdlib_origin`) is silent by construction — the
    /// rule does not examine user enums at all, matching the spec's
    /// *"deny-by-default for stdlib crates and allow for user code"*
    /// surface without needing a build-wide CLI default (which lands
    /// in slice 4b polish).
    /// The dispatch type segment the backends will find a RESOLVED impl's
    /// methods under: its qualified name when its `(head, method)` group
    /// collides, else `fallback` (the bare target name).
    ///
    /// The conversion side-tables (`question_conversions`, `into_conversions`,
    /// `try_into_conversions`) record this rather than the target name, and the
    /// difference is the whole of B-2026-08-27-1. Resolution here already picks
    /// the right impl — `find_from_impl` matches the source type against the
    /// `from` method's first parameter — but storing only the TARGET threw that
    /// away, leaving each backend to re-derive a callee from a name two impls
    /// share. Recording the resolved impl's own segment means the choice made
    /// here is the choice both backends execute, so they cannot disagree.
    pub(super) fn resolved_impl_dispatch_segment(
        &self,
        target_span: Option<crate::token::Span>,
        fallback: &str,
    ) -> String {
        target_span
            .and_then(|sp| {
                self.impl_dispatch_names
                    .get(&SpanKey::from_span(&sp))
                    .cloned()
            })
            .unwrap_or_else(|| fallback.to_string())
    }

    /// Refuse a program whose impls collide on a `Head.method` symbol that the
    /// dispatch-name machinery cannot qualify apart (B-2026-08-18-13).
    ///
    /// `impl_dispatch::render_impl_target` declines a target carrying a CONST
    /// argument, and `collect_impl_dispatch_names` deliberately leaves a group
    /// with any declining member unqualified — half-qualifying it would be
    /// worse. The consequence, unreported until now, is that such a group
    /// collapses onto a single symbol and each backend answers every receiver
    /// with a different member of it.
    ///
    /// B-2026-08-27-1 widened this to the TRAIT-argument axis on the same
    /// terms. `impl From[Array[i64, 3]] for T` and `impl From[Array[i64, 5]]
    /// for T` have identical targets and const-carrying trait args, so neither
    /// axis can name them apart — measured before this widened: an
    /// `Array[i64, 3]` value silently converted through the `Array[i64, 5]`
    /// impl. The message below therefore speaks of the impls, not of their
    /// targets specifically, since either half can be the unrenderable one.
    ///
    /// One error per member, so both offending impls are pointed at rather
    /// than only whichever happens to be second.
    fn reject_unqualifiable_impl_collisions(&mut self) {
        for (span, head, method) in
            crate::impl_dispatch::unqualifiable_collision_groups(self.program)
        {
            self.type_error(
                format!(
                    "error[E_IMPL_TARGET_NOT_DISTINGUISHABLE]: two or more \
                     `impl` blocks define '{method}' for '{head}', and they \
                     cannot be told apart at dispatch because a const \
                     argument (a size or shape) appears in the impl target or \
                     in the implemented trait's arguments. All of them would \
                     compile to one `{head}.{method}`, and the interpreter and \
                     the compiled backends would each answer every call with a \
                     different one. Give the methods distinct names, or move \
                     them onto a wrapper type per instantiation"
                ),
                span,
                TypeErrorKind::TypeMismatch,
            );
        }
    }

    fn emit_missing_non_exhaustive_warnings(&mut self) {
        let mut emissions: Vec<(Vec<crate::lints::LintLevelOverride>, Span, String)> = Vec::new();
        for item in &self.program.items {
            if let Item::EnumDef(e) = item {
                if e.stdlib_origin && e.is_pub && e.name.ends_with("Error") && !e.is_non_exhaustive
                {
                    emissions.push((e.lint_overrides.clone(), e.span, e.name.clone()));
                }
            }
        }
        for (frame, span, name) in emissions {
            self.lint_override_stack.push(frame);
            let message = format!(
                "error[E_MISSING_NON_EXHAUSTIVE]: stdlib `pub enum {name}` lacks \
                 `#[non_exhaustive]`; add the attribute so future variants can be added \
                 without breaking cross-package `match` arms (see design.md \
                 § `#[non_exhaustive]` for Evolvable Public Types)",
            );
            self.type_lint_warning(
                message,
                span,
                TypeErrorKind::MissingNonExhaustive,
                "missing_non_exhaustive",
            );
            self.lint_override_stack.pop();
        }
    }

    /// Drop every diagnostic from index `second` on that exactly repeats one
    /// in `first..second` (same span, same message). For a statement that
    /// walks one subexpression twice, so a fault inside it is not reported
    /// once per walk.
    pub(super) fn drop_repeated_errors(&mut self, first: usize, second: usize) {
        if second >= self.errors.len() || first >= second {
            return;
        }
        let tail = self.errors.split_off(second);
        for e in tail {
            let repeat = self.errors[first..second]
                .iter()
                .any(|p| p.span == e.span && p.message == e.message);
            if !repeat {
                self.errors.push(e);
            }
        }
    }

    /// E0211: a condition that is not a `bool`, with the test its type
    /// usually means as help. Which test is meant is the author's call, so
    /// it is not applied.
    pub(super) fn condition_not_bool(&mut self, what: &str, cond_ty: &Type, span: Span) {
        let mut t = cond_ty;
        while let Type::Ref(inner) | Type::MutRef(inner) = t {
            t = inner;
        }
        let help = match t {
            Type::Int(_) | Type::UInt(_) => {
                "compare the integer with a value, such as `n != 0`: an integer is not a truth value"
            }
            Type::Float(_) => "compare the float with a value, such as `x > 0.0`",
            Type::Str => "test the string with `!s.is_empty()`, or compare it with `==`",
            Type::Named { name, .. } if name == "Option" => {
                "test it with `.is_some()`, or bind its value with `if let Some(v) = ...`"
            }
            Type::Named { name, .. } if name == "Result" => {
                "test it with `.is_ok()`, or bind its value with `if let Ok(v) = ...`"
            }
            Type::Named { name, .. }
                if matches!(
                    name.as_str(),
                    "Vec" | "Map" | "Set" | "SortedMap" | "SortedSet" | "Deque"
                ) =>
            {
                "test it with `!xs.is_empty()`"
            }
            _ => "compare the value with `==`, or `match` on it",
        };
        self.type_error_with_help(
            format!(
                "{what} must be 'bool', found '{}'",
                types::type_display(cond_ty)
            ),
            span,
            TypeErrorKind::ConditionNotBool,
            help.to_string(),
        );
    }

    /// [`Self::type_error`] with the edit that resolves it as help, when the
    /// site can name the edit but not apply it.
    pub(super) fn type_error_with_help(
        &mut self,
        message: String,
        span: Span,
        kind: TypeErrorKind,
        help: String,
    ) {
        self.type_error(message, span, kind);
        if let Some(last) = self.errors.last_mut() {
            last.help = Some(help);
        }
    }

    pub(super) fn type_error(&mut self, message: String, span: Span, kind: TypeErrorKind) {
        let class = class_for_type_error_kind(&kind);
        self.errors.push(TypeError {
            message,
            span,
            kind,
            lint_name: None,
            fix_it: None,
            class,
            expected: None,
            got: None,
            help: None,
        });
    }

    /// `type_error` with typed `expected` / `got` fields populated
    /// from the actual `Type` values at the diagnostic site. Use for
    /// TypeMismatch-family diagnostics where the JSON consumer can
    /// usefully filter by the type shapes involved (e.g., "all
    /// places we tried to assign String to i32"). Routes through
    /// `type_display` so the wire form matches the prose message.
    /// Line 619 slice 4.
    pub(super) fn type_error_with_types(
        &mut self,
        message: String,
        span: Span,
        kind: TypeErrorKind,
        expected: &types::Type,
        got: &types::Type,
    ) {
        let class = class_for_type_error_kind(&kind);
        self.errors.push(TypeError {
            message,
            span,
            kind,
            lint_name: None,
            fix_it: None,
            class,
            expected: Some(types::type_display(expected)),
            got: Some(types::type_display(got)),
            help: None,
        });
    }

    /// `type_error` with an attached machine-applicable [`FixIt`].
    /// `#[non_exhaustive]` slice 7 introduces this helper for the
    /// cross-package pattern and match diagnostics, which can derive
    /// a precise insertion edit from the offending pattern/match
    /// span. The fix-it is structurally captured on the `TypeError`
    /// and surfaced into JSON output via `src/cli.rs` so
    /// IDE / formatter consumers can apply it directly.
    /// B-2026-11-03-24: a type mismatch's fix that appends a method call
    /// (`.to_string()`, `.clone()`, `.to_vec()`) at the end of the
    /// mismatched value is only right when the expression there binds at
    /// least as tightly as a postfix `.`. For a looser one (`*r`, `a + b`,
    /// `x as T`) it becomes two edits that parenthesize the expression
    /// first: `(*r).to_string()`. Only a mismatch qualifies: its span is the
    /// value the fix converts, where an operator error's span is the whole
    /// operation and its fix converts one operand (`Some(6) != m.get(1)`).
    fn parenthesize_suffix_fixes(&mut self) {
        for e in self.errors.iter_mut().chain(self.warnings.iter_mut()) {
            let Some(fix) = &e.fix_it else { continue };
            let end = e.span.offset + e.span.length;
            if !matches!(e.kind, TypeErrorKind::TypeMismatch)
                || fix.span.length != 0
                || fix.span.offset != end
                || !fix.replacement.starts_with('.')
                || !self.loose_expr_spans.contains(&SpanKey::from_span(&e.span))
            {
                continue;
            }
            let edits = vec![
                crate::resolver::TextEdit {
                    offset: e.span.offset,
                    length: 0,
                    replacement: "(".to_string(),
                },
                crate::resolver::TextEdit {
                    offset: end,
                    length: 0,
                    replacement: format!("){}", fix.replacement),
                },
            ];
            self.error_fix_diffs
                .insert(SpanKey::from_span(&e.span), edits);
            e.fix_it = None;
        }
    }

    /// For a `x.as_str()` passed where a `ref String` is wanted, with `x` a
    /// `String`: the edit that deletes `.as_str()`, so the call borrows `x`
    /// (B-2026-11-03-28). None for any other shape, including an owned
    /// `String` wanted, where dropping it would move `x`.
    fn drop_as_str_fix(&self, expected: &Type, span: Span) -> Option<FixIt> {
        if !matches!(expected, Type::Ref(_)) {
            return None;
        }
        let object = self.as_str_calls.get(&SpanKey::from_span(&span))?;
        let receiver = self.expr_types.get(&SpanKey::from_span(object))?;
        let receiver = inference::resolve_type_var_top(receiver, &self.env.substitutions);
        let owned = match &receiver {
            Type::Ref(t) | Type::MutRef(t) => t.as_ref(),
            t => t,
        };
        if *owned != Type::Str {
            return None;
        }
        let start = object.offset + object.length;
        Some(FixIt {
            span: Span {
                line: object.line,
                column: object.column,
                offset: start,
                length: span.offset + span.length - start,
            },
            replacement: String::new(),
        })
    }

    /// `ref x` where a `Str` is wanted outside a call argument, with `x` a
    /// `String`: the edits that write `x.as_str()` in its place. A `ref
    /// String` is a `Str` only as a call argument (design.md § Strings,
    /// B-2026-11-13-74). None for an operand that binds looser than `.`.
    pub(super) fn ref_string_as_str_edits(
        &self,
        found: &Type,
        span: Span,
    ) -> Option<Vec<crate::resolver::TextEdit>> {
        let found = inference::resolve_type_var_top(found, &self.env.substitutions);
        let Type::Ref(inner) = &found else {
            return None;
        };
        if inference::resolve_type_var_top(inner, &self.env.substitutions) != Type::Str {
            return None;
        }
        let operand = *self.ref_operand_spans.get(&SpanKey::from_span(&span))?;
        if self
            .loose_expr_spans
            .contains(&SpanKey::from_span(&operand))
        {
            return None;
        }
        Some(vec![
            crate::resolver::TextEdit {
                offset: span.offset,
                length: operand.offset.checked_sub(span.offset)?,
                replacement: String::new(),
            },
            crate::resolver::TextEdit {
                offset: operand.offset + operand.length,
                length: 0,
                replacement: ".as_str()".to_string(),
            },
        ])
    }

    /// A tuple literal at `span` checked against a tuple type whose `Str`
    /// slots it fills with `ref x` over a `String`: the edits that write each
    /// such element `x.as_str()` (B-2026-11-15-13). None when any mismatched
    /// slot is something else.
    /// Is `found` a `MutexGuard[T]` (or a borrow of one) where `expected`
    /// is `T`, or a borrow of `T`?
    pub(super) fn guard_value_fits(&self, expected: &Type, found: &Type) -> bool {
        let peel = |t: &Type| -> Type {
            match inference::resolve_type_var_top(t, &self.env.substitutions) {
                Type::Ref(inner) | Type::MutRef(inner) => (*inner).clone(),
                other => other,
            }
        };
        let Type::Named { name, args } = peel(found) else {
            return false;
        };
        if name != "MutexGuard" || args.len() != 1 || types_compatible(expected, found) {
            return false;
        }
        let want = peel(expected);
        !matches!(want, Type::Error | Type::TypeVar(_)) && types_compatible(&want, &args[0])
    }

    fn tuple_ref_string_edits(
        &self,
        expected: &Type,
        found: &Type,
        span: Span,
    ) -> Option<Vec<crate::resolver::TextEdit>> {
        let want = inference::resolve_type_var_top(expected, &self.env.substitutions);
        let got = inference::resolve_type_var_top(found, &self.env.substitutions);
        let (Type::Tuple(want), Type::Tuple(got)) = (&want, &got) else {
            return None;
        };
        let (_, elems) = self.tuple_literal_spans.get(&SpanKey::from_span(&span))?;
        if want.len() != got.len() || want.len() != elems.len() {
            return None;
        }
        let mut edits = Vec::new();
        for ((w, g), at) in want.iter().zip(got).zip(elems) {
            let w = inference::resolve_type_var_top(w, &self.env.substitutions);
            let g = inference::resolve_type_var_top(g, &self.env.substitutions);
            // A string literal takes a `Str` slot once the rest match
            // (`retype_literal`).
            let literal = g == Type::Str
                && self
                    .string_literal_spans
                    .contains_key(&SpanKey::from_span(at));
            if literal || types_compatible(&w, &g) {
                continue;
            }
            if !exprs::is_str_view(&w) {
                return None;
            }
            edits.extend(self.ref_string_as_str_edits(&g, *at)?);
        }
        (!edits.is_empty()).then_some(edits)
    }

    /// The branches of an `if` or `match` that do not join because some are
    /// `ref x` over a `String` and the rest are `Str` views or string
    /// literals: the edits that write each `ref x` as `x.as_str()`, after
    /// which the literals join the views as `Str` (design.md §8,
    /// B-2026-11-13-74).
    pub(super) fn ref_string_branch_edits(
        &self,
        branches: &[(&Expr, &Type)],
    ) -> Option<Vec<crate::resolver::TextEdit>> {
        fn tail(e: &Expr) -> &Expr {
            match &e.kind {
                ExprKind::Block(b) => b.final_expr.as_deref().map_or(e, tail),
                _ => e,
            }
        }
        // A bare place is written `.as_str()` only beside a `Str` view: among
        // string literals alone, which are `String`s by default, the owned
        // arms win and the borrowed one is cloned (core semantics §3.7).
        let beside_view = branches.iter().any(|(_, t)| {
            exprs::is_str_view(&inference::resolve_type_var_top(t, &self.env.substitutions))
        });
        let mut edits = Vec::new();
        for (e, t) in branches {
            let t = inference::resolve_type_var_top(t, &self.env.substitutions);
            if matches!(t, Type::Never | Type::Error) || exprs::is_str_view(&t) {
                continue;
            }
            let e = tail(e);
            if t == Type::Str && matches!(e.kind, ExprKind::StringLit(_)) {
                continue;
            }
            if let Some(more) = self.ref_string_as_str_edits(&t, e.span) {
                edits.extend(more);
                continue;
            }
            // A `ref String` place written bare (`None => p` with `p` a
            // `for` element over `phrases.iter()`, Rust's `&String` that
            // coerces to `&str`): `p.as_str()` views it as a `Str` (kata
            // 1181, B-2026-11-17-69).
            let is_ref_string = matches!(&t, Type::Ref(inner)
                if inference::resolve_type_var_top(inner, &self.env.substitutions) == Type::Str);
            let binds_tight = matches!(
                e.kind,
                ExprKind::Identifier(_)
                    | ExprKind::FieldAccess { .. }
                    | ExprKind::Index { .. }
                    | ExprKind::Call { .. }
                    | ExprKind::MethodCall { .. }
            );
            if !(is_ref_string && binds_tight && beside_view) {
                return None;
            }
            edits.push(crate::resolver::TextEdit {
                offset: e.span.offset + e.span.length,
                length: 0,
                replacement: ".as_str()".to_string(),
            });
        }
        (!edits.is_empty()).then_some(edits)
    }

    pub(super) fn type_error_with_fix_it(
        &mut self,
        message: String,
        span: Span,
        kind: TypeErrorKind,
        fix_it: FixIt,
    ) {
        let class = class_for_type_error_kind(&kind);
        self.errors.push(TypeError {
            message,
            span,
            kind,
            lint_name: None,
            fix_it: Some(fix_it),
            class,
            expected: None,
            got: None,
            help: None,
        });
    }

    /// Emit `E_PANICKING_ALLOC_REJECTED` for a panicking, heap-allocating site
    /// under `panic_on_alloc_failure = false` (phase-8-stdlib-floor item 4).
    /// `subject` names the operation (`"Vec.push"`, `"`[...]` Vec literal"`);
    /// `companion` is the `try_*` form to suggest, or `None` for a site with no
    /// fallible companion (literals / f-strings / `String` concatenation), which
    /// get a restructure hint. Deduplicated by span so re-inference doesn't
    /// double-report. No-op in the default (`true`) mode — the early caller-side
    /// gate keeps this off the hot path, but the guard here is the source of
    /// truth.
    pub(super) fn reject_panicking_alloc(
        &mut self,
        span: &Span,
        subject: &str,
        companion: Option<&str>,
    ) {
        if self.profile_config.panics_on_alloc_failure() {
            return;
        }
        if !self.alloc_rejected_spans.insert(SpanKey::from_span(span)) {
            return;
        }
        let message = match companion {
            Some(c) => format!(
                "{subject} may panic on allocation failure; use `{c}` instead under \
                 `panic_on_alloc_failure = false`"
            ),
            None => format!(
                "{subject} may panic on allocation failure; build it explicitly with the `try_*` \
                 collection methods under `panic_on_alloc_failure = false`"
            ),
        };
        self.type_error(message, *span, TypeErrorKind::PanickingAllocRejected);
    }

    /// Render a `ConstEvalError` from the const-expression evaluator
    /// (slice 2) as a focused `type_error` diagnostic. Reuses
    /// `TypeErrorKind::TypeMismatch` as the kind for surface-level
    /// const-eval errors — a dedicated kind isn't introduced at slice 2;
    /// future work may split if downstream consumers (`karac explain`)
    /// need to distinguish const-eval failures from other type errors.
    pub(crate) fn emit_const_eval_error(&mut self, err: ConstEvalError) {
        use ConstEvalError::*;
        // A constant shift amount out of range was already reported where
        // the operator was typed (B-2026-11-16-323); one finding, once.
        if let Overflow {
            op: BinOp::Shl | BinOp::Shr,
            span,
            ..
        } = &err
        {
            if self
                .errors
                .iter()
                .any(|e| e.span == *span && e.message.starts_with("this shift amount is"))
            {
                return;
            }
        }
        let (msg, span) = match err {
            NonConstShape(s) => (
                "expression is not a valid const expression \
                 (no function calls, closures, method calls, or runtime-only shapes)"
                    .to_string(),
                s,
            ),
            Overflow { op, lhs, rhs, span } => (
                format!(
                    "const expression overflow: {} {} {} overflows {}",
                    format_const_value(&lhs),
                    binop_glyph(&op),
                    format_const_value(&rhs),
                    type_display(&const_value_type(&lhs))
                ),
                span,
            ),
            UnaryOverflow { op, operand, span } => (
                format!(
                    "const expression overflow: {}{} overflows {}",
                    unaryop_glyph(&op),
                    format_const_value(&operand),
                    type_display(&const_value_type(&operand))
                ),
                span,
            ),
            DivByZero { span } => ("const expression: division by zero".to_string(), span),
            OutOfRange {
                value,
                target_ty,
                span,
            } => (
                format!(
                    "const expression: literal {} does not fit in {}",
                    value,
                    type_display(&target_ty)
                ),
                span,
            ),
            TypeMismatch {
                expected,
                found,
                span,
            } => (
                format!(
                    "const expression type mismatch: expected {}, found {}",
                    type_display(&expected),
                    type_display(&found)
                ),
                span,
            ),
            UndefinedConst { name, span } => (
                format!("const expression: '{}' is not a known const", name),
                span,
            ),
            ArithOnNonInt { ty, op, span } => (
                format!(
                    "arithmetic operator '{}' is not supported on {} \
                     (only integer types)",
                    binop_glyph(&op),
                    type_display(&ty)
                ),
                span,
            ),
            LogicalOnNonBool { ty, op, span } => (
                format!(
                    "logical operator '{}' is not supported on {} (only bool)",
                    binop_glyph(&op),
                    type_display(&ty)
                ),
                span,
            ),
            CompareIncomparable {
                lhs_ty,
                rhs_ty,
                span,
            } => (
                format!(
                    "cannot compare {} with {} in const expression \
                     — both sides must have the same type",
                    type_display(&lhs_ty),
                    type_display(&rhs_ty)
                ),
                span,
            ),
            CyclicConstDef { chain, span } => (
                format!(
                    "const expression: cyclic const definition ({})",
                    chain.join(" -> ")
                ),
                span,
            ),
        };
        self.type_error(msg, span, TypeErrorKind::TypeMismatch);
    }

    /// Push a structured warning carrying the registered lint name so
    /// downstream JSON consumers can route by lint (slice 7 of the
    /// lint-level entry). All typechecker warnings flow through this
    /// helper — bare lint-less warnings are rejected by the spec
    /// ("every warning emitted by the compiler must record the lint
    /// name in the structured diagnostic"). Caller names a lint that
    /// exists in `crate::lints::STARTER_LINTS`; an unknown name routes
    /// through the cascade (slice 4b) with the default `Warn` level.
    ///
    /// **Slice 4b cascade integration.** Consults
    /// [`Self::effective_lint_level`] before deciding where to route
    /// the entry: `Allow` → suppressed silently; `Warn` / `Expect` →
    /// pushed to `warnings`; `Deny` → pushed to `errors` (the message
    /// is reused unchanged — the cascade only changes the severity).
    pub(super) fn type_lint_warning(
        &mut self,
        message: String,
        span: Span,
        kind: TypeErrorKind,
        lint_name: &'static str,
    ) {
        self.type_lint_warning_with_fix(message, span, kind, lint_name, None)
    }

    /// [`Self::type_lint_warning`] carrying a machine-applicable edit
    /// (B-2026-08-21-14).
    ///
    /// A lint's fix is optional-but-safe by construction — the code already
    /// compiles and is already correct — which is exactly what `karac fix` is
    /// for, and `cmd_fix` has read the WARNING fix-it channel since
    /// B-2026-08-03-9. The channel had no producer on this path only because
    /// this constructor hardcoded `fix_it: None`.
    pub(super) fn type_lint_warning_with_fix(
        &mut self,
        message: String,
        span: Span,
        kind: TypeErrorKind,
        lint_name: &'static str,
        fix_it: Option<FixIt>,
    ) {
        self.type_lint_warning_full(message, span, kind, lint_name, fix_it, None)
    }

    /// [`Self::type_lint_warning`] carrying help text: the edit the lint
    /// asks for when it cannot apply it itself.
    pub(super) fn type_lint_warning_with_help(
        &mut self,
        message: String,
        span: Span,
        kind: TypeErrorKind,
        lint_name: &'static str,
        help: String,
    ) {
        self.type_lint_warning_full(message, span, kind, lint_name, None, Some(help))
    }

    pub(super) fn type_lint_warning_full(
        &mut self,
        message: String,
        span: Span,
        kind: TypeErrorKind,
        lint_name: &'static str,
        fix_it: Option<FixIt>,
        help: Option<String>,
    ) {
        use crate::lints::LintLevel;
        let level = self.effective_lint_level(lint_name);
        let mut message = message;
        if crate::lints::CORE_RULE_LINTS.contains(&lint_name) {
            message.push_str(&self.core_rule_allow_note(&[lint_name]));
        }
        // Lint entries default to `LintWarning` regardless of the
        // underlying kind so the JSON consumer can distinguish lint-
        // surfaced diagnostics from hard rules without parsing the
        // message body. The specific lint (`lint_name`) is already
        // carried on the entry.
        let entry = TypeError {
            message,
            span,
            kind,
            lint_name: Some(lint_name.to_string()),
            fix_it,
            class: Some(crate::diagnostic_class::DiagnosticClass::LintWarning),
            expected: None,
            got: None,
            help,
        };
        match level {
            LintLevel::Allow => {
                // Suppressed by an `#[allow(...)]` in the enclosing
                // scope chain (or by CLI `-A NAME` once that lands).
            }
            LintLevel::Warn => {
                self.warnings.push(entry);
            }
            LintLevel::Expect => {
                // Slice 5 — record the fulfilled expectation. The
                // cascade returned `Expect`, so the innermost
                // matching override is necessarily an `Expect` one;
                // mark it fulfilled so the end-of-typecheck sweep in
                // `emit_unfulfilled_lint_expectations` doesn't flag
                // it. Outer matching overrides (if any) are
                // shadowed by the innermost match and stay
                // unfulfilled — the user gets a signal that they're
                // redundant. Per design.md § Lint Level Attributes:
                // *"`#[expect(NAME)]` on a fn that triggers the lint
                // is silent"* — the firing is acknowledged not
                // surfaced.
                let key = self
                    .find_innermost_matching_override(lint_name)
                    .map(|ov| (ov.span.offset, lint_name.to_string()));
                if let Some(key) = key {
                    self.fulfilled_expectations.insert(key);
                }
            }
            LintLevel::Deny => {
                self.errors.push(entry);
            }
        }
    }

    /// Walk the `lint_override_stack` innermost-first looking for a
    /// matching override on `lint_name`. Returns the override's level
    /// when found, falling through to CLI build-wide defaults
    /// ([`Self::cli_lint_overrides`] — `-A NAME` / `-W NAME` /
    /// `-D NAME` / `-F NAME` / `-D warnings`), then to the lint's
    /// registered default (`Warn` when the name is unknown to the
    /// registry — matching the design.md "Naming" rule of
    /// "unknown lint names continue to compile"). Slice 4b cascade
    /// reader; slice 4b polish wired the CLI fall-through.
    /// v2 core: a core rule is not a lint, so an `#[allow]` / `#[warn]` /
    /// `#[expect]` written for one of `lints` when it was a lint no longer
    /// changes anything. Returns a sentence saying so (to append to the
    /// error), so the attribute can be deleted; empty when there is none.
    pub(super) fn core_rule_allow_note(&self, lints: &[&str]) -> String {
        if !self.cli_lint_overrides.strict_core {
            return String::new();
        }
        for lint in lints {
            if let Some(ov) = self.find_innermost_matching_override(lint) {
                if ov.level != crate::lints::LintLevel::Deny {
                    return format!(
                        ". The `#[{}({lint})]` here has no effect any more: a core rule \
                         cannot be allowed",
                        ov.level.as_attr_name()
                    );
                }
            }
        }
        String::new()
    }

    pub(super) fn effective_lint_level(&self, lint_name: &str) -> crate::lints::LintLevel {
        if self.cli_lint_overrides.strict_core && crate::lints::CORE_RULE_LINTS.contains(&lint_name)
        {
            return crate::lints::LintLevel::Deny;
        }
        for frame in self.lint_override_stack.iter().rev() {
            for ov in frame.iter().rev() {
                if ov.lint == lint_name {
                    return ov.level;
                }
            }
        }
        let registry_default = crate::lints::lint_by_name(lint_name)
            .map(|info| info.default_level)
            .unwrap_or(crate::lints::LintLevel::Warn);
        self.cli_lint_overrides
            .level_for(lint_name, registry_default)
            .unwrap_or(registry_default)
    }

    /// Walk the `lint_override_stack` innermost-first looking for an
    /// override matching `lint_name` (any level). Slice 5 uses this
    /// from the `Expect` arm of `type_lint_warning` to locate the
    /// specific source `#[expect(...)]` whose expectation just got
    /// fulfilled — keyed by `(span.offset, lint_name)` for the
    /// end-of-typecheck unfulfilled sweep.
    pub(super) fn find_innermost_matching_override(
        &self,
        lint_name: &str,
    ) -> Option<&crate::lints::LintLevelOverride> {
        for frame in self.lint_override_stack.iter().rev() {
            for ov in frame.iter().rev() {
                if ov.lint == lint_name {
                    return Some(ov);
                }
            }
        }
        None
    }

    /// `#[deprecated]` slice 4 — at a reference site, check whether
    /// the resolved name is a deprecated symbol and emit the
    /// `deprecated` lint warning through `type_lint_warning` if so.
    /// Routes via the slice-4b cascade so `#[allow(deprecated)]` on
    /// the enclosing scope suppresses, `#[deny(deprecated)]` promotes
    /// to error, etc.
    ///
    /// The resolver's symbol table (extended by slice 3b) carries a
    /// `Deprecation` payload keyed by `SymbolId`; the resolver's
    /// resolution map (`SpanKey → SymbolId`) connects the reference's
    /// span to its target. When the reference's span is not in the
    /// resolutions map (e.g., the typechecker resolved the name via
    /// its own env rather than the resolver, as it does for free
    /// functions and constants), `display_name` is used to look up the
    /// symbol by name in the global scope as a fallback.
    pub(super) fn check_deprecated_use_at(&mut self, span: &Span, display_name: &str) {
        use crate::resolver::ScopeId;
        let span_key = SpanKey::from_span(span);
        // First try the per-span resolution map (the precise path).
        let sym_id = self
            .resolve_result
            .resolutions
            .get(&span_key)
            .copied()
            .or_else(|| {
                // Fallback: look up by name in global scope. The
                // typechecker often resolves free fns / consts /
                // variants by env-lookup rather than threading the
                // resolver's SpanKey — global-scope name lookup is
                // the next-best signal.
                self.resolve_result
                    .symbol_table
                    .lookup_in_scope(ScopeId(0), display_name)
                    .map(|s| s.id)
            });
        let Some(sym_id) = sym_id else { return };
        // Clone the payload's fields out so the immutable borrow of the
        // symbol table ends before `type_lint_warning` takes `&mut self`.
        let Some((note, since)) = self
            .resolve_result
            .symbol_table
            .deprecation_for(sym_id)
            .map(|dep| (dep.note.clone(), dep.since.clone()))
        else {
            return;
        };
        let def = self
            .resolve_result
            .symbol_table
            .get_symbol(sym_id)
            .span
            .offset;
        self.emit_deprecated_warning(
            span,
            display_name,
            Some(def),
            note.as_deref(),
            since.as_deref(),
        );
    }

    /// The package and module path of a deprecated item used at `span`,
    /// when it is defined in a dependency other than the code using it:
    /// `("lib", "lib.load_config")`. A package's combined source places it
    /// by `def`, its declaration's offset, in the dependency files' ranges
    /// (`ProfileConfig::package_effects`); the per-module check reads the
    /// import's origin module in the tree. `None` for an item of the same
    /// package and for the standard library's.
    fn deprecated_item_origin(
        &self,
        def: Option<usize>,
        span: &Span,
        name: &str,
    ) -> Option<(String, String)> {
        let ranges = &self.profile_config.package_effects;
        let package_at = |offset: usize| {
            ranges
                .iter()
                .find(|p| (p.start..p.end).contains(&offset))
                .map(|p| (p.package.as_str(), p.module.as_str()))
        };
        if let Some(def) = def.filter(|_| !ranges.is_empty()) {
            let (pkg, module) = package_at(def)?;
            let here = package_at(span.offset).map(|(p, _)| p);
            if pkg.is_empty() || here == Some(pkg) {
                return None;
            }
            let module = if module.is_empty() { pkg } else { module };
            return Some((pkg.to_string(), format!("{module}.{name}")));
        }
        let tree = self.tree?;
        let head = name.split('.').next()?;
        let (origin_path, _, _) = self.type_origins.get(head)?;
        let id = *tree.graph.by_path.get::<[String]>(origin_path)?;
        let pkg = tree.module(id).package.clone()?;
        let here = self
            .current_module
            .and_then(|m| tree.module(m).package.clone());
        if here.as_deref() == Some(pkg.as_str()) {
            return None;
        }
        let module = tree.module(id).path.join(".");
        Some((pkg, format!("{module}.{name}")))
    }

    /// Emit the `deprecated` lint warning for `display_name` at `span`.
    /// Shared by the name-based [`Self::check_deprecated_use_at`] and the
    /// method-aware [`Self::check_method_stability`] — both resolve the
    /// `#[deprecated]` payload from different tables (the symbol-table
    /// sidecar vs. the baked-stdlib side-table) but build and route the
    /// diagnostic identically.
    ///
    /// `def` is the item's declaration's offset, where it is known.
    fn emit_deprecated_warning(
        &mut self,
        span: &Span,
        display_name: &str,
        def: Option<usize>,
        note: Option<&str>,
        since: Option<&str>,
    ) {
        // NO SEVERITY PREFIX IN THE MESSAGE. Every renderer already prefixes
        // `warning[{lint_name}]` (or the promoted `error[...]` under `-D`)
        // from the `lint_name` this entry carries, so baking one in here
        // printed it twice — "warning[deprecated]: f.kara:7:13:
        // warning[deprecated]: use of deprecated item …" on check, run, build
        // and project builds alike. Under `-D deprecated` the doubling read as
        // a contradiction: the promoted `error[…]` header followed by the
        // message calling itself a warning. design.md § Deprecation shows the
        // single-prefix shape this now produces. B-2026-08-18-25.
        // An item of another package is named by its path there and its
        // package, so the migration target is clear across re-exports
        // (design.md § `#[deprecated]`, B-2026-11-24-52).
        let mut message = match self.deprecated_item_origin(def, span, display_name) {
            Some((pkg, path)) => {
                format!("use of deprecated item `{path}` from package `{pkg}`")
            }
            None => format!("use of deprecated item `{display_name}`"),
        };
        if let Some(note) = note {
            message.push_str(&format!(": {note}"));
        }
        if let Some(since) = since {
            message.push_str(&format!(" (since {since})"));
        }
        message.push_str(" — suppress with `#[allow(deprecated)]` on the enclosing item");
        // A signature is lowered more than once; one use warns once.
        if self
            .warnings
            .iter()
            .any(|w| w.span == *span && w.message == message)
        {
            return;
        }
        self.type_lint_warning(message, *span, TypeErrorKind::Deprecated, "deprecated");
    }

    /// Phase-8 line 49 — at a reference site, check whether the
    /// resolved name is an `#[unstable]`-annotated symbol and emit
    /// the `unstable_api` lint warning through `type_lint_warning`
    /// if so. Routes via the same cascade as the `deprecated` lint
    /// — `#[allow(unstable_api)]` on the enclosing scope (or
    /// `[lints].allow_unstable_api = true` in `kara.toml` lifted
    /// into [`Self::cli_lint_overrides`]) suppresses;
    /// `#[deny(unstable_api)]` promotes to error.
    ///
    /// Symbol lookup mirrors [`Self::check_deprecated_use_at`]: first
    /// try the per-span resolution map, then fall back to a
    /// global-scope name lookup for the cases where the typechecker
    /// resolved the name via its own env rather than threading the
    /// resolver's `SpanKey` (free fns / consts / variants).
    pub(super) fn check_unstable_use_at(&mut self, span: &Span, display_name: &str) {
        use crate::resolver::ScopeId;
        let span_key = SpanKey::from_span(span);
        let sym_id = self
            .resolve_result
            .resolutions
            .get(&span_key)
            .copied()
            .or_else(|| {
                self.resolve_result
                    .symbol_table
                    .lookup_in_scope(ScopeId(0), display_name)
                    .map(|s| s.id)
            });
        let Some(sym_id) = sym_id else { return };
        // Clone the note out so the symbol-table borrow ends before
        // `type_lint_warning` takes `&mut self`.
        let Some(note) = self
            .resolve_result
            .symbol_table
            .unstable_for(sym_id)
            .map(|payload| payload.note.clone())
        else {
            return;
        };
        self.emit_unstable_warning(span, display_name, note.as_deref());
    }

    /// Emit the `unstable_api` lint warning for `display_name` at `span`.
    /// Shared by the name-based [`Self::check_unstable_use_at`] and the
    /// method-aware [`Self::check_method_stability`] (see
    /// [`Self::emit_deprecated_warning`] for the same factoring rationale).
    fn emit_unstable_warning(&mut self, span: &Span, display_name: &str, note: Option<&str>) {
        // Same de-doubling as `emit_deprecated_warning` above, and for the
        // same reason — the renderer supplies the severity word from
        // `lint_name`. B-2026-08-18-25.
        let mut message = format!(
            "use of `#[unstable]` item `{display_name}` — the API \
             surface may change before 1.0",
        );
        if let Some(note) = note {
            message.push_str(&format!(": {note}"));
        }
        message.push_str(
            " — opt in with `#[allow(unstable_api)]` on the enclosing item, or globally \
             via `[lints].allow_unstable_api = true` in `kara.toml`",
        );
        self.type_lint_warning(message, *span, TypeErrorKind::UnstableApi, "unstable_api");
    }

    /// Phase-8 line 96 — method / associated-function use-site stability
    /// lint. The name-based [`Self::check_unstable_use_at`] /
    /// [`Self::check_deprecated_use_at`] fire only at free-fn-name,
    /// constant, struct-literal, and type-position sites; method and
    /// associated-function calls resolve through the typechecker (not the
    /// resolver's `resolutions` map), so an `#[unstable]` / `#[deprecated]`
    /// tag on a method went unenforced. This closes that gap.
    ///
    /// `type_name` / `method_name` are the typechecker-resolved callee — the
    /// receiver's nominal type for an instance call (`infer_method_call`) or
    /// the path's leading segment for an associated call (`resolve_path_type`,
    /// e.g. `Server.serve_static(...)`). Two payload sources are consulted:
    ///
    /// 1. **User-authored impl methods** carry their stability attributes in
    ///    the resolver's symbol-table sidecar (`record_unstable_if_present` /
    ///    `record_deprecation_if_present` in `collect_impl`); resolved via
    ///    [`crate::resolver::SymbolTable::lookup_method`].
    /// 2. **Baked-stdlib methods** bypass `collect_impl`, so their attributes
    ///    live in [`crate::prelude::STDLIB_METHOD_STABILITY`] instead.
    ///
    /// The user-method sidecar wins when both carry an entry for the same key
    /// (a user impl shadowing a baked type is the authored intent), but in
    /// practice the two key spaces don't overlap.
    pub(super) fn check_method_stability(
        &mut self,
        type_name: &str,
        method_name: &str,
        span: &Span,
    ) {
        let display_name = format!("{type_name}.{method_name}");

        // (1) User-authored impl method — symbol-table sidecar.
        if let Some(sym_id) = self
            .resolve_result
            .symbol_table
            .lookup_method(type_name, method_name)
            .map(|s| s.id)
        {
            let unstable_note = self
                .resolve_result
                .symbol_table
                .unstable_for(sym_id)
                .map(|p| p.note.clone());
            let deprecation = self
                .resolve_result
                .symbol_table
                .deprecation_for(sym_id)
                .map(|d| (d.note.clone(), d.since.clone()));
            if let Some(note) = unstable_note {
                self.emit_unstable_warning(span, &display_name, note.as_deref());
            }
            if let Some((note, since)) = deprecation {
                let def = self
                    .resolve_result
                    .symbol_table
                    .get_symbol(sym_id)
                    .span
                    .offset;
                self.emit_deprecated_warning(
                    span,
                    &display_name,
                    Some(def),
                    note.as_deref(),
                    since.as_deref(),
                );
            }
            // A user-authored method was found, so it is the one being called
            // (user types shadow baked-stdlib names in resolution). Return
            // unconditionally — even when untagged — so a user type that
            // happens to collide with a tagged baked-stdlib `Type.method`
            // never inherits the stdlib tag from the fallback below.
            return;
        }

        // (2) Baked-stdlib method — prelude side-table.
        if let Some((unstable, deprecation)) =
            crate::prelude::STDLIB_METHOD_STABILITY.get(&display_name)
        {
            let unstable_note = unstable.as_ref().map(|p| p.note.clone());
            let deprecation = deprecation
                .as_ref()
                .map(|d| (d.note.clone(), d.since.clone()));
            if let Some(note) = unstable_note {
                self.emit_unstable_warning(span, &display_name, note.as_deref());
            }
            if let Some((note, since)) = deprecation {
                self.emit_deprecated_warning(
                    span,
                    &display_name,
                    None,
                    note.as_deref(),
                    since.as_deref(),
                );
            }
        }
    }

    /// Validate an `as` cast (`from as to`) and emit a focused diagnostic
    /// when the pair is rejected. Per design.md § Numeric Semantics > as-
    /// cast semantics (v60 item 49):
    ///
    /// Accepted: numeric → numeric (saturating float→int, sign-/zero-
    /// extending int→int, IEEE 754 int→float, fptrunc / fpext for
    /// float→float); `bool → iN/uN` (zero-extends from i1); `char → uN`
    /// for `N >= 32` and `char → iN` for `N >= 32` (Unicode scalar value
    /// fits in 21 bits).
    ///
    /// Rejected with focused diagnostics:
    /// - `char → iN/uN` with `N < 32` → `E_CHAR_AS_NARROW_INT`.
    /// - `iN/uN → char` → `E_INT_AS_CHAR`.
    /// - `iN/uN → bool` → `E_INT_AS_BOOL`.
    /// - `f32/f64 → bool` → `E_FLOAT_AS_BOOL`.
    ///
    /// All other unsupported pairs fall through to the generic
    /// `cannot cast` diagnostic.
    /// `fix_end`, when given, is where the operand's text ends: a cast the
    /// checker can mend by inserting text there (`c as u8` to `c as u32 as
    /// u8`, B-2026-11-09-18) carries that edit. `None` for an operand whose
    /// span is not its text's, such as a cast (whose span is its operand's).
    fn check_cast_pair(
        &mut self,
        from_ty: &Type,
        to_ty: &Type,
        span: &Span,
        fix_end: Option<usize>,
        as_span: Option<Span>,
    ) {
        // Type::Error is a wildcard — silently accept; the original error
        // already surfaced elsewhere.
        if matches!(from_ty, Type::Error) || matches!(to_ty, Type::Error) {
            return;
        }

        // `x as Refined` — refinement assertion (design.md § Refinement
        // Types, "`as` disambiguation rule"). A runtime predicate check is
        // emitted; it propagates `panics` (wired in the effectchecker's
        // `Cast` arm). The source must have *exactly* the refinement's base
        // type — implicit numeric widening to the base is not folded in, so
        // `i64 as (Special = i32 …)` is rejected and the programmer writes
        // the two steps explicitly (`(x as i32) as Special`). An identical
        // refined source (`p as Positive` where `p: Positive`) is a no-op
        // assertion and accepted.
        if let Type::Refinement { name, base } = to_ty {
            if from_ty == to_ty || from_ty == base.as_ref() {
                return;
            }
            self.type_error(
                format!(
                    "error[E_REFINEMENT_CAST_SOURCE_MISMATCH]: cannot assert `{}` \
                     as refinement `{}` — the source must have exactly `{}`'s base \
                     type `{}`. Convert to the base first, then assert: \
                     `(x as {}) as {}`",
                    type_display(from_ty),
                    name,
                    name,
                    type_display(base),
                    type_display(base),
                    name,
                ),
                *span,
                TypeErrorKind::InvalidCast,
            );
            return;
        }

        // `refined as T` where `T` is NOT a refinement — a cast *out* of a
        // refinement. The nominal wrapper gates construction, not reads, so
        // the source widens to its base first (design.md § Refinement Types'
        // one-directional refined→base widening) and the pair is judged as
        // `base as T`. This is the cast twin of the arithmetic-returns-base
        // rule: if `q: PositiveQty` (base `i64`) may be written `q + 1`, it
        // may equally be written `q as f64`. Deliberately placed AFTER the
        // refinement-*target* arm above so that arm still compares the
        // source in its refined form — `p as Positive` where `p: Positive`
        // stays a no-op assertion, and the "source must have exactly the
        // base type" rule keeps rejecting `i64 as (Special = i32 …)`.
        // Without this, `r.qty as f64` fell through every accept arm to the
        // generic "cannot cast 'PositiveQty' to 'f64'" (B-2026-07-29-26,
        // the second error `examples/weave` hits once field access sees
        // through the wrapper).
        let from_ty = strip_refinement(from_ty);

        // Numeric → numeric: always accepted (existing rule).
        if is_numeric(from_ty) && is_numeric(to_ty) {
            return;
        }

        // Bool → integer: produces 0/1. Bool → bool is the identity
        // (design.md § `as` casts), which `redundant_cast` flags.
        if matches!(from_ty, Type::Bool) && (is_integer(to_ty) || matches!(to_ty, Type::Bool)) {
            return;
        }

        // Char → wide integer (>= 32 bits, `i128`/`u128` included): the
        // Unicode scalar value fits (B-2026-10-24-7).
        if matches!(from_ty, Type::Char) {
            if let Some((width, _)) = int_signed_width(to_ty) {
                if width >= 32 {
                    return;
                }
                // Char → narrow integer: rejected with focused diagnostic.
                // The help's `c as u32 as uN` is Rust's meaning of `c as uN`
                // (the low bits of the scalar value), so `karac fix` writes
                // it when it knows where the operand ends (B-2026-11-09-18).
                let message = format!(
                    "error[E_CHAR_AS_NARROW_INT]: cannot cast `char` to \
                     `{}` directly because the Unicode scalar range \
                     (`0..=0x10FFFF`) does not fit in {width} bits; \
                     help: `c as u32 as {}` for explicit truncation, or \
                     `c.to_string().bytes()` for its UTF-8 bytes",
                    type_display(to_ty),
                    type_display(to_ty)
                );
                match fix_end {
                    Some(end) => self.type_error_with_fix_it(
                        message,
                        *span,
                        TypeErrorKind::InvalidCast,
                        FixIt {
                            span: Span {
                                offset: end,
                                length: 0,
                                ..*span
                            },
                            replacement: " as u32".to_string(),
                        },
                    ),
                    None => self.type_error(message, *span, TypeErrorKind::InvalidCast),
                }
                return;
            }
        }

        // Integer → char: rejected (use char.try_from for fallible
        // construction) — EXCEPT `u8 as char`, which is infallible: every byte
        // (0..=255) is a valid Unicode scalar (the Latin-1 block, no surrogates,
        // far below 0x10FFFF), so it is the one integer→char cast permitted
        // directly, matching Rust. Codegen lowers it to a plain zero-extend
        // (`char` is i32, `u8` is unsigned), so no runtime check is needed.
        if matches!(from_ty, Type::UInt(UIntSize::U8)) && matches!(to_ty, Type::Char) {
            return;
        }
        if is_integer(from_ty) && matches!(to_ty, Type::Char) {
            self.type_error(
                format!(
                    "error[E_INT_AS_CHAR]: cannot cast `{}` to `char` \
                     directly because not every integer is a valid \
                     Unicode scalar (surrogate range, values above \
                     `0x10FFFF`); help: `char.try_from(n)` returns \
                     `Result[char, _]`",
                    type_display(from_ty)
                ),
                *span,
                TypeErrorKind::InvalidCast,
            );
            return;
        }

        // Integer → bool: rejected (use `n != 0`).
        if is_integer(from_ty) && matches!(to_ty, Type::Bool) {
            self.type_error(
                format!(
                    "error[E_INT_AS_BOOL]: cannot cast `{}` to `bool`; \
                     help: write `n != 0` for the explicit non-zero \
                     check",
                    type_display(from_ty)
                ),
                *span,
                TypeErrorKind::InvalidCast,
            );
            return;
        }

        // Float → bool: rejected (the operation is meaningless).
        if matches!(from_ty, Type::Float(_)) && matches!(to_ty, Type::Bool) {
            self.type_error(
                format!(
                    "error[E_FLOAT_AS_BOOL]: cannot cast `{}` to `bool`; \
                     a float-to-bool conversion is not well-defined \
                     (NaN? denormal? -0?); decide on a predicate \
                     explicitly instead (e.g., `f != 0.0`)",
                    type_display(from_ty)
                ),
                *span,
                TypeErrorKind::InvalidCast,
            );
            return;
        }

        // Pointer → integer: forbidden under strict-provenance. The
        // address bits are still recoverable, but through the dedicated
        // `ptr.addr` / `ptr.expose` APIs — which preserve provenance
        // metadata that a raw `as`-cast erases.
        if matches!(from_ty, Type::Pointer { .. }) && is_integer(to_ty) {
            self.type_error(
                format!(
                    "error[E_PTR_TO_INT_CAST_FORBIDDEN]: cannot cast a \
                     pointer to an integer; use `ptr.addr(p)` for the \
                     address bits, or `ptr.expose(p)` if the pointer \
                     will be round-tripped through integer storage \
                     (got `{}` to `{}`)",
                    type_display(from_ty),
                    type_display(to_ty)
                ),
                *span,
                TypeErrorKind::InvalidCast,
            );
            return;
        }

        // Integer → pointer: forbidden under strict-provenance. The
        // valid forms are `ptr.with_addr(p, addr)` (reseats an
        // existing pointer's address) and `ptr.from_exposed[T](addr)`
        // (round-trips a previously-exposed address). No automatic
        // suggested-fix span — the choice between the two depends on
        // whether a base pointer is in scope.
        if is_integer(from_ty) && matches!(to_ty, Type::Pointer { .. }) {
            // The reseat names the parameter as design.md § Raw pointers
            // declares it (`with_addr(p: *const T, addr: usize)`), and the
            // `_mut` form for a `*mut` target.
            let with_addr = if matches!(to_ty, Type::Pointer { is_mut: true, .. }) {
                "with_addr_mut"
            } else {
                "with_addr"
            };
            self.type_error(
                format!(
                    "error[E_INT_TO_PTR_CAST_FORBIDDEN]: cannot cast an \
                     integer to a pointer; use `ptr.{with_addr}(p, addr)` \
                     to reseat an existing pointer's address, or \
                     `ptr.from_exposed(addr)`, annotated with the pointer \
                     type, to round-trip a previously-exposed address \
                     (got `{}` to `{}`)",
                    type_display(from_ty),
                    type_display(to_ty)
                ),
                *span,
                TypeErrorKind::InvalidCast,
            );
            return;
        }

        // Reference → raw pointer: forbidden. The construction sites
        // for raw pointers are `ptr.const(place)` / `ptr.mut(place)`
        // (design.md § Raw Pointer Construction, v60 item 19), which
        // root the resulting pointer in the *place itself* rather
        // than in an intermediate reference whose lifetime would
        // already have ended when the cast result is used. This rule
        // catches the foot-gun "C-style" form before any pointer
        // arithmetic / dereference can witness the dangling result.
        // Tracker: phase-5-diagnostics line 573.
        if matches!(from_ty, Type::Ref(_) | Type::MutRef(_))
            && matches!(to_ty, Type::Pointer { .. })
        {
            let suggested_form = match to_ty {
                Type::Pointer { is_mut: true, .. } => "ptr.mut(place)",
                _ => "ptr.const(place)",
            };
            self.type_error(
                format!(
                    "error[E_REF_TO_RAW_PTR_CAST_FORBIDDEN]: cannot cast \
                     a reference to a raw pointer; references and raw \
                     pointers have different rooting and lifetime \
                     contracts. Use `{}` to construct a raw pointer \
                     directly from the underlying place (got `{}` to \
                     `{}`)",
                    suggested_form,
                    type_display(from_ty),
                    type_display(to_ty)
                ),
                // design.md places it "at the `as` operator"
                // (B-2026-12-02-260).
                as_span.unwrap_or(*span),
                TypeErrorKind::InvalidCast,
            );
            return;
        }

        // B-2026-07-15-3: `<ref/mut ref scalar> as T` reads through the
        // borrow, exactly like arithmetic's auto-deref (`cur as i64` on a
        // `mut ref i64` cursor). Placed AFTER the ref→raw-pointer
        // prohibition so that rule keeps firing. One peel level.
        if let Type::Ref(inner) | Type::MutRef(inner) = from_ty {
            if Self::scalar_reads_as_value(inner) {
                return self.check_cast_pair(&inner.clone(), to_ty, span, fix_end, as_span);
            }
        }

        // Raw pointer → raw pointer: three shapes (design.md § Unsafe
        // Escape Hatch / § Raw Pointer Construction; B-2026-08-02-9). All
        // are bitcasts at the IR level and provenance is unchanged — the
        // gate below is a visible-trust-boundary rule, not a
        // representation concern.
        //
        //   - Same-pointee WEAKENING (`*mut T as *const T`) and identity:
        //     SAFE. Dropping write capability on the same allocation
        //     asserts nothing the type system doesn't already know.
        //   - Pointee-CHANGING (`*T as *U`, `T != U`): requires
        //     `unsafe { }` — the cast site is where the author asserts
        //     the reinterpretation is valid.
        //   - Same-pointee STRENGTHENING (`*const T as *mut T`): requires
        //     `unsafe { }` — it mints write capability the source pointer
        //     does not carry.
        if let (
            Type::Pointer {
                is_mut: from_mut,
                inner: from_inner,
            },
            Type::Pointer {
                is_mut: to_mut,
                inner: to_inner,
            },
        ) = (from_ty, to_ty)
        {
            let same_pointee = from_inner == to_inner;
            if same_pointee && (*from_mut || !*to_mut) {
                // Identity, or `*mut T as *const T` weakening.
                return;
            }
            if self.unsafe_depth == 0 {
                let shape = if same_pointee {
                    "adds write capability the source pointer does not carry"
                } else {
                    "reinterprets the pointee type"
                };
                self.type_error(
                    format!(
                        "error[E_PTR_CAST_REQUIRES_UNSAFE]: casting `{}` to `{}` \
                         {shape} and must be wrapped in an `unsafe {{ ... }}` \
                         block — the cast site is where the author asserts the \
                         reinterpretation is valid. (The capability-DROPPING \
                         cast `*mut T as *const T` is safe and needs no \
                         `unsafe`.)",
                        type_display(from_ty),
                        type_display(to_ty),
                    ),
                    *span,
                    TypeErrorKind::InvalidCast,
                );
            }
            return;
        }

        // An operand nothing has typed yet: after an error that left it so
        // (a method that was not found, whose closure's parameter nothing
        // then typed), the cast says nothing more; else it says what to
        // annotate rather than naming the internal variable
        // (B-2026-11-26-81).
        if let Type::TypeVar(id) = self.resolved_now(from_ty) {
            if inference::literal_var_kind(id).is_none() {
                // A later use may still type it, as Rust's deferred cast
                // check allows: judged once the body is done
                // (B-2026-12-04-63).
                let after_error = !self.errors.is_empty();
                self.deferred_casts
                    .push((id, to_ty.clone(), *span, after_error));
                return;
            }
        }
        // Anything else falls through to the generic diagnostic.
        self.type_error(
            format!(
                "cannot cast '{}' to '{}'",
                type_display(from_ty),
                type_display(to_ty)
            ),
            *span,
            TypeErrorKind::InvalidCast,
        );
    }

    /// The casts [`Self::check_cast_pair`] set aside on an operand nothing
    /// had typed yet: one a later use typed is judged as any cast is; one
    /// still unknown says what to annotate, unless an earlier error left it
    /// so (B-2026-11-26-81).
    fn discharge_deferred_casts(&mut self) {
        for (id, to_ty, span, after_error) in std::mem::take(&mut self.deferred_casts) {
            match self.resolved_now(&Type::TypeVar(id)) {
                Type::TypeVar(v) if inference::literal_var_kind(v).is_none() => {
                    if after_error {
                        continue;
                    }
                    self.type_error(
                        format!(
                            "cannot cast a value whose type nothing has fixed yet to '{}': \
                             annotate the binding or closure parameter it comes from",
                            type_display(&to_ty)
                        ),
                        span,
                        TypeErrorKind::InvalidCast,
                    );
                }
                from => self.check_cast_pair(&from, &to_ty, &span, None, None),
            }
        }
    }

    /// The indices [`Self::deferred_index_vars`] set aside: one a later
    /// use typed as an integer (or a range) is fine; one typed as
    /// anything else, or still unknown, is the index error it would
    /// have been where written (B-2026-12-02-210).
    fn discharge_deferred_index_vars(&mut self) {
        for (id, span) in std::mem::take(&mut self.deferred_index_vars) {
            let ty = self.resolved_now(&Type::TypeVar(id));
            let ty = match ty {
                Type::Ref(inner) | Type::MutRef(inner) => *inner,
                other => other,
            };
            let is_range = matches!(&ty, Type::Named { name, .. }
                if matches!(name.as_str(), "Range" | "RangeInclusive" | "RangeFrom"
                    | "RangeTo" | "RangeToInclusive" | "RangeFull"));
            if types::is_integer(&ty) || is_range || ty == Type::Error {
                continue;
            }
            if matches!(ty, Type::TypeVar(v) if inference::literal_var_kind(v).is_some()) {
                continue;
            }
            self.type_error(
                format!(
                    "index must be an integer or range, found '{}'",
                    type_display(&ty)
                ),
                span,
                TypeErrorKind::TypeMismatch,
            );
        }
    }

    /// Bind each all-`collect()` array element's `C` to what a later use
    /// fixed the shared element variable to (B-2026-12-05-4).
    fn discharge_deferred_collect_arrays(&mut self) {
        for (id, elements) in std::mem::take(&mut self.deferred_collect_arrays) {
            let ty = self.resolved_now(&Type::TypeVar(id));
            if matches!(ty, Type::TypeVar(_) | Type::Error) {
                continue;
            }
            for e in &elements {
                if e.id.is_dummy() {
                    continue;
                }
                self.node_call_subs
                    .entry(e.id)
                    .or_default()
                    .entry("C".to_string())
                    .or_insert_with(|| ty.clone());
                self.record_node_type(e.id, &ty);
                self.record_expr_type(&e.span, &ty);
            }
        }
    }

    /// Emit `error[E_EMPTY_PREFIX_LITERAL_NEEDS_ANNOTATION]` for an empty
    /// `Vec[]` / `Array[]` / `Set[]` / `Map[]` literal that reached
    /// synthesis mode without an enclosing annotation. The diagnostic body
    /// names the literal kind, supplies a per-kind annotation skeleton, and
    /// suggests the corresponding constructor (`Vec.new()` / `Set.new()` /
    /// `Map.new()`) per design.md § Collection Literals.
    fn report_empty_prefix_literal(&mut self, type_name: &str, span: &Span) {
        let (annotation_skeleton, constructor) = match type_name {
            "Vec" => ("Vec[T]", Some("Vec.new()")),
            "Array" => ("Array[T, 0]", None),
            "Set" => ("Set[T]", Some("Set.new()")),
            "Map" => ("Map[K, V]", Some("Map.new()")),
            _ => (type_name, None),
        };
        let mut msg = format!(
            "error[E_EMPTY_PREFIX_LITERAL_NEEDS_ANNOTATION]: cannot infer \
             element type from empty `{type_name}[]` literal — \
             add a binding annotation: `let v: {annotation_skeleton} = {type_name}[]`"
        );
        if let Some(ctor) = constructor {
            msg.push_str(&format!(", or use `{ctor}`"));
        }
        self.type_error(msg, *span, TypeErrorKind::TypeMismatch);
        // The root cause is now on the record, anchored at the literal itself.
        // Suppress the downstream restatement (B-2026-08-25-26).
        self.reported_uninferrable_empty_literal = true;
    }

    /// [`Self::report_empty_prefix_literal`] for the list literal `[]`.
    pub(super) fn report_empty_list_literal(&mut self, span: &Span) {
        // `Vec.new()` takes its element type from later use (`w.push(1)`),
        // which the literal does not.
        self.type_error_with_fix_it(
            "error[E_EMPTY_PREFIX_LITERAL_NEEDS_ANNOTATION]: cannot infer the element \
             type of the empty list literal `[]`: this `let` does not say what it \
             holds. Give the binding a type, `let v: Vec[T] = []`, or use `Vec.new()`"
                .to_string(),
            *span,
            TypeErrorKind::TypeMismatch,
            FixIt {
                span: *span,
                replacement: "Vec.new()".to_string(),
            },
        );
        self.reported_uninferrable_empty_literal = true;
    }

    /// An empty list literal whose element type nothing fixed, anywhere
    /// but the `let` [`Self::report_empty_list_literal`] covers: a method's
    /// receiver (`[].len()`, `[].iter().map(..).collect()`). It typed as
    /// `Vec[Error]` with nothing reported, and the user saw only MIR's
    /// "a type that failed to check is not lowered yet" (B-2026-11-26-75).
    /// Asked only when the check found no other error in the program's own
    /// code: with one, the program stops before lowering, and the
    /// literal's type may be that error's echo.
    fn report_silent_empty_lists(&mut self) {
        // The library's own bodies are checked beside the program's, and
        // what they report there is not the program's.
        let library_start = self.program.library_start.unwrap_or(usize::MAX);
        if self.errors.iter().any(|e| e.span.offset < library_start) {
            return;
        }
        let mut seen = FxHashSet::default();
        for span in std::mem::take(&mut self.silent_empty_lists) {
            let key = SpanKey::from_span(&span);
            if span.offset >= library_start || !seen.insert(key) {
                continue;
            }
            let unsolved = matches!(
                self.expr_types.get(&key),
                Some(Type::Named { name, args })
                    if name == "Vec" && matches!(args.as_slice(), [Type::Error])
            );
            if unsolved {
                self.type_error(
                    "error[E_EMPTY_PREFIX_LITERAL_NEEDS_ANNOTATION]: cannot infer the \
                     element type of the empty list literal `[]`: nothing here says what \
                     it holds. Bind it with a type first, `let v: Vec[T] = [];`, or use \
                     `Vec.new()` where a later use gives the element type"
                        .to_string(),
                    span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
    }

    /// [`Self::report_empty_list_literal`] for each empty `[]` inside the
    /// tuples, `Some` / `Ok` / `Err` payloads and list elements of an
    /// unannotated `let`'s value that no sibling gave an element type:
    /// `let t = (2, []);`. It typed as `Vec[Error]` with nothing reported,
    /// and MIR refused the program as "a type that failed to check is not
    /// lowered yet" (B-2026-11-21-49).
    pub(super) fn report_unsolved_nested_empty_lists(&mut self, value: &Expr) {
        let mut found = Vec::new();
        exprs::nested_empty_lists(value, &mut found);
        for span in found {
            let unsolved = match self.expr_types.get(&SpanKey::from_span(&span)) {
                Some(Type::Named { args, .. }) => args.iter().any(|a| matches!(a, Type::Error)),
                Some(Type::Array { element, .. }) => matches!(**element, Type::Error),
                _ => false,
            };
            if unsolved {
                self.report_empty_list_literal(&span);
            }
        }
    }

    /// Default `_` arm body for per-type `infer_*_method` dispatch on arms
    /// whose typechecker enumeration has reached parity with the interpreter:
    /// **always** emit `NoMethodFound`, type-check the arguments, and return
    /// `Type::Error`. If the typed name is edit-distance ≤ 2 from a known
    /// method, the diagnostic includes a `did you mean ...?` suggestion;
    /// otherwise it reports the unknown name plainly. Either way the
    /// diagnostic fires — there is no silent fall-through.
    ///
    /// This is now the ONLY unknown-method fallback. It replaced
    /// `handle_unknown_method`, which emitted a diagnostic only when the
    /// typed name was edit-distance close and otherwise returned
    /// `Type::Error` silently — so a far-from-anything name like
    /// `c.totally_bogus_xyz()` typechecked clean and detonated later at
    /// codegen or in the interpreter. Its last four call sites (the `Client`
    /// / `RequestBuilder` / `Response` / `HttpError` arms in `stdlib_io.rs`)
    /// flipped here in the B-2026-07-31-1 follow-up, after confirming each
    /// enumeration matches codegen's dispatch; the helper and its
    /// `maybe_emit_method_typo` companion were then deleted, so the
    /// silent-fall-through pattern is structurally absent and cannot be
    /// reintroduced by a new arm copying an existing one.
    /// See phase-4-interpreter.md § Method Resolution Step 7(d).
    fn require_known_method(
        &mut self,
        type_name: &str,
        method: &str,
        known_methods: &[&str],
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let twin = method_user_impl::rust_sequence_method_twin(type_name, method);
        let msg = match crate::edit_distance::suggest_method(method, known_methods) {
            _ if twin.is_some() => format!(
                "no method '{method}' on type '{type_name}': {}",
                twin.unwrap_or_default()
            ),
            Some(suggestion) => format!(
                "no method '{}' on type '{}', did you mean '{}'?",
                method, type_name, suggestion
            ),
            None => format!("no method '{}' on type '{}'", method, type_name),
        };
        self.type_error(msg, *span, TypeErrorKind::NoMethodFound);
        for arg in args {
            self.infer_expr(&arg.value);
        }
        Type::Error
    }

    /// Map a lexer-provided integer suffix to the concrete `Type` it denotes.
    /// `None` defaults to `i64`. `I128` / `U128` route to
    /// `IntSize::I128` / `UIntSize::U128` (added 2026-05-11 alongside
    /// const generics slice 2b — `IntSize`/`UIntSize` carry the 128-bit
    /// variants now; downstream consumers should handle them through
    /// the standard arms).
    fn type_from_int_suffix(&mut self, sfx: Option<IntSuffix>, _span: Span) -> Type {
        match sfx {
            None => Type::Int(IntSize::I64),
            Some(IntSuffix::I8) => Type::Int(IntSize::I8),
            Some(IntSuffix::I16) => Type::Int(IntSize::I16),
            Some(IntSuffix::I32) => Type::Int(IntSize::I32),
            Some(IntSuffix::I64) => Type::Int(IntSize::I64),
            Some(IntSuffix::I128) => Type::Int(IntSize::I128),
            Some(IntSuffix::U8) => Type::UInt(UIntSize::U8),
            Some(IntSuffix::U16) => Type::UInt(UIntSize::U16),
            Some(IntSuffix::U32) => Type::UInt(UIntSize::U32),
            Some(IntSuffix::U64) => Type::UInt(UIntSize::U64),
            Some(IntSuffix::U128) => Type::UInt(UIntSize::U128),
            Some(IntSuffix::Usize) => Type::UInt(UIntSize::Usize),
            Some(IntSuffix::Isize) => Type::Int(IntSize::Isize),
        }
    }

    /// Map a lexer-provided float suffix to the concrete `Type` it denotes.
    /// `None` defaults to `f64`.
    fn type_from_float_suffix(sfx: Option<FloatSuffix>) -> Type {
        match sfx {
            None | Some(FloatSuffix::F64) => Type::Float(FloatSize::F64),
            Some(FloatSuffix::F32) => Type::Float(FloatSize::F32),
            Some(FloatSuffix::F16) => Type::Float(FloatSize::F16),
            Some(FloatSuffix::BF16) => Type::Float(FloatSize::BF16),
        }
    }

    /// Checker-aware projection-resolving wrapper around the pure
    /// `types_compatible`. GAT slice 8c carry-forward (d).
    ///
    /// The pure `types_compatible` in `types.rs` is structural-only on
    /// `AssocProjection`: two projections must match component-wise, and
    /// a one-sided projection vs concrete type returns `false`. That
    /// strictness needed projection-aware resolution at the
    /// `if`/`if-let`/`match`/`range` branch-compat checks and at
    /// `check_assignable` that today see substituted-but-unresolved
    /// projections (`F.Mapped[i64]` against `Vec[i64]` before the
    /// impl-table lookup). This wrapper resolves both sides through
    /// `resolve_assoc_projections` (the same engine
    /// `discharge_projection_bounds` uses) before delegating to the
    /// pure structural check — so a projection that resolves to a
    /// concrete `Vec[i64]` matches a slot of `Vec[i64]`.
    ///
    /// **Conservative fallback for unresolvable projections.** If a
    /// projection survives resolution (receiver still a `TypeParam`,
    /// no impl-table entry), the wrapper falls back to permissive
    /// (returns `true`). This preserves the pre-slice-8c "we don't
    /// know what this will become at monomorphization time, so don't
    /// fire a false-positive diagnostic" semantics for in-body checks
    /// inside a generic function — at the call site the projection
    /// resolves through `solutions` and the strict structural check
    /// catches a genuine mismatch. The slice 8c tightening targets
    /// the **resolved** path; the unresolved path remains permissive
    /// (which is observationally equivalent to the pre-slice-8c
    /// wildcard arm for that subset of inputs).
    ///
    /// Pure-context callers (`unify_types`, `lub_block_type`, the
    /// slice/array element-compat sub-calls inside `types_compatible`
    /// itself) keep using the bare `types_compatible` — those sites
    /// don't have `&self` and the pure structural rule is the right
    /// semantics for them.
    pub(super) fn types_compatible_with_projections(&self, a: &Type, b: &Type) -> bool {
        let a_resolved = self.resolve_assoc_projections(a);
        let b_resolved = self.resolve_assoc_projections(b);
        if projection_unresolvable_with(&a_resolved, &b_resolved) {
            return true;
        }
        types_compatible(&a_resolved, &b_resolved)
    }

    /// Least-upper-bound of two branch-arm types for `if`/`if let`/`match`
    /// joining. Returns `Some(joined)` when the arms are compatible, `None`
    /// when they are not (the caller emits the `BranchTypeMismatch`).
    ///
    /// The refinement rule (design.md § Refinement Types > LUB rule 4): a
    /// refinement and its base — or two refinements over the same base —
    /// join to the **base**, never to one arm's refined type. Keeping the
    /// refined arm would be unsound: only that arm guarantees the predicate,
    /// so the merged value (which may come from the other arm) carries only
    /// the base type. For non-refinement arms this preserves the previous
    /// behavior exactly — one-directional `types_compatible_with_projections`
    /// acceptance, returning the first arm (`a`) as the join.
    /// Whether `a` and `b` hold two different number types at the same
    /// place inside a tuple, a generic argument, a list or a reference
    /// (`(i64, i32)` beside `(i64, i64)`, `Option[i32]` beside
    /// `Option[i64]`). Open variables differ from nothing.
    fn numbers_differ_inside(&self, a: &Type, b: &Type) -> bool {
        fn differ(a: &Type, b: &Type) -> bool {
            let num = |t: &Type| matches!(t, Type::Int(_) | Type::UInt(_) | Type::Float(_));
            match (a, b) {
                (Type::Ref(x) | Type::MutRef(x), y) | (y, Type::Ref(x) | Type::MutRef(x))
                    if !matches!(y, Type::Ref(_) | Type::MutRef(_)) =>
                {
                    differ(x, y)
                }
                (Type::Ref(x), Type::Ref(y))
                | (Type::MutRef(x), Type::MutRef(y))
                | (Type::Ref(x), Type::MutRef(y))
                | (Type::MutRef(x), Type::Ref(y)) => differ(x, y),
                (x, y) if num(x) && num(y) => x != y,
                (Type::Tuple(xs), Type::Tuple(ys)) => {
                    xs.len() == ys.len() && xs.iter().zip(ys).any(|(x, y)| differ(x, y))
                }
                (Type::Named { name: n, args: xs }, Type::Named { name: m, args: ys }) => {
                    n == m && xs.len() == ys.len() && xs.iter().zip(ys).any(|(x, y)| differ(x, y))
                }
                (Type::Array { element: x, .. }, Type::Array { element: y, .. })
                | (Type::Slice { element: x, .. }, Type::Slice { element: y, .. }) => differ(x, y),
                _ => false,
            }
        }
        let resolve = |t: &Type| {
            inference::resolve_type_vars(
                t,
                &self.env.substitutions,
                &std::collections::HashMap::new(),
                &self.env.const_substitutions,
                &std::collections::HashMap::new(),
            )
        };
        differ(&resolve(a), &resolve(b))
    }

    pub(super) fn join_branch_types(&self, a: &Type, b: &Type) -> Option<Type> {
        if a == b {
            return Some(a.clone());
        }
        // An integer literal's variable beside a float literal's has no
        // join: "a join that mixes integer and float literals is the
        // existing mismatch" (design.md § Type inference). Two open
        // variables are otherwise compatible, which joined them at the
        // first and left the other branch a float in an integer slot
        // (B-2026-11-20-110).
        let literal_kind =
            |t: &Type| match inference::resolve_type_var_top(t, &self.env.substitutions) {
                Type::TypeVar(id) => inference::literal_var_kind(id),
                _ => None,
            };
        if let (Some(x), Some(y)) = (literal_kind(a), literal_kind(b)) {
            if x != y {
                return None;
            }
        }
        // LUB rule 4 holds inside a tuple, a generic argument or a list
        // too: `(r, steps)` with `steps: i32` beside `(r, r)` has no join.
        // Joined at the first branch, the second's `i64` was narrowed into
        // the `i32` part silently (B-2026-11-27-17).
        if !matches!(a, Type::Int(_) | Type::UInt(_) | Type::Float(_))
            && self.numbers_differ_inside(a, b)
        {
            return None;
        }
        // On the MIR pipeline a branch giving a `ref` to a `Copy` value or
        // handle and one giving the value join at the value (core semantics
        // §5.10): `match m.get(k) { Some(n) => n, None => 0 }`.
        if self.library_methods_from_source {
            for (r, v) in [(a, b), (b, a)] {
                if let Type::Ref(inner) | Type::MutRef(inner) = r {
                    // The referent read as what inference has made it so
                    // far: an item of `[0, 3, 5].iter()` whose literal type
                    // a later `f > t + k` fixed to `i64` is a `ref i64`
                    // beside an `i64` (kata 3085, B-2026-12-03-78).
                    let inner = &inference::resolve_type_var_top(inner, &self.env.substitutions);
                    if !matches!(v, Type::Ref(_) | Type::MutRef(_))
                        && (self.reads_as_value(inner) || self.number_reads_as_value(inner))
                        && self.types_compatible_with_projections(inner, v)
                    {
                        return self.join_branch_types(inner, v);
                    }
                }
            }
            // So do the elements of two tuples, one by one: `(0, i)` with
            // `i: ref i64` beside `(1, x)` with `x: i64` is an `(i64, i64)`
            // (kata 1122). Lowering builds each tuple literal at the
            // joined element types, reading the reference.
            if let (Type::Tuple(xs), Type::Tuple(ys)) = (a, b) {
                if xs.len() == ys.len()
                    && xs.iter().zip(ys).any(|(x, y)| {
                        matches!(x, Type::Ref(_) | Type::MutRef(_))
                            != matches!(y, Type::Ref(_) | Type::MutRef(_))
                    })
                {
                    let joined: Option<Vec<Type>> = xs
                        .iter()
                        .zip(ys)
                        .map(|(x, y)| self.join_branch_types(x, y))
                        .collect();
                    if let Some(joined) = joined {
                        return Some(Type::Tuple(joined));
                    }
                }
            }
        }
        // LUB rule 4 (design.md § Least upper bound): two different numeric
        // types have no join. Widening is an operator's and a binding's rule,
        // not a branch's: `if c { 1i32 } else { 2i64 }` is refused, and an
        // annotation picks the type (B-2026-11-06-15).
        let numeric = |t: &Type| matches!(t, Type::Int(_) | Type::UInt(_) | Type::Float(_));
        if numeric(a) && numeric(b) {
            return None;
        }
        if matches!(a, Type::Refinement { .. }) || matches!(b, Type::Refinement { .. }) {
            let a_base = strip_refinement(a);
            let b_base = strip_refinement(b);
            if a_base == b_base
                || self.types_compatible_with_projections(a_base, b_base)
                || self.types_compatible_with_projections(b_base, a_base)
            {
                return Some(a_base.clone());
            }
            return None;
        }
        if self.types_compatible_with_projections(a, b) {
            // B-2026-07-12-28: MERGE the two compatible branch types instead of
            // blindly taking `a`. When one branch pins a slot to a concrete type
            // and the other left it an abstract `TypeParam` / unsolved `TypeVar`
            // (`if c { Ok(x) } else { Err(Wrap{..}) }` — the `Ok` side leaves the
            // `Err` slot `TypeParam("E")`, the `Err` side fills it `Wrap[String]`),
            // returning `a` verbatim froze the join as `Result[i64, TypeParam("E")]`
            // and codegen then truncated a heap generic-struct payload bound from
            // that match to the all-`i64` base width (LLVM `ret i64` vs the mono
            // aggregate). Preferring the concrete side yields `Result[i64,
            // Wrap[String]]`, so the downstream match-arm recovery (B-2026-07-12-27)
            // has the concrete instantiation it needs. Only runs on already-
            // compatible types, so it can only sharpen — never widen — the result.
            Some(Self::merge_branch_types(a, b))
        } else if Self::same_shape_modulo_typevars(a, b) {
            // B-2026-07-25-2: one branch left an inference variable UNSOLVED
            // inside a generic — the empty-collection arm of
            // `match m.get(k) { Some(d) => d, None => Vec.new() }` yields
            // `Vec[?T0]` against the other arm's `Vec[String]`.
            // `types_compatible` has a permissive wildcard for `TypeParam` but
            // none for `TypeVar`, so the invariant generic-arg check rejects the
            // pair and the match is reported as having incompatible arms.
            //
            // Admitting a pair that is structurally identical *except* for
            // unsolved `TypeVar` positions lets `merge_branch_types` (which
            // already prefers the concrete side at every leaf) solve the slot
            // from the sibling arm — exactly the binding the arm-to-arm
            // direction was missing. Scoped to the branch join (match arms /
            // if-else) rather than the global `types_compatible` predicate, so
            // no other check is loosened. Fails closed: a genuine mismatch
            // (different head, different arity, two concrete leaves) is still
            // rejected here.
            Some(Self::merge_branch_types(a, b))
        } else {
            None
        }
    }

    /// True when `a` and `b` are the same type *modulo* unsolved inference
    /// variables: identical structure, with a `TypeVar` on either side matching
    /// anything in that position. Shape rules mirror [`merge_branch_types`], so
    /// every pair this admits is one that merge can actually fold (preferring
    /// the concrete side). See the `B-2026-07-25-2` arm in
    /// [`join_branch_types`] for why this is scoped to branch joining.
    fn same_shape_modulo_typevars(a: &Type, b: &Type) -> bool {
        match (a, b) {
            // An unsolved slot takes whatever the sibling branch pins it to.
            (Type::TypeVar(_), _) | (_, Type::TypeVar(_)) => true,
            (Type::Named { name: na, args: aa }, Type::Named { name: nb, args: ab })
                if na == nb && aa.len() != ab.len() =>
            {
                // One side leaves its hasher to the default (B-2026-10-25-31).
                types::hasher_padded(na, aa, ab).is_some_and(|(aa, ab)| {
                    aa.iter()
                        .zip(ab.iter())
                        .all(|(x, y)| Self::same_shape_modulo_typevars(x, y))
                })
            }
            (Type::Named { name: na, args: aa }, Type::Named { name: nb, args: ab }) => {
                na == nb
                    && aa.len() == ab.len()
                    && aa
                        .iter()
                        .zip(ab.iter())
                        .all(|(x, y)| Self::same_shape_modulo_typevars(x, y))
            }
            (Type::Tuple(ea), Type::Tuple(eb)) => {
                ea.len() == eb.len()
                    && ea
                        .iter()
                        .zip(eb.iter())
                        .all(|(x, y)| Self::same_shape_modulo_typevars(x, y))
            }
            (Type::Ref(ia), Type::Ref(ib)) | (Type::MutRef(ia), Type::MutRef(ib)) => {
                Self::same_shape_modulo_typevars(ia, ib)
            }
            // A leaf the plain join already admits, such as a bare `None`'s
            // `Option[T]` beside `Option[i64]`, is admitted beside an
            // unsolved slot elsewhere too: `(Vec.new(), Some(1))` against
            // `(e, None)` (B-2026-10-21-19).
            _ => a == b || types_compatible(a, b),
        }
    }

    /// Position-by-position merge of two *already-compatible* branch types
    /// (see `join_branch_types`), preferring a concrete type over an abstract
    /// `TypeParam` / unsolved `TypeVar` / `Error` at each leaf and recursing
    /// through same-head `Named` / `Tuple` / `Ref` / `Slice` shapes. Falls back
    /// to the first operand for any position where neither side is more
    /// concrete, so a genuine same-shape join is unchanged.
    fn merge_branch_types(a: &Type, b: &Type) -> Type {
        let literal =
            |t: &Type| matches!(t, Type::TypeVar(id) if inference::literal_var_kind(*id).is_some());
        match (a, b) {
            // A literal's variable beside a slot an empty sibling left open
            // (`if c { Some(1) } else { None }`) is the join, so the literal
            // keeps its default or takes what a later use gives it
            // (B-2026-11-08-44).
            (lit, Type::TypeParam(_) | Type::TypeVar(_) | Type::Error) if literal(lit) => {
                lit.clone()
            }
            (Type::TypeParam(_) | Type::TypeVar(_) | Type::Error, lit) if literal(lit) => {
                lit.clone()
            }
            (Type::TypeParam(_) | Type::TypeVar(_) | Type::Error, other) => other.clone(),
            (other, Type::TypeParam(_) | Type::TypeVar(_) | Type::Error) => other.clone(),
            (Type::Named { name: na, args: aa }, Type::Named { name: nb, args: ab })
                if na == nb && aa.len() == ab.len() =>
            {
                Type::Named {
                    name: na.clone(),
                    args: aa
                        .iter()
                        .zip(ab.iter())
                        .map(|(x, y)| Self::merge_branch_types(x, y))
                        .collect(),
                }
            }
            (Type::Named { name: na, args: aa }, Type::Named { name: nb, args: ab })
                if na == nb && types::hasher_padded(na, aa, ab).is_some() =>
            {
                // One side leaves its hasher to the default: the join names
                // the other's, or none when that is the default too
                // (B-2026-10-25-31).
                let (aa, ab) = types::hasher_padded(na, aa, ab).unwrap_or_default();
                let args: Vec<Type> = aa
                    .iter()
                    .zip(ab.iter())
                    .map(|(x, y)| Self::merge_branch_types(x, y))
                    .collect();
                Type::Named {
                    name: na.clone(),
                    args: types::without_default_hasher(na, &args).to_vec(),
                }
            }
            (Type::Tuple(ea), Type::Tuple(eb)) if ea.len() == eb.len() => Type::Tuple(
                ea.iter()
                    .zip(eb.iter())
                    .map(|(x, y)| Self::merge_branch_types(x, y))
                    .collect(),
            ),
            (Type::Ref(ia), Type::Ref(ib)) => Type::Ref(Box::new(Self::merge_branch_types(ia, ib))),
            (Type::MutRef(ia), Type::MutRef(ib)) => {
                Type::MutRef(Box::new(Self::merge_branch_types(ia, ib)))
            }
            _ => a.clone(),
        }
    }

    /// Subtyping counterpart to `types_compatible_with_projections`.
    /// Routes through `is_subtype` (which carries function-type
    /// variance + owned-to-ref coercion) after resolving projections
    /// on both sides. Used by `check_assignable` so an expected slot
    /// of `Vec[i64]` accepts an inferred `F.Mapped[i64]` that
    /// resolves to `Vec[i64]` through the impl table. Falls back to
    /// permissive when the projection remains unresolvable (see the
    /// rationale on `types_compatible_with_projections`).
    pub(super) fn is_subtype_with_projections(&self, super_ty: &Type, sub_ty: &Type) -> bool {
        let super_resolved = self.resolve_assoc_projections(super_ty);
        let sub_resolved = self.resolve_assoc_projections(sub_ty);
        if projection_unresolvable_with(&super_resolved, &sub_resolved) {
            return true;
        }
        // `impl Trait` slice 3 — caller-side opacity for return-position
        // existentials. An `expected: impl Trait, found: ConcreteWitness`
        // assignment is accepted when the witness implements the trait;
        // this is the "body's return-expr type satisfies the declared
        // trait" check at the body-tail position and the "call site
        // accepting an existential into an `impl Trait`-typed slot" path.
        // The reverse direction (`expected: Concrete, found: impl Trait`)
        // falls through to the structural rule below, which now rejects
        // the existential→concrete cross thanks to the existential arms
        // in `types_compatible`. Same-origin existentials are unified by
        // `types_compatible` directly.
        if let Type::Existential {
            trait_name,
            origin: super_origin,
            assoc_bindings,
            ..
        } = &super_resolved
        {
            if let Type::Existential {
                origin: sub_origin, ..
            } = &sub_resolved
            {
                return super_origin == sub_origin;
            }
            // An inline associated-type binding is an OBLIGATION on the
            // witness, not just caller-side sugar: `-> impl Src[Item = i64]`
            // promises every caller that `Item` is `i64`, and the caller now
            // types `make().get()` as `i64` on the strength of that promise.
            // A witness whose own `Item` is something else would make that a
            // lie, so it is not an acceptable witness (B-2026-08-22-4).
            return self.type_satisfies_bound(&sub_resolved, trait_name)
                && self
                    .existential_binding_mismatch(&sub_resolved, assoc_bindings)
                    .is_none();
        }
        is_subtype(&super_resolved, &sub_resolved)
    }

    /// First inline associated-type binding that the concrete witness
    /// `witness` contradicts, as `(assoc_name, promised, actual)`.
    ///
    /// Resolves the witness's own `Assoc` through the ordinary projection
    /// machinery — `resolve_assoc_projections` over an `AssocProjection`
    /// keyed on the witness's base name — so an impl-side generic
    /// (`impl[T] Src for Wrapper[T] { type Item = T; }`) is substituted
    /// exactly as it is everywhere else.
    ///
    /// FAILS OPEN in two cases, both deliberately: a witness with no base
    /// name to key on (a primitive, a closure), and a projection that stays
    /// unresolved (the witness is a generic parameter, or the impl declares
    /// no such associated type). Neither is evidence of a CONTRADICTION —
    /// reporting one would reject correct generic code — and the missing-
    /// associated-type case already has its own diagnostic at the impl.
    pub(super) fn existential_binding_mismatch(
        &self,
        witness: &Type,
        bindings: &[(String, Type)],
    ) -> Option<(String, Type, Type)> {
        if bindings.is_empty() {
            return None;
        }
        let (base, recv_args) = match witness {
            Type::Named { name, args } => (name.clone(), args.clone()),
            Type::Shared(name) => (name.clone(), Vec::new()),
            Type::Rc(inner) => ("Rc".to_string(), vec![(**inner).clone()]),
            Type::Arc(inner) => ("Arc".to_string(), vec![(**inner).clone()]),
            _ => return None,
        };
        for (assoc, promised) in bindings {
            let projection = Type::AssocProjection {
                param: base.clone(),
                assoc: assoc.clone(),
                args: Vec::new(),
                receiver_args: recv_args.clone(),
                trait_name: None,
            };
            let actual = self.resolved_now(&self.resolve_assoc_projections(&projection));
            if matches!(actual, Type::AssocProjection { .. } | Type::Error) {
                continue;
            }
            // An open literal (`0..3` is a `Range` of a literal not yet
            // given its width) is no contradiction when it can take the
            // promised type; [`Self::settle_existential_literals`] gives it
            // that type where the caller can write.
            if exprs::contains_type_var(&actual) {
                let mut subs = self.env.substitutions.clone();
                let mut const_subs = self.env.const_substitutions.clone();
                if inference::unify_types(promised, &actual, &mut subs, &mut const_subs) {
                    continue;
                }
            }
            // An associated type fixes a layout, as a generic argument
            // does: `Item = u8` is not met by an `i64` witness, though an
            // `i64` value may flow into a `u8` slot's check elsewhere.
            if !types::generic_arg_compatible(crate::ast::Variance::Invariant, promised, &actual) {
                return Some((assoc.clone(), promised.clone(), actual));
            }
        }
        None
    }

    /// Fix the open literals of a witness's associated types to what an
    /// inline binding promises: `-> impl Iterator[Item = i32] { 0..3 }`
    /// makes `0` and `3` `i32`s, as `let r: Range[i32] = 0..3` would. A
    /// witness whose type cannot take the promise is left as it is, for
    /// [`Self::existential_binding_mismatch`] to report.
    pub(super) fn settle_existential_literals(
        &mut self,
        witness: &Type,
        bindings: &[(String, Type)],
    ) {
        let witness = inference::resolve_type_var_top(witness, &self.env.substitutions);
        let (base, recv_args) = match witness {
            Type::Named { name, args } => (name.clone(), args.clone()),
            _ => return,
        };
        for (assoc, promised) in bindings {
            let projection = Type::AssocProjection {
                param: base.clone(),
                assoc: assoc.clone(),
                args: Vec::new(),
                receiver_args: recv_args.clone(),
                trait_name: None,
            };
            let actual = self.resolved_now(&self.resolve_assoc_projections(&projection));
            if !exprs::contains_type_var(&actual) {
                continue;
            }
            let mut subs = self.env.substitutions.clone();
            let mut const_subs = self.env.const_substitutions.clone();
            if inference::unify_types(promised, &actual, &mut subs, &mut const_subs) {
                self.env.substitutions = subs;
                self.env.const_substitutions = const_subs;
            }
        }
    }

    /// Record a concrete witness type flowing into the current function's
    /// return-position `impl Trait`. No-op unless (a) we're inside a function
    /// whose declared return is a return-position existential, (b) `expected`
    /// resolves to *that* existential (matched by `SpanKey` origin, so an
    /// unrelated `impl Trait`-typed slot doesn't contribute), and (c) `found`
    /// resolves to a concrete type (not another existential — an opaque
    /// re-return or same-origin self-return — and not a typevar / error /
    /// never sentinel). Feeds `check_impl_trait_single_witness`.
    fn note_return_impl_trait_witness(&mut self, expected: &Type, found: &Type, span: &Span) {
        // `SpanKey` is `Copy`; copy the origin out so the immutable borrow of
        // `self` is released before the `&mut` witness push below.
        let origin = match &self.current_return_impl_trait {
            Some((o, _)) => *o,
            None => return,
        };
        let exp = self.resolve_assoc_projections(expected);
        let Type::Existential {
            origin: exp_origin, ..
        } = &exp
        else {
            return;
        };
        if *exp_origin != origin {
            return;
        }
        let f = self.resolve_assoc_projections(found);
        // Skip non-concrete or sentinel witnesses: another existential (opaque
        // re-return), a diverging branch (`Never`), an error recovery, or a
        // not-yet-concrete generic — none of these is a *distinct concrete*
        // witness the single-witness rule should count, and counting them
        // would produce false positives on legitimate generic / divergent
        // bodies.
        if matches!(f, Type::Existential { .. } | Type::Error | Type::Never) {
            return;
        }
        // A generic witness (`VecIntoIter[T]` in `fn f[T]`) is written over
        // the function's own names, which each use of the existential
        // instantiates (B-2026-10-20-32). An unsolved variable is not yet a
        // witness, but it may be by the body's end: `0..3`'s literals take
        // their type when the body's literals default, so the witness is
        // kept and read again then (`check_impl_trait_single_witness`).
        self.return_impl_trait_witnesses
            .push((type_display(&f), *span, f));
    }

    /// End-of-body check for a return-position `impl Trait`: reject the
    /// function if two or more *distinct* concrete witness types flowed into
    /// its return. Per design.md § `impl Trait`, a
    /// return-position existential is "one concrete return per
    /// monomorphization"; a body returning `Fast` on one branch and `Slow` on
    /// another needs `dyn Trait` (P1-deferred), not `impl Trait`. Points the
    /// diagnostic at the second distinct witness — the branch that introduced
    /// the divergence. No-op unless `current_return_impl_trait` is set.
    fn check_impl_trait_single_witness(&mut self) {
        let Some((_, trait_name)) = self.current_return_impl_trait.clone() else {
            return;
        };
        let mut distinct: Vec<(String, Span, Type)> = Vec::new();
        let bindings = match self
            .current_return_type
            .as_ref()
            .map(|t| self.resolved_now(t))
        {
            Some(Type::Existential { assoc_bindings, .. }) => assoc_bindings,
            _ => Vec::new(),
        };
        let mut late_mismatches = Vec::new();
        for (_, span, raw) in &self.return_impl_trait_witnesses {
            // Read with the body's literals settled; a variable still open
            // here is no concrete witness.
            let ty = self.resolved_now(raw);
            if crate::typechecker::exprs::contains_type_var(&ty) {
                continue;
            }
            // A witness that was open when it flowed in was judged against
            // the inline bindings only as far as it could be then: judge
            // what its literals became (`[300].into_iter()` for an
            // `Item = u8` would otherwise default to `i64` unseen).
            if crate::typechecker::exprs::contains_type_var(raw) {
                if let Some((assoc, promised, actual)) =
                    self.existential_binding_mismatch(&ty, &bindings)
                {
                    late_mismatches.push((*span, assoc, promised, ty.clone(), actual));
                }
            }
            let name = type_display(&ty);
            if !distinct.iter().any(|(n, _, _)| *n == name) {
                distinct.push((name, *span, ty));
            }
        }
        // Publish the single witness for `lowering.rs` to rewrite the return
        // type with (B-2026-08-22-12). Runs before the `< 2` early return so
        // the contested case is POISONED rather than merely skipped: an origin
        // shared by two function bodies — an RPITIT trait method's declaration
        // span, reached once per impl — must not have a second, agreeing body
        // resurrect an entry the first, disagreeing one invalidated. Once
        // contested, always contested.
        let origin = self
            .current_return_impl_trait
            .as_ref()
            .map(|(o, _)| *o)
            .expect("current_return_impl_trait was matched above");
        if !self.impl_trait_contested_origins.contains(&origin) {
            match distinct.as_slice() {
                [(_, _, witness)] => {
                    // A second body under the same origin agreeing on the
                    // witness is fine; disagreeing poisons it.
                    match self.impl_trait_return_witnesses.get(&origin) {
                        Some(prev) if prev != witness => {
                            self.impl_trait_return_witnesses.remove(&origin);
                            self.impl_trait_contested_origins.insert(origin);
                        }
                        _ => {
                            self.impl_trait_return_witnesses
                                .insert(origin, witness.clone());
                        }
                    }
                }
                [] => {}
                _ => {
                    self.impl_trait_return_witnesses.remove(&origin);
                    self.impl_trait_contested_origins.insert(origin);
                }
            }
        }
        for (span, assoc, promised, found, actual) in late_mismatches {
            let msg = assoc_mismatch_message(&trait_name, &assoc, &promised, &found, &actual);
            self.type_error(msg, span, TypeErrorKind::TypeMismatch);
        }
        if distinct.len() < 2 {
            return;
        }
        let names: Vec<&str> = distinct.iter().map(|(n, _, _)| n.as_str()).collect();
        let second_span = distinct[1].1;
        self.type_error(
            format!(
                "error[E_IMPL_TRAIT_MULTIPLE_WITNESSES]: return-position `impl {trait_name}` \
                 must resolve to a single concrete type per monomorphization, but this function \
                 returns multiple: {}. An `impl Trait` return is an existential with one concrete \
                 witness. Make every branch return the same concrete type, or return \
                 `dyn {trait_name}` when the type must vary at run time (design.md § `dyn Trait`).",
                names.join(", "),
            ),
            second_span,
            TypeErrorKind::ImplTraitMultipleWitnesses,
        );
    }

    /// Is `t` a scalar a `ref`/`mut ref` binding reads through implicitly
    /// (B-2026-07-15-3)? Numeric + bool + char — the plain-`Copy` value
    /// kinds, matching arithmetic's existing auto-deref set.
    /// A value of type `found` flows into a `expected` slot, reading each
    /// `ref` to a `Copy` value or handle it holds at the top or in a tuple.
    fn reads_into(&mut self, expected: &Type, found: &Type) -> bool {
        match (expected, found) {
            (_, Type::Ref(inner) | Type::MutRef(inner))
                if !matches!(expected, Type::Ref(_) | Type::MutRef(_))
                    && self.reads_as_value(inner) =>
            {
                self.is_subtype_with_projections(expected, inner)
            }
            (Type::Tuple(es), Type::Tuple(fs)) if es.len() == fs.len() => es
                .iter()
                .zip(fs)
                .all(|(e, f)| self.reads_into(e, f) || self.is_subtype_with_projections(e, f)),
            _ => false,
        }
    }

    /// `Copy`, a handle, or an `Option` / tuple of those (§5.10, §6.1).
    /// A numeric method's argument fails to match its receiver type. In library
    /// mode a `ref` to the same Copy scalar reads as the value (§5.10), so
    /// `n.min(m)` with `m: ref i64` from `Map.get` checks.
    pub(super) fn numeric_arg_mismatch(&self, arg_ty: &Type, receiver: &Type) -> bool {
        if *arg_ty == Type::Error || arg_ty == receiver {
            return false;
        }
        // An argument widens losslessly into its parameter's type, as at any
        // other argument (design.md § Mixed-width operands: "At a binding or
        // an argument, the whole table applies"), so `best.max(a)` with
        // `best: i64` and `a: i32` reads `a` as an `i64` (B-2026-11-17-90).
        if types::numeric_widens_into(&self.resolved_now(arg_ty), receiver) {
            return false;
        }
        // A `ref` to a narrower scalar reads as its value and then widens,
        // as it does at a function's argument (`take_i64(x)` with
        // `x: ref i32`) and at an operator (`mx + x`): `mx.max(f)` over
        // `for (i, f) in flips.iter().enumerate()`, `mx` an `i64` whose
        // literal kept the default (kata 1375's Rust arm, B-2026-11-21-66).
        if let Type::Ref(inner) | Type::MutRef(inner) = self.resolved_now(arg_ty) {
            if Self::scalar_reads_as_value(&inner) && types::numeric_widens_into(&inner, receiver) {
                return false;
            }
        }
        if self.library_methods_from_source {
            if let Type::Ref(inner) | Type::MutRef(inner) = arg_ty {
                if **inner == *receiver && self.reads_as_value(inner) {
                    return false;
                }
            }
        }
        true
    }

    fn reads_as_value(&self, t: &Type) -> bool {
        match t {
            Type::Shared(_) => true,
            // A `shared` / `sync` enum, or a generic `shared` struct, is a
            // handle spelled `Type::Named` (B-2026-10-25-12).
            Type::Named { name, .. }
                if self
                    .env
                    .structs
                    .get(name)
                    .map(|i| i.is_shared || i.is_par)
                    .or_else(|| self.env.enums.get(name).map(|i| i.is_shared || i.is_par))
                    .unwrap_or(false) =>
            {
                true
            }
            Type::Tuple(ts) => ts.iter().all(|t| self.reads_as_value(t)),
            Type::Named { name, args } if name == "Option" => {
                args.iter().all(|t| self.reads_as_value(t))
            }
            _ => self.is_copy_type_during_check(t),
        }
    }

    /// [`Self::scalar_reads_as_value`], or a number literal's type that
    /// nothing has fixed yet: an item of `[1, 2, 3].iter()` read where a
    /// `fold` seed `(0, 0)` or `0` is held open is a number either way
    /// (B-2026-11-22-3).
    pub(super) fn number_reads_as_value(&self, t: &Type) -> bool {
        Self::scalar_reads_as_value(t) || self.unbound_literal_var(t).is_some()
    }

    pub(super) fn scalar_reads_as_value(t: &Type) -> bool {
        matches!(
            t,
            Type::Int(_) | Type::UInt(_) | Type::Float(_) | Type::Bool | Type::Char
        )
    }

    /// B-2026-09-28-73 — one side is the erased receiver type `G` of the
    /// enclosing `impl[..] G[..]` and the other is `G[args]` compatible with
    /// that impl's target: the two spell the same type. Covers `return self`
    /// from `-> G[T]` and `return G.Y` from `-> Self`. Only a generic impl
    /// sets the target (see `check_impl_block`), so inside a concrete
    /// `impl G[i64]` nothing changes.
    fn erased_impl_self_matches(&self, expected: &Type, found: &Type) -> bool {
        let Some(Type::Named {
            name: target,
            args: target_args,
        }) = &self.current_impl_target
        else {
            return false;
        };
        let erased =
            |t: &Type| matches!(t, Type::Named { name, args } if name == target && args.is_empty());
        let full = |t: &Type| match t {
            Type::Named { name, args } if name == target && args.len() == target_args.len() => args
                .iter()
                .zip(target_args)
                .all(|(a, b)| types_compatible(a, b)),
            _ => false,
        };
        (erased(expected) && full(found)) || (full(expected) && erased(found))
    }

    /// B-2026-10-01-53. Bind `var` to `to` when `var` is one of the
    /// variables `freshen_unsolved_scrutinee_params` minted, still unsolved,
    /// and `to` is concrete. Returns whether it bound.
    pub(super) fn solve_freshened_scrutinee_var(&mut self, var: &Type, to: &Type) -> bool {
        let Type::TypeVar(id) = inference::resolve_type_var_top(var, &self.env.substitutions)
        else {
            return false;
        };
        if !self.freshened_scrutinee_vars.contains(&id)
            || matches!(to, Type::Error | Type::Never)
            || exprs::contains_type_var(to)
        {
            return false;
        }
        self.env.substitutions.insert(id, to.clone());
        true
    }

    /// `.collect()` or `.cloned().collect()` when `found` is a library
    /// iterator whose items are `expected`'s `Vec` element, or borrow it.
    /// Whether `found` is a `Result[T, E]` where `expected` is `Option[T]`,
    /// so `.ok()` gives the wanted value (B-2026-10-12-6).
    pub(crate) fn result_where_option_wanted(&self, expected: &Type, found: &Type) -> bool {
        let subs = &self.env.substitutions;
        let expected = inference::resolve_type_var_top(expected, subs);
        let found = inference::resolve_type_var_top(found, subs);
        match (&expected, &found) {
            (Type::Named { name: o, args: oa }, Type::Named { name: r, args: ra })
                if o == "Option" && r == "Result" && oa.len() == 1 && ra.len() == 2 =>
            {
                inference::resolve_type_var_top(&oa[0], subs)
                    == inference::resolve_type_var_top(&ra[0], subs)
            }
            _ => false,
        }
    }

    /// The `Item` of `found` when it is a library iterator (one the
    /// library's Kāra source declares), resolved.
    pub(super) fn library_iter_item_type(&self, found: &Type) -> Option<Type> {
        if !self.library_methods_from_source {
            return None;
        }
        let Type::Named { name, args } = found else {
            return None;
        };
        if name == "Vec" {
            return None;
        }
        let item = self.resolve_assoc_projections(&Type::AssocProjection {
            param: name.clone(),
            assoc: "Item".to_string(),
            args: Vec::new(),
            receiver_args: args.clone(),
            trait_name: None,
        });
        match inference::resolve_type_var_top(&item, &self.env.substitutions) {
            Type::AssocProjection { .. } => None,
            t => Some(t),
        }
    }

    /// What turns an iterator of `item` into a `Vec[elem]`: `.collect()`,
    /// `.cloned().collect()` for borrowed items, and an owned copy of each
    /// piece for `Str` items where `String` ones are wanted.
    fn collect_suffix(&self, item: &Type, elem: &Type) -> Option<&'static str> {
        let subs = &self.env.substitutions;
        let elem = inference::resolve_type_var_top(elem, subs);
        match item {
            Type::Ref(t) if inference::resolve_type_var_top(t, subs) == elem => {
                Some(".cloned().collect()")
            }
            t if *t == elem => Some(".collect()"),
            Type::Named { name, args } if name == "StringSlice" && args.is_empty() => {
                (elem == Type::Str).then_some(".map(|p| p.to_string()).collect()")
            }
            _ => None,
        }
    }

    /// `.collect()` or `.cloned().collect()` when `found` is a library
    /// iterator whose items are `expected`'s `Vec` element, or borrow it.
    fn collect_fix_for(&self, expected: &Type, found: &Type) -> Option<&'static str> {
        let expected = match expected {
            Type::Ref(t) => t,
            t => t,
        };
        let Type::Named {
            name: vec,
            args: elem,
        } = expected
        else {
            return None;
        };
        if vec != "Vec" || elem.len() != 1 {
            return None;
        }
        let item = self.library_iter_item_type(found)?;
        self.collect_suffix(&item, &elem[0])
    }

    /// The element type as source spells it in a `Vec[..]` annotation.
    fn vec_elem_source(t: &Type) -> String {
        match t {
            Type::Named { name, args } if name == "StringSlice" && args.is_empty() => {
                "Str".to_string()
            }
            Type::Ref(t) => format!("ref {}", Self::vec_elem_source(t)),
            t => type_display(t),
        }
    }

    /// Note `let name = value` with no annotation: an iterator bound here
    /// may be fixed into a `Vec` at its first use as one.
    pub(super) fn note_iter_let(&mut self, name: &str, name_span: Span, value: &Span, ty: &Type) {
        if self.library_iter_item_type(ty).is_none() {
            self.iter_lets.remove(name);
            return;
        }
        self.iter_lets.insert(
            name.to_string(),
            IterLet {
                ty: ty.clone(),
                name: name_span,
                init: *value,
                used: false,
                want: None,
            },
        );
    }

    /// The [`IterLet`] `object` reads, when it is a bare name bound to one.
    pub(super) fn iter_let_of(&self, object: &Expr, ty: &Type) -> Option<String> {
        let ExprKind::Identifier(n) = &object.kind else {
            return None;
        };
        let rec = self.iter_lets.get(n.as_str())?;
        (rec.ty == *ty).then(|| n.clone())
    }

    /// Report `message` at `span`, a use of the iterator binding `name` as
    /// a `Vec` (of `elem`, when the use says), and note the use: the end of
    /// the function offers the fix that collects it where it is bound
    /// ([`Self::offer_iter_let_fixes`]). Returns false, reporting nothing,
    /// when no collect fits.
    pub(super) fn report_iter_let_use(
        &mut self,
        name: &str,
        elem: Option<&Type>,
        message: String,
        span: Span,
        kind: TypeErrorKind,
    ) -> bool {
        let Some(rec) = self.iter_lets.get(name) else {
            return false;
        };
        let Some(item) = self.library_iter_item_type(&rec.ty) else {
            return false;
        };
        let elem = elem.cloned().unwrap_or_else(|| item.clone());
        if self.collect_suffix(&item, &elem).is_none() {
            return false;
        }
        if let Some(rec) = self.iter_lets.get_mut(name) {
            rec.used = true;
            if elem != item {
                rec.want = Some(elem);
            }
        }
        self.type_error(
            format!(
                "{message}\n  `{name}` is an iterator, bound without collecting it into \
                 a `Vec`"
            ),
            span,
            kind,
        );
        true
    }

    /// For each iterator binding of the function just checked that is used
    /// as a `Vec`: the fix that collects it where it is bound, `.collect()`
    /// (or its kin) on the initializer and `: Vec[T]` on the name.
    /// Note `let name = value` with no annotation: a string-literal value
    /// makes it a `String`, which a later use as a `Str` cannot see.
    pub(super) fn note_str_lit_let(
        &mut self,
        name: &str,
        name_span: Span,
        value: &Expr,
        ty: &Type,
    ) {
        if *ty == Type::Str && str_literal_value(value) {
            self.str_lit_lets.insert(
                name.to_string(),
                StrLitLet {
                    name: name_span,
                    literal_only: true,
                    uses: Vec::new(),
                },
            );
        } else {
            self.str_lit_lets.remove(name);
        }
    }

    /// `name = value`: a value other than a string literal means `: Str`
    /// alone no longer fixes the binding.
    pub(super) fn note_str_lit_assign(&mut self, target: &Expr, value: &Expr) {
        if let ExprKind::Identifier(n) = &target.kind {
            if !str_literal_value(value) {
                if let Some(rec) = self.str_lit_lets.get_mut(n.as_str()) {
                    rec.literal_only = false;
                }
            }
        }
    }

    /// At the end of a function, say at each use of a string-literal
    /// binding as a `Str` why it is a `String`, and, when it only ever holds
    /// literals, offer `: Str` on the `let` with the first use.
    pub(super) fn explain_str_lit_lets(&mut self) {
        let recs: Vec<(String, StrLitLet)> = self
            .str_lit_lets
            .drain()
            .filter(|(_, r)| !r.uses.is_empty())
            .collect();
        for (name, rec) in recs {
            let fix = rec.literal_only.then(|| FixIt {
                span: Span {
                    line: rec.name.line,
                    column: rec.name.column + rec.name.length,
                    offset: rec.name.offset + rec.name.length,
                    length: 0,
                },
                replacement: ": Str".to_string(),
            });
            let because = format!(
                ": `{name}` (bound at {}:{}) is a `String`, because a string literal with no \
                 expected type is one (design.md § String literals)",
                rec.name.line, rec.name.column
            );
            for (i, at) in rec.uses.iter().enumerate() {
                let Some(e) = self.errors.get_mut(*at) else {
                    continue;
                };
                e.message.push_str(&because);
                if rec.literal_only {
                    self.str_retyped_uses.insert(SpanKey::from_span(&e.span));
                    e.message.push_str(&format!("; declare it `{name}: Str`"));
                    if i == 0 {
                        e.fix_it = fix.clone();
                    }
                }
            }
        }
    }

    /// Note `let name = [..]` with no annotation: a list literal makes it a
    /// `Vec`, which a later use as an `Array` cannot see.
    pub(super) fn note_list_lit_let(&mut self, name: &str, name_span: Span, value: &Expr) {
        match &value.kind {
            ExprKind::ArrayLiteral(items) if !items.is_empty() => {
                self.list_lit_lets.insert(
                    name.to_string(),
                    ListLitLet {
                        name: name_span,
                        shape: ListShape::of(items),
                        literal_only: true,
                        uses: Vec::new(),
                        want: None,
                        copy_of: None,
                    },
                );
            }
            // `let b = a` of another such binding: the same literal's `Vec`
            // under a second name, `a` the one to declare (kata 2851).
            ExprKind::Identifier(src) if src != name => {
                let root = self.list_lit_lets.get(src.as_str()).map(|r| {
                    (
                        r.copy_of.clone().unwrap_or_else(|| src.clone()),
                        r.name,
                        r.shape.clone(),
                    )
                });
                match root {
                    Some((root, root_span, shape)) => {
                        self.list_lit_lets.insert(
                            name.to_string(),
                            ListLitLet {
                                name: root_span,
                                shape,
                                literal_only: true,
                                uses: Vec::new(),
                                want: None,
                                copy_of: Some(root),
                            },
                        );
                    }
                    None => {
                        self.list_lit_lets.remove(name);
                    }
                }
            }
            _ => {
                self.list_lit_lets.remove(name);
            }
        }
    }

    /// Note `let name = Vec.new()` / `Vec.with_capacity(n)` (or a
    /// `VecDeque`'s) with no annotation: its element type comes from what
    /// is pushed, and a use that wants another one offers the annotation.
    pub(super) fn note_open_collection_let(&mut self, name: &str, name_span: Span, value: &Expr) {
        let open = matches!(&value.kind, ExprKind::Call { callee, .. }
            if matches!(&callee.kind, ExprKind::Path { segments, .. }
                if segments.len() == 2
                    && (segments[0] == "Vec" || segments[0] == "VecDeque")
                    && (segments[1] == "new" || segments[1] == "with_capacity")));
        if open {
            self.open_collection_lets
                .insert(name.to_string(), name_span);
        } else {
            self.open_collection_lets.remove(name);
        }
        let str_lit = |e: &Expr| matches!(e.kind, ExprKind::StringLit(_));
        let str_list = match &value.kind {
            ExprKind::ArrayLiteral(items) => !items.is_empty() && items.iter().all(str_lit),
            ExprKind::Call { callee, args } => {
                matches!(&callee.kind, ExprKind::Path { segments, .. }
                    if segments.len() == 2 && segments[0] == "Vec" && segments[1] == "filled")
                    && args.len() == 2
                    && str_lit(&args[1].value)
            }
            _ => false,
        };
        if str_list {
            self.str_list_lets.insert(name.to_string(), name_span);
        } else {
            self.str_list_lets.remove(name);
        }
    }

    /// Note a function result that reads a list of string literals: the
    /// `str_list_results` entry for its span.
    pub(super) fn note_str_list_result(&mut self, result: &Expr) {
        let mut root = result;
        while let ExprKind::MethodCall { object, .. }
        | ExprKind::Index { object, .. }
        | ExprKind::FieldAccess { object, .. }
        | ExprKind::TupleIndex { object, .. } = &root.kind
        {
            root = object;
        }
        let str_lit = |e: &Expr| matches!(e.kind, ExprKind::StringLit(_));
        let holds_str_lit = |e: &Expr| {
            str_lit(e) || matches!(&e.kind, ExprKind::Tuple(items) if items.iter().any(str_lit))
        };
        let entry = match &root.kind {
            ExprKind::Identifier(name) if !std::ptr::eq(root, result) => Some(name.clone()),
            ExprKind::ArrayLiteral(items)
                if !items.is_empty() && items.iter().all(holds_str_lit) =>
            {
                None
            }
            _ => return,
        };
        self.str_list_results
            .insert(SpanKey::from_span(&result.span), entry);
    }

    /// `name = value`: another value may have another length, so `: Array`
    /// alone no longer fixes the binding, unless the value is an `Array`
    /// itself, whose type carries its length (`result = multiply(result,
    /// step)` returning the `Array` the literal is meant to be, kata 1137).
    pub(super) fn note_list_lit_assign(&mut self, target: &Expr, value_ty: &Type) {
        let array = matches!(
            inference::resolve_type_var_top(value_ty, &self.env.substitutions),
            Type::Array { .. }
        );
        if let ExprKind::Identifier(n) = &target.kind {
            if let Some(rec) = self.list_lit_lets.get_mut(n.as_str()) {
                rec.literal_only &= array;
            }
        }
    }

    /// Whether `found`, a list literal's `Vec` of the given shape, is the
    /// `Array` `want` written without its annotation: the same lengths at
    /// every level, and the same element type (or an open literal) inside.
    fn list_shape_is_array(&self, want: &Type, found: &Type, shape: &ListShape) -> bool {
        let want = inference::resolve_type_var_top(want, &self.env.substitutions);
        let found = inference::resolve_type_var_top(found, &self.env.substitutions);
        let (
            Type::Array {
                element,
                size: ConstArg::Literal(n),
            },
            Type::Named { name, args },
        ) = (&want, &found)
        else {
            return false;
        };
        if name != "Vec" || args.len() != 1 || usize::try_from(*n).ok() != Some(shape.len) {
            return false;
        }
        let elem_now = inference::resolve_type_var_top(&args[0], &self.env.substitutions);
        match (&shape.inner, element.as_ref()) {
            (Some(inner), Type::Array { .. }) => {
                self.list_shape_is_array(element, &elem_now, inner)
            }
            _ => elem_now == **element || matches!(elem_now, Type::TypeVar(_)),
        }
    }

    /// At the end of a function, say at each use of a list-literal binding
    /// as an `Array` of its length why it is a `Vec`, and, when it only ever
    /// holds that literal, offer `: Array[T, N]` on the `let` with the first
    /// use (B-2026-11-10-47).
    pub(super) fn explain_list_lit_lets(&mut self) {
        let all: FxHashMap<String, ListLitLet> = std::mem::take(&mut self.list_lit_lets);
        let mut recs: Vec<(String, ListLitLet)> = all
            .iter()
            .filter(|(_, r)| !r.uses.is_empty())
            .map(|(n, r)| (n.clone(), r.clone()))
            .collect();
        recs.sort_by_key(|(_, r)| r.uses.first().map(|(at, _)| *at));
        // One `: Array[T, N]` for a literal, however many names use it.
        let mut fixed: FxHashSet<usize> = FxHashSet::default();
        for (name, mut rec) in recs {
            let Some(want) = rec.want.as_ref().map(type_display) else {
                continue;
            };
            // A copy is declared through the binding it copies, which must
            // itself hold only the literal.
            let copy = rec.copy_of.clone();
            if let Some(root) = &copy {
                rec.literal_only &= all.get(root.as_str()).is_none_or(|r| r.literal_only);
            }
            let declared = copy.clone().unwrap_or_else(|| name.clone());
            let fix = rec.literal_only.then(|| FixIt {
                span: Span {
                    line: rec.name.line,
                    column: rec.name.column + rec.name.length,
                    offset: rec.name.offset + rec.name.length,
                    length: 0,
                },
                replacement: format!(": {want}"),
            });
            let held = match &copy {
                Some(root) => format!(": `{name}` holds `{root}`, and `{root}`"),
                None => format!(": `{name}`"),
            };
            let because = format!(
                "{held} (bound at {}:{}) is a `Vec`, because a list literal with no \
                 expected type is one (design.md § Collection literals)",
                rec.name.line, rec.name.column
            );
            let mut seen = FxHashSet::default();
            let uses: Vec<usize> = rec
                .uses
                .iter()
                .filter(|(at, key)| {
                    self.errors
                        .get(*at)
                        .is_some_and(|e| SpanKey::from_span(&e.span) == *key)
                        && seen.insert(*at)
                })
                .map(|(at, _)| *at)
                .collect();
            for (i, at) in uses.iter().enumerate() {
                let Some(e) = self.errors.get_mut(*at) else {
                    continue;
                };
                e.message.push_str(&because);
                if rec.literal_only {
                    e.message
                        .push_str(&format!("; declare it `{declared}: {want}`"));
                    if i == 0 && fixed.insert(rec.name.offset) {
                        e.fix_it = fix.clone();
                    }
                }
            }
        }
    }

    pub(super) fn offer_iter_let_fixes(&mut self) {
        let mut recs: Vec<(String, IterLet)> =
            self.iter_lets.drain().filter(|(_, r)| r.used).collect();
        recs.sort_by_key(|(_, r)| r.name.offset);
        for (name, rec) in recs {
            let Some(item) = self.library_iter_item_type(&rec.ty) else {
                continue;
            };
            let elem = rec.want.clone().unwrap_or_else(|| item.clone());
            let Some(suffix) = self.collect_suffix(&item, &elem) else {
                continue;
            };
            let vec = format!("Vec[{}]", Self::vec_elem_source(&elem));
            self.type_error_with_fix_it(
                format!(
                    "`{name}` is used as a `{vec}`: collect the iterator into one with \
                     `{suffix}`"
                ),
                // On the initializer, as `karac check` reports it; the
                // edit inserts after it (B-2026-11-19-114: a zero-width
                // span here was where kara-lsp put the squiggle).
                rec.init,
                TypeErrorKind::TypeMismatch,
                FixIt {
                    span: Span {
                        offset: rec.init.offset + rec.init.length,
                        length: 0,
                        ..rec.init
                    },
                    replacement: suffix.to_string(),
                },
            );
            self.type_error_with_fix_it(
                format!("`{name}` is used as a `{vec}`: declare it as one"),
                rec.name,
                TypeErrorKind::TypeMismatch,
                FixIt {
                    span: Span {
                        line: rec.name.line,
                        column: rec.name.column + rec.name.length,
                        offset: rec.name.offset + rec.name.length,
                        length: 0,
                    },
                    replacement: format!(": {vec}"),
                },
            );
        }
    }

    /// B-2026-10-20-1 — a tuple literal checked against a tuple slot whose
    /// check inferred it first (`v.push(("a", "b"))` on a `Vec[(Str, Str)]`,
    /// a generic argument): each string literal under a `Str` slot is a
    /// `Str`, as a bare one is. Taken only when every other element already
    /// has its slot's type, so nothing else is accepted that was not before.
    /// A tuple or collection literal synthesised with a string literal
    /// where its slot wants a `Str` view takes the slot's type, its literals
    /// with it, nested literals included (B-2026-10-20-1, B-2026-10-20-6).
    /// Any other difference leaves it as it is.
    fn retype_literal(&mut self, expected: &Type, found: &Type, span: Span) -> bool {
        let want = inference::resolve_type_var_top(expected, &self.env.substitutions);
        let want = match want {
            Type::Ref(inner) => *inner,
            t => t,
        };
        let key = SpanKey::from_span(&span);
        // The element types each side gives the literal's parts, one per part.
        let (id, pairs) = match (found, &want) {
            (Type::Tuple(fs), Type::Tuple(es)) => {
                let Some((id, elems)) = self.tuple_literal_spans.get(&key).cloned() else {
                    return false;
                };
                if es.len() != fs.len() || elems.len() != fs.len() {
                    return false;
                }
                let pairs: Vec<(Type, Type, Span)> = es
                    .iter()
                    .zip(fs)
                    .zip(elems)
                    .map(|((e, f), at)| (e.clone(), f.clone(), at))
                    .collect();
                (id, pairs)
            }
            (
                Type::Named {
                    name: fname,
                    args: fa,
                },
                Type::Named {
                    name: ename,
                    args: ea,
                },
            ) if fname == ename && fa.len() == 1 && ea.len() == 1 => {
                let Some((id, kind, elems)) = self.collection_literal_spans.get(&key).cloned()
                else {
                    return false;
                };
                if kind != fname.as_str() {
                    return false;
                }
                let pairs = elems
                    .into_iter()
                    .map(|at| (ea[0].clone(), fa[0].clone(), at))
                    .collect();
                (id, pairs)
            }
            _ => return false,
        };
        let mut retype = Vec::new();
        let mut retype_ints = Vec::new();
        for (e, f, at) in pairs {
            let e = inference::resolve_type_var_top(&e, &self.env.substitutions);
            if e == f {
                continue;
            }
            let key = SpanKey::from_span(&at);
            match (&f, &e) {
                // core-semantics §5.10: a `ref` to a `Copy` value is read as
                // the value in an element of a literal, so `[p]` for a
                // `Vec[i64]` with `p: ref i64` builds a `Vec[i64]`
                // (B-2026-10-22-6).
                (Type::Ref(inner) | Type::MutRef(inner), value)
                    if self.library_methods_from_source
                        && **inner == *value
                        && self.reads_as_value(inner) => {}
                (Type::Str, view) if exprs::is_str_view(view) => {
                    let Some(lit) = self.string_literal_spans.get(&key).copied() else {
                        return false;
                    };
                    retype.push((at, lit, e.clone()));
                }
                // An integer literal in a slot of another integer type takes
                // it, as a bare one does (B-2026-11-04-82).
                (Type::Int(_) | Type::UInt(_), Type::Int(_) | Type::UInt(_)) => {
                    let Some((nodes, value)) = self.int_literal_spans.get(&key).cloned() else {
                        return false;
                    };
                    if !self.check_int_literal_fits(value, &e, &at, None) {
                        return false;
                    }
                    retype_ints.push((nodes, e.clone()));
                }
                (Type::Tuple(_), Type::Tuple(_)) | (Type::Named { .. }, Type::Named { .. })
                    if self.tuple_literal_spans.contains_key(&key)
                        || self.collection_literal_spans.contains_key(&key) =>
                {
                    if !self.retype_literal(&e, &f, at) {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        for (at, lit, view) in retype {
            self.record_expr_type(&at, &view);
            self.record_node_type(lit, &view);
        }
        let ints = !retype_ints.is_empty();
        for (nodes, t) in retype_ints {
            for (at, id) in nodes {
                self.record_expr_type(&at, &t);
                self.record_node_type(id, &t);
            }
        }
        if ints {
            self.retyped_int_literal = Some((SpanKey::from_span(&span), want.clone()));
        }
        self.record_expr_type(&span, &want);
        self.record_node_type(id, &want);
        true
    }

    /// core-semantics.md §5.10 and §4.1: a parameter of a `Copy` type
    /// reads the same whether it is lent or copied, so `Fn(ref i64) -> i64`
    /// and `Fn(i64) -> i64` are the same function type. A generic `Fn(V)`
    /// borrows its bare `V` (D5), so at `V = i64` it is `Fn(ref i64)`, and a
    /// `fn neg(x: i64)` serves it (B-2026-10-20-13).
    fn copy_params_agree(&self, expected: &Type, found: &Type) -> bool {
        let resolve = |t: &Type| {
            inference::resolve_type_vars(
                t,
                &self.env.substitutions,
                &std::collections::HashMap::new(),
                &self.env.const_substitutions,
                &std::collections::HashMap::new(),
            )
        };
        let (mut want, mut have) = (resolve(expected), resolve(found));
        if let (Type::Ref(w), Type::Ref(h)) = (&want, &have) {
            (want, have) = (w.as_ref().clone(), h.as_ref().clone());
        }
        let (Some((wp, wr, w_once)), Some((hp, hr, h_once))) = (fn_parts(&want), fn_parts(&have))
        else {
            return false;
        };
        if wp.len() != hp.len() {
            return false;
        }
        // Each pair where one side lends a `Copy` value the other copies
        // compares the value types.
        let mut read = false;
        let (mut wp2, mut hp2) = (Vec::new(), Vec::new());
        for (w, h) in wp.iter().zip(hp) {
            match (w, h) {
                (Type::Ref(x), h)
                    if !matches!(h, Type::Ref(_)) && self.is_copy_type_during_check(h) =>
                {
                    read = true;
                    wp2.push(x.as_ref().clone());
                    hp2.push(h.clone());
                }
                (w, Type::Ref(x))
                    if !matches!(w, Type::Ref(_)) && self.is_copy_type_during_check(w) =>
                {
                    read = true;
                    wp2.push(w.clone());
                    hp2.push(x.as_ref().clone());
                }
                _ => {
                    wp2.push(w.clone());
                    hp2.push(h.clone());
                }
            }
        }
        let rebuild = |params: Vec<Type>, ret: &Type, once: bool| {
            let return_type = Box::new(ret.clone());
            if once {
                Type::OnceFunction {
                    cross_task: Default::default(),
                    params,
                    return_type,
                }
            } else {
                Type::Function {
                    cross_task: Default::default(),
                    params,
                    return_type,
                }
            }
        };
        read && types::is_subtype(&rebuild(wp2, wr, w_once), &rebuild(hp2, hr, h_once))
    }

    /// `ty` when it names a type parameter of the enclosing item (rigid in
    /// its body), not one a call is solving.
    fn rigid_param(&self, ty: &Type) -> Option<String> {
        // B-2026-11-19-43: a projection of the item's own parameter
        // (`I.Item` under `I: Iterator`) is as rigid as the parameter, unless
        // a `where I.Item = T` equality fixes it. It unified with anything,
        // so `let s: bool = x` with `x: I.Item` checked and the instance
        // failed as invalid MIR.
        if let Type::AssocProjection {
            param,
            assoc,
            args,
            receiver_args,
            ..
        } = ty
        {
            let fixed = self
                .enclosing_assoc_eqs
                .keys()
                .any(|(p, a, _)| p == param && a == assoc);
            return (param != "Self"
                && args.is_empty()
                && receiver_args.is_empty()
                && self.enclosing_bounds.contains_key(param)
                && !fixed)
                .then(|| type_display(ty));
        }
        let name = self.type_param_name(ty)?;
        (name != "Self" && self.enclosing_bounds.contains_key(name)).then(|| name.clone())
    }

    /// Where `a` and `b` put a rigid parameter of the enclosing item against
    /// a concrete type, at the same place in both: that parameter and the
    /// concrete type.
    fn rigid_mismatch(&self, a: &Type, b: &Type) -> Option<(String, Type)> {
        // A found value whose whole type is the parameter is a `T`. Inside
        // a found type, a parameter may be a callee's that no argument
        // solved (`None` is an `Option[T]` of `Option`'s `T`), so only the
        // expected side is read there.
        if let Some(p) = self.rigid_param(b) {
            return self.is_concrete(a).then(|| (p, a.clone()));
        }
        self.rigid_expected(a, b)
    }

    fn rigid_expected(&self, a: &Type, b: &Type) -> Option<(String, Type)> {
        if let Some(p) = self.rigid_param(a) {
            return self.is_concrete(b).then(|| (p, b.clone()));
        }
        let pairs = |xs: &[Type], ys: &[Type]| {
            (xs.len() == ys.len())
                .then(|| {
                    xs.iter()
                        .zip(ys)
                        .find_map(|(x, y)| self.rigid_expected(x, y))
                })
                .flatten()
        };
        match (a, b) {
            (Type::Named { name: n, args: xs }, Type::Named { name: m, args: ys }) if n == m => {
                pairs(xs, ys)
            }
            (Type::Tuple(xs), Type::Tuple(ys)) => pairs(xs, ys),
            (Type::Ref(x), Type::Ref(y)) | (Type::MutRef(x), Type::MutRef(y)) => {
                self.rigid_expected(x, y)
            }
            (Type::Array { element: x, .. }, Type::Array { element: y, .. })
            | (Type::Slice { element: x, .. }, Type::Slice { element: y, .. }) => {
                self.rigid_expected(x, y)
            }
            _ => None,
        }
    }

    /// A type with nothing left to solve and no type parameter in it.
    fn is_concrete(&self, ty: &Type) -> bool {
        match ty {
            Type::Int(_)
            | Type::UInt(_)
            | Type::Float(_)
            | Type::Bool
            | Type::Char
            | Type::Str
            | Type::Unit => true,
            Type::Tuple(ts) => ts.iter().all(|t| self.is_concrete(t)),
            Type::Ref(t) | Type::MutRef(t) => self.is_concrete(t),
            Type::Array { element, .. } | Type::Slice { element, .. } => self.is_concrete(element),
            // A name may be a callee's parameter no argument solved (a
            // trait method's `Rhs`), so only a declared type counts.
            Type::Named { name, args } => {
                name != "Self"
                    && !self.enclosing_bounds.contains_key(name)
                    && self.is_known_type_name(name)
                    && args.iter().all(|t| self.is_concrete(t))
            }
            _ => false,
        }
    }

    /// B-2026-11-02-13: a value whose `dyn` types lack `+ CrossTask` where
    /// the slot's have it (`Vec[dyn Handler]` into `Vec[dyn Handler +
    /// CrossTask]`, the first thing a 0.8.0 program meets in 0.8.1) is
    /// refused naming the marker, with the fix-it at the value's own
    /// declaration when it is a local. A plain `dyn` does not become a
    /// marked one: nothing checked the value coerced into it (core
    /// semantics §6.3).
    fn refuse_missing_dyn_marker(&mut self, expected: &Type, found: &Type, span: Span) -> bool {
        fn mark(t: &Type) -> Type {
            match t {
                Type::Dyn {
                    trait_name,
                    args,
                    assoc,
                    clause,
                    ..
                } => Type::Dyn {
                    trait_name: trait_name.clone(),
                    args: args.iter().map(mark).collect(),
                    assoc: assoc.iter().map(|(n, t)| (n.clone(), mark(t))).collect(),
                    cross_task: true,
                    clause: clause.clone(),
                },
                Type::Named { name, args } => Type::Named {
                    name: name.clone(),
                    args: args.iter().map(mark).collect(),
                },
                Type::Tuple(ts) => Type::Tuple(ts.iter().map(mark).collect()),
                Type::Ref(i) => Type::Ref(Box::new(mark(i))),
                Type::MutRef(i) => Type::MutRef(Box::new(mark(i))),
                t => t.clone(),
            }
        }
        let marked = mark(found);
        if marked == *found || !self.is_subtype_with_projections(expected, &marked) {
            return false;
        }
        let msg = format!(
            "expected '{}', found '{}': a `dyn` type without `+ CrossTask` does not become one \
             with it, since nothing checked that the value behind it may cross tasks (core \
             semantics §6.3)\nhelp: write `+ CrossTask` on the `dyn` where the value's type is \
             declared, so that each value coerced into it is checked",
            type_display(expected),
            type_display(found),
        );
        let fix = self
            .local_ident_uses
            .get(&SpanKey::from_span(&span))
            .and_then(|n| self.current_fn_fn_markers.get(n))
            .map(|at| FixIt {
                span: *at,
                replacement: " + CrossTask".to_string(),
            });
        match fix {
            Some(f) => self.type_error_with_fix_it(msg, span, TypeErrorKind::TypeMismatch, f),
            None => {
                self.type_error_with_types(msg, span, TypeErrorKind::TypeMismatch, expected, found)
            }
        }
        true
    }

    /// Whether `t` names a type parameter that is a callee's own, not yet
    /// solved by its call and named back for a closure's check (`map`'s `U`),
    /// rather than a rigid parameter of the enclosing item or `Self`. A
    /// literal checked against one stays open for the call's unification
    /// (B-2026-11-08-86).
    pub(super) fn names_open_callee_param(&self, t: &Type) -> bool {
        let mut names = Vec::new();
        expr_method_call::collect_type_param_names(t, &mut names);
        !names.is_empty()
            && names
                .iter()
                .all(|n| n != "Self" && !self.enclosing_bounds.contains_key(n))
    }

    /// The bare parameter (and where its `own ` goes) that the local named
    /// at `span` was bound out of, when `span` is such a local's use.
    /// The end of the initializer of the `let mut` view the identifier at
    /// `span` names ([`Self::core_let_mut_views`]): where its `.clone()`
    /// goes, so the writes the `mut` is for act on the copy.
    fn let_mut_view_init_at(&self, span: Span) -> Option<(String, Span)> {
        let id = self
            .resolve_result
            .resolutions
            .get(&SpanKey::from_span(&span))?;
        let sym = self.resolve_result.symbol_table.get_symbol(*id);
        if sym.span.offset == span.offset || sym.name.len() != span.length {
            return None;
        }
        let (end, depth) = *self.core_let_mut_views.get(sym.name.as_str())?;
        (self.local_scope.depth_of(&sym.name) == Some(depth)).then(|| (sym.name.clone(), end))
    }

    /// The name an identifier at `span` uses and where that binding is
    /// introduced (line, column), when it is a use rather than the binding.
    fn named_binding_at(&self, span: Span) -> Option<(String, usize, usize)> {
        let id = self
            .resolve_result
            .resolutions
            .get(&SpanKey::from_span(&span))?;
        let sym = self.resolve_result.symbol_table.get_symbol(*id);
        (sym.span.offset != span.offset).then(|| (sym.name.clone(), sym.span.line, sym.span.column))
    }

    /// The offset at which the name an identifier at `span` uses is bound.
    fn binding_offset_at(&self, span: Span) -> Option<usize> {
        let id = self
            .resolve_result
            .resolutions
            .get(&SpanKey::from_span(&span))?;
        let sym = self.resolve_result.symbol_table.get_symbol(*id);
        (sym.span.offset != span.offset).then_some(sym.span.offset)
    }

    /// Whether the enclosing item bounds type parameter `name` by `Clone`
    /// (or `Copy`), directly or through a supertrait.
    fn type_param_bounded_by_clone(&self, name: &str) -> bool {
        self.enclosing_bounds.get(name).is_some_and(|bounds| {
            bounds.iter().any(|b| {
                b.path.last().is_some_and(|t| {
                    t == "Clone"
                        || t == "Copy"
                        || self
                            .env
                            .supertrait_closure_traits(t)
                            .iter()
                            .any(|s| s == "Clone" || s == "Copy")
                })
            })
        })
    }

    /// A use at `span` of a parameter that borrows only because it is bare,
    /// and where its `own` goes.
    fn d5_bare_param_at(&self, span: Span) -> Option<(String, Span)> {
        let id = self
            .resolve_result
            .resolutions
            .get(&SpanKey::from_span(&span))?;
        let sym = self.resolve_result.symbol_table.get_symbol(*id);
        if sym.span.offset == span.offset || self.closure_d5_params.contains(sym.name.as_str()) {
            return None;
        }
        let at = *self.current_fn_d5_params.get(sym.name.as_str())?;
        Some((sym.name.clone(), at))
    }

    /// A use at `span` of a bare `for` element whose loop iterates a bare
    /// parameter: the element, the parameter, where its `own` goes and where
    /// `.into_iter()` goes.
    pub(super) fn d5_for_element_at(&self, span: Span) -> Option<(String, String, Span, Span)> {
        let (name, _, _) = self.named_binding_at(span)?;
        let (param, own_at, iter_at, depth) = self.core_for_param_elements.get(&name)?;
        (self.local_scope.depth_of(&name) == Some(*depth))
            .then(|| (name.clone(), param.clone(), *own_at, *iter_at))
    }

    /// The refusal for a [`Self::d5_for_element_at`] element given away
    /// where an owned value is wanted, with both edits as its fix; on a
    /// library's `pub fn` the signature stays and `own` is a note.
    fn d5_for_element_give_away(&mut self, span: Span, expected: &Type, kw: &str) -> bool {
        let Some((elem, param, own_at, iter_at)) = self.d5_for_element_at(span) else {
            return false;
        };
        let shown = type_display(expected);
        let api_break = self.d5_own_breaks_api();
        let mut message = format!(
            "expected '{shown}', found '{kw} {shown}': `{elem}` is an element of `{param}`, \
             which a bare `for` borrows (core-semantics.md §4.6), and `{param}` is a bare \
             parameter, which borrows too (§4.1), so the element cannot be moved out"
        );
        if api_break {
            message += if self.type_supports_clone(expected) {
                ". Take an owned copy with `.clone()`"
            } else {
                ". Read it in place, or derive `Clone` on it and take a copy"
            };
            message += &format!(
                ". Taking `{param}` by value with `own` and iterating `{param}.into_iter()` \
                 would move the elements, but this is a `pub fn` of a library, and `own` \
                 changes its signature for every caller outside the package"
            );
        } else {
            message += &format!(
                ". Take `{param}` by value with `own` and iterate `{param}.into_iter()`, \
                 which moves each element out"
            );
            self.error_fix_diffs.insert(
                SpanKey::from_span(&span),
                vec![
                    crate::resolver::TextEdit {
                        offset: own_at.offset,
                        length: 0,
                        replacement: "own ".to_string(),
                    },
                    crate::resolver::TextEdit {
                        offset: iter_at.offset,
                        length: 0,
                        replacement: ".into_iter()".to_string(),
                    },
                ],
            );
        }
        self.errors.push(TypeError {
            message,
            span,
            kind: TypeErrorKind::TypeMismatch,
            lint_name: None,
            fix_it: None,
            class: class_for_type_error_kind(&TypeErrorKind::TypeMismatch),
            expected: Some(shown.clone()),
            got: Some(format!("{kw} {shown}")),
            help: None,
        });
        true
    }

    fn d5_param_of_local_at(&self, span: Span) -> Option<(String, Span)> {
        let id = self
            .resolve_result
            .resolutions
            .get(&SpanKey::from_span(&span))?;
        let sym = self.resolve_result.symbol_table.get_symbol(*id);
        if sym.span.offset == span.offset {
            return None;
        }
        let param = self.local_scope.part_of(&sym.name)?;
        if self.closure_d5_params.contains(param) {
            return None;
        }
        let at = *self.current_fn_d5_params.get(param)?;
        Some((param.to_string(), at))
    }

    /// The places where one of two types has a literal a generic call holds
    /// open ([`Self::literal_held_open`]) and the other a number that literal
    /// can take, each with that number (B-2026-11-13-35).
    fn held_open_meets_number(&self, a: &Type, b: &Type, out: &mut Vec<(TypeVarId, Type)>) {
        match (a, b) {
            (Type::TypeVar(id), t) | (t, Type::TypeVar(id))
                if self.literal_held_open(*id)
                    && types::is_numeric(t)
                    && inference::literal_var_kind(*id)
                        .is_some_and(|kind| inference::literal_takes(kind, t)) =>
            {
                out.push((*id, t.clone()));
            }
            (Type::Tuple(xs), Type::Tuple(ys)) if xs.len() == ys.len() => {
                for (x, y) in xs.iter().zip(ys) {
                    self.held_open_meets_number(x, y, out);
                }
            }
            (Type::Named { name: n, args: xs }, Type::Named { name: m, args: ys })
                if n == m && xs.len() == ys.len() =>
            {
                for (x, y) in xs.iter().zip(ys) {
                    self.held_open_meets_number(x, y, out);
                }
            }
            _ => {}
        }
    }

    /// The unannotated local read at `span`, with the offset its `let`'s
    /// annotation goes at, when `found` differs from `want` only where
    /// `want` has an `Array[T, N]` and `found` a `Vec[T]` (B-2026-12-02-8).
    fn vec_for_array_binding(
        &self,
        want: &Type,
        found: &Type,
        span: Span,
    ) -> Option<(String, usize)> {
        if !(self.cli_lint_overrides.strict_core || self.library_methods_from_source) {
            return None;
        }
        // Whether `found` is `want` with at least one `Array` a `Vec`.
        fn vec_for_array(want: &Type, found: &Type, hit: &mut bool) -> bool {
            match (want, found) {
                (Type::Array { element, .. }, Type::Named { name, args })
                    if name == "Vec" && args.len() == 1 =>
                {
                    *hit = true;
                    vec_for_array(element, &args[0], hit)
                }
                (Type::Named { name: a, args: x }, Type::Named { name: b, args: y }) => {
                    a == b
                        && x.len() == y.len()
                        && x.iter().zip(y).all(|(p, q)| vec_for_array(p, q, hit))
                }
                (Type::Tuple(x), Type::Tuple(y)) => {
                    x.len() == y.len() && x.iter().zip(y).all(|(p, q)| vec_for_array(p, q, hit))
                }
                (
                    Type::Array {
                        element: p,
                        size: m,
                    },
                    Type::Array {
                        element: q,
                        size: n,
                    },
                ) => m == n && vec_for_array(p, q, hit),
                (p, q) => p == q,
            }
        }
        let mut hit = false;
        if !vec_for_array(want, found, &mut hit) || !hit {
            return None;
        }
        let id = self
            .resolve_result
            .resolutions
            .get(&SpanKey::from_span(&span))?;
        let symbol = self.resolve_result.symbol_table.get_symbol(*id);
        let end = (*self
            .let_binding_ends
            .get(&SpanKey::from_span(&symbol.span))?)?;
        Some((symbol.name.clone(), end))
    }

    /// How E0235 names the function slot `expected` that the value at
    /// `span` flows into: `MutFn(...)` when the parameter is declared so,
    /// which the resolved type cannot say (B-2026-11-27-69).
    fn fn_slot_display(&self, expected: &Type, span: Span) -> String {
        let shown = type_display(expected);
        match shown.strip_prefix("Fn(") {
            Some(rest) if self.mut_fn_slot_args.contains(&SpanKey::from_span(&span)) => {
                format!("MutFn({rest}")
            }
            _ => shown,
        }
    }

    pub(super) fn check_assignable(&mut self, expected: &Type, found: &Type, span: Span) -> bool {
        if self.report_timeout_duration_arg(expected, found, span) {
            return false;
        }
        // A value of a type parameter with a function-trait bound, bare or
        // borrowed, where a function type is wanted: it is that bound's
        // function, as a bare `f: Fn(..)` is (B-2026-11-19-103).
        if let Type::Function { .. } = expected {
            let peeled = match found {
                Type::Ref(t) | Type::MutRef(t) => t.as_ref(),
                t => t,
            };
            if let Type::TypeParam(p) = peeled {
                if let Some(sig) = self.enclosing_fn_bound(p) {
                    return self.check_assignable(expected, &sig, span);
                }
            }
        }
        // `let s: Str = ref name`: outside a call argument a `ref String` is
        // not a `Str`, and `name.as_str()` is (B-2026-11-13-74).
        if exprs::is_str_view(&inference::resolve_type_var_top(
            expected,
            &self.env.substitutions,
        )) && !types_compatible(expected, found)
        {
            if let Some(edits) = self.ref_string_as_str_edits(found, span) {
                self.type_error_with_types(
                    format!(
                        "expected '{}', found '{}': a `ref String` is a `Str` only as a call \
                         argument; `.as_str()` views the `String` as a `Str`",
                        type_display(expected),
                        type_display(found)
                    ),
                    span,
                    TypeErrorKind::TypeMismatch,
                    expected,
                    found,
                );
                self.error_fix_diffs
                    .insert(SpanKey::from_span(&span), edits);
                return false;
            }
        }
        // `unwrap_or((ref line, ""))` for a `(Str, Str)`: Rust's `(&line, "")`.
        // A `ref String` element is a `Str` only as a call argument, so each
        // such element is written `line.as_str()` (B-2026-11-15-13).
        if let Some(edits) = self.tuple_ref_string_edits(expected, found, span) {
            self.type_error_with_types(
                format!(
                    "expected '{}', found '{}': a `ref String` is a `Str` only as a call \
                     argument, not as a tuple's element; `.as_str()` views the `String` as a `Str`",
                    type_display(expected),
                    type_display(found)
                ),
                span,
                TypeErrorKind::TypeMismatch,
                expected,
                found,
            );
            self.error_fix_diffs
                .insert(SpanKey::from_span(&span), edits);
            return false;
        }
        // `sess.handle(mut guard, ..)` for a `mut ref Server`: Rust's
        // `&mut guard`, which derefs the guard. A guard has no `Deref`, and
        // the locked value is its `value` field (B-2026-11-15-73).
        if self.guard_value_fits(expected, found) {
            self.type_error_with_fix_it(
                format!(
                    "expected '{}', found '{}': a guard has no `Deref`, and the locked value \
                     is its `value` field (docs/library/concurrency.md § `Mutex[T]`)",
                    type_display(expected),
                    type_display(found)
                ),
                span,
                TypeErrorKind::TypeMismatch,
                FixIt {
                    span: Span {
                        offset: span.offset + span.length,
                        length: 0,
                        ..span
                    },
                    replacement: ".value".to_string(),
                },
            );
            return false;
        }
        // An unannotated collection's element or key takes a `Copy`
        // reference's value (design.md §8, B-2026-11-08-19).
        if self.solve_collection_var_by_value(expected, found) {
            return true;
        }
        // B-2026-10-27-14: an operator's result on a `T: Add` is the bound's
        // `T.Output`, which the `TypeParam` wildcard of `types_compatible`
        // would take for a `T`.
        if let Some(want) = self.type_param_name(expected).cloned() {
            if let Some((param, fix)) = self.unfixed_operator_output(found, None) {
                if param == want {
                    let say = Self::output_fix_hint(&param, fix.as_ref());
                    self.type_error_maybe_fix_it(
                        format!(
                            "expected '{want}', found '{}': the result of an operator on a \
                             '{want}' is its bound's `Output` (design.md § Operator traits), \
                             which is '{want}' only where the bound says so: {say}",
                            type_display(found),
                        ),
                        span,
                        TypeErrorKind::TypeMismatch,
                        fix,
                    );
                    return false;
                }
            }
        }
        // B-2026-10-27-19: inside a generic item its own parameter `T` is a
        // rigid type. Only a `T` is a `T`, so a concrete value is never one,
        // however permissive `types_compatible`'s `TypeParam` wildcard is
        // toward a parameter still being solved.
        // A number is never a parameter's type, so one no use has fixed yet
        // takes its default before it is compared with one (B-2026-11-07-3).
        // A callee's own parameter that the call has not solved yet, named
        // back for a closure's check (`map`'s `U` for `|x| x` over a range
        // of literals), is still being solved: the literal stays open for
        // the call's unification (B-2026-11-08-86).
        let settled;
        let found =
            if types::contains_type_param(expected) && !self.names_open_callee_param(expected) {
                settled = self.settle_literals(found);
                &settled
            } else {
                found
            };
        let have = inference::resolve_type_vars(
            found,
            &self.env.substitutions,
            &std::collections::HashMap::new(),
            &self.env.const_substitutions,
            &std::collections::HashMap::new(),
        );
        // A library body is read with the program's own items in scope, so
        // a program `fn panic(..) -> i64` stands in for the builtin there
        // (B-2026-10-27-29); the check is for the program's own items.
        let library = self.current_fn_stdlib_origin
            || span.offset >= self.program.library_start.unwrap_or(usize::MAX);
        let rigid = if library {
            None
        } else {
            self.rigid_mismatch(expected, &have)
        };
        if let Some((param, other)) = rigid {
            self.type_error(
                format!(
                    "expected '{}', found '{}': inside this item `{param}` stands for \
                     whatever type the caller picks, so it is never '{}' (only a `{param}` is a \
                     `{param}`)",
                    type_display(expected),
                    type_display(&have),
                    type_display(&other),
                ),
                span,
                TypeErrorKind::TypeMismatch,
            );
            return false;
        }
        // design.md § String literals: a literal is a `Str` wherever a `Str`
        // is expected, including the slots whose check infers the argument
        // first (`v.push("a")` on a `Vec[Str]`, `d.contains("a")`;
        // B-2026-10-14-68).
        let literal = matches!(found, Type::Str)
            .then(|| {
                self.string_literal_spans
                    .get(&SpanKey::from_span(&span))
                    .copied()
            })
            .flatten();
        if let Some(id) = literal {
            let want = inference::resolve_type_var_top(expected, &self.env.substitutions);
            let view = match &want {
                Type::Ref(inner) => inner.as_ref(),
                t => t,
            };
            if exprs::is_str_view(view) {
                let view = view.clone();
                self.record_expr_type(&span, &view);
                self.record_node_type(id, &view);
                return true;
            }
        }
        if self.retype_literal(expected, found, span) {
            return true;
        }
        if self.copy_params_agree(expected, found) {
            return true;
        }
        // B-2026-10-01-53 — a `match` arm handing back a binding whose type
        // is a scrutinee param no argument fixed (`Err(e) => e` over
        // `Result.Ok(a)`) is what solves that param.
        if self.solve_freshened_scrutinee_var(found, expected) {
            return true;
        }
        // A borrowed element of a collection of literals no use has fixed yet
        // (`for k in [0, 1, 3].iter()`) handed to a by-value number slot is
        // read as a `Copy` value there, so the slot fixes the literal as it
        // would the value itself (`g(k)` with `k: i32`; kata 2090).
        if let Type::Ref(inner) = exprs::resolved_top(found, &self.env.substitutions) {
            if let Type::TypeVar(id) = exprs::resolved_top(inner, &self.env.substitutions) {
                let want = self.resolved_now(expected);
                if let Some(kind) = inference::literal_var_kind(*id) {
                    if types::is_numeric(&want) && inference::literal_takes(kind, &want) {
                        self.env.substitutions.insert(*id, want.clone());
                        return self.check_assignable(expected, &Type::Ref(Box::new(want)), span);
                    }
                }
            }
        }
        // A `Slice` slot whose element is still an open literal (a library
        // method's `prefix: Slice[T]` on a receiver of unsuffixed literals,
        // `[1, 2].starts_with(piece)`) takes the element of the `Vec`,
        // `Array` or `Slice` handed to it, as the call-boundary coercion
        // would once the literal is fixed (kata 1640).
        if let Type::Slice {
            element,
            mutable: false,
        } = exprs::resolved_top(expected, &self.env.substitutions)
        {
            if let Type::TypeVar(id) = exprs::resolved_top(element, &self.env.substitutions) {
                let peeled = match self.resolved_now(found) {
                    Type::Ref(inner) | Type::MutRef(inner) => *inner,
                    t => t,
                };
                let given = match peeled {
                    Type::Named { name, mut args } if name == "Vec" && args.len() == 1 => {
                        args.pop()
                    }
                    Type::Array { element, .. } | Type::Slice { element, .. } => Some(*element),
                    _ => None,
                };
                if let (Some(kind), Some(given)) = (inference::literal_var_kind(*id), given) {
                    let same_open = matches!(&given, Type::TypeVar(g)
                        if *g != *id && inference::literal_var_kind(*g) == Some(kind));
                    if same_open
                        || types::is_numeric(&given) && inference::literal_takes(kind, &given)
                    {
                        self.env.substitutions.insert(*id, given);
                        let expected = self.resolved_now(expected);
                        return self.check_assignable(&expected, found, span);
                    }
                }
            }
        }
        // A literal no use has fixed yet is fixed by the slot it flows into,
        // including a slot whose own type a later use decides (`b.push(7)`
        // on a `Bag.new()`'s `Bag[?T]`; design.md § Type inference,
        // B-2026-11-07-3).
        // So is one inside the value's type (a closure's `OnceFn() -> ?` for
        // `spawn`'s `OnceFn() -> T`).
        let mut ids = Vec::new();
        exprs::resolved_var_ids(found, &self.env.substitutions, &mut ids);
        // So is a literal a generic call holds open (a `scan` state), in a
        // slot that still names the callee's other parameters (the
        // closure's `Option[(StateV, OutV)]`): read through what is solved,
        // the two agree (B-2026-11-11-61).
        if types::contains_type_param(expected) && ids.iter().any(|id| self.literal_held_open(*id))
        {
            if types::types_compatible(&self.resolved_now(expected), &self.resolved_now(found)) {
                return true;
            }
            // The state meets a number the closure computed without it
            // (`|prev, x| Some((*x, prev))`): that number fixes the state's
            // literal, as it would the literal itself (B-2026-11-13-35).
            let mut fixed = Vec::new();
            self.held_open_meets_number(
                &self.resolved_now(expected),
                &self.resolved_now(found),
                &mut fixed,
            );
            if !fixed.is_empty() {
                for (id, t) in &fixed {
                    self.env.substitutions.insert(*id, t.clone());
                }
                if types::types_compatible(&self.resolved_now(expected), &self.resolved_now(found))
                {
                    return true;
                }
                for (id, _) in &fixed {
                    self.env.substitutions.remove(id);
                }
            }
        }
        // A slot that still names the callee's own parameters beside a
        // variable of the call (a closure's `Option[(StateV, OutV)]` where
        // `StateV` came from a `None` or a `Vec.new()` and only the closure
        // decides `OutV`) has that variable solved by the value, each such
        // parameter read as whatever stands there: the closure's type is
        // unified back into the slot once it is checked, which solves the
        // parameter (B-2026-11-17-106).
        if self.mentions_foreign_param(expected)
            && exprs::contains_type_var(&self.resolved_now(expected))
        {
            let open = self.foreign_params_as_vars(&self.resolved_now(expected));
            let mut subs = self.env.substitutions.clone();
            let mut const_subs = self.env.const_substitutions.clone();
            if inference::unify_types(&open, found, &mut subs, &mut const_subs) {
                self.env.substitutions = subs;
                self.env.const_substitutions = const_subs;
                return true;
            }
        }
        if !types::contains_type_param(expected)
            && ids
                .iter()
                .any(|id| inference::literal_var_kind(*id).is_some())
        {
            let mut subs = self.env.substitutions.clone();
            let mut const_subs = self.env.const_substitutions.clone();
            if inference::unify_types(expected, found, &mut subs, &mut const_subs) {
                self.env.substitutions = subs;
                self.env.const_substitutions = const_subs;
                // Unification takes any two numbers, so the value, its
                // literals now fixed, is judged as any other: an open literal
                // key must not let `Map[?, i64]` pass for a `Map[i64, u64]`,
                // nor `Vec[(?, i64)]` for a `Vec[(i64, u64)]` (B-2026-11-08-42).
                let now = self.resolved_now(found);
                let mut left = Vec::new();
                exprs::type_var_ids(&now, &mut left);
                if now != *found
                    && !left
                        .iter()
                        .any(|id| inference::literal_var_kind(*id).is_some())
                {
                    return self.check_assignable(expected, &now, span);
                }
                return true;
            }
        }
        // B-2026-10-06-124 — a value whose type still carries an
        // unsolved variable (`let e = Vec.new();` before anything pins it,
        // or `Vec.new()` handed straight to a `ref Vec[i64]` parameter) is
        // pinned by the declared slot it flows into, as a `push` pins it.
        // Unify on copies so a failed attempt leaves nothing half-bound,
        // then re-check the resolved type.
        // So is an array length a call left open (`let b = zeros();` before
        // `let c: Array[i64, 4] = b;`), including by a generic body's own
        // `Array[i64, M]` (B-2026-11-07-9). Only the length is taken from it.
        if exprs::contains_const_var(found)
            && !exprs::contains_const_var(expected)
            && !exprs::contains_type_var(expected)
        {
            // A borrowed parameter's slot is a `ref` to the array.
            let peel = |t: &Type| match t {
                Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref().clone(),
                t => t.clone(),
            };
            let mut subs = self.env.substitutions.clone();
            let mut const_subs = self.env.const_substitutions.clone();
            if inference::unify_types(&peel(expected), &peel(found), &mut subs, &mut const_subs) {
                self.env.const_substitutions = const_subs;
                let resolved = inference::resolve_type_vars(
                    found,
                    &self.env.substitutions,
                    &std::collections::HashMap::new(),
                    &self.env.const_substitutions,
                    &std::collections::HashMap::new(),
                );
                if resolved != *found {
                    return self.check_assignable(expected, &resolved, span);
                }
            }
        }
        if exprs::contains_type_var(found)
            && !exprs::contains_type_var(expected)
            && !types::contains_type_param(expected)
        {
            let mut subs = self.env.substitutions.clone();
            let mut const_subs = self.env.const_substitutions.clone();
            // A `Slice[T]` slot takes a `Vec` by coercion, so it pins the
            // `Vec`'s element (`take(Vec.new())`, B-2026-10-19-1).
            let peel = |t: &Type| match t {
                Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref().clone(),
                t => t.clone(),
            };
            let vec_of_slice = match (peel(expected), peel(found)) {
                (Type::Slice { element, .. }, Type::Named { name, args })
                    if name == "Vec" && args.len() == 1 =>
                {
                    Some((
                        Type::Named {
                            name,
                            args: vec![*element],
                        },
                        Type::Named {
                            name: "Vec".into(),
                            args,
                        },
                    ))
                }
                _ => None,
            };
            let (want, have) = match &vec_of_slice {
                Some((want, have)) => (want, have),
                None => (expected, found),
            };
            if inference::unify_types(want, have, &mut subs, &mut const_subs) {
                self.env.substitutions = subs;
                self.env.const_substitutions = const_subs;
                let resolved = inference::resolve_type_vars(
                    found,
                    &self.env.substitutions,
                    &std::collections::HashMap::new(),
                    &self.env.const_substitutions,
                    &std::collections::HashMap::new(),
                );
                if resolved != *found {
                    return self.check_assignable(expected, &resolved, span);
                }
            } else if let Type::Ref(inner) = found {
                // A borrow of a value whose numbers no use has fixed yet
                // (`rook.iter()` over `let rook = [(1, 0)]`) fixes them from
                // the slot it is read into, as a fixed one would be read
                // (B-2026-11-17-115).
                let mut ids = Vec::new();
                exprs::type_var_ids(inner, &mut ids);
                let only_literals = !ids.is_empty()
                    && ids.iter().all(|id| {
                        matches!(
                            inference::resolve_type_var_top(&Type::TypeVar(*id), &self.env.substitutions),
                            Type::TypeVar(r) if inference::literal_var_kind(r).is_some()
                        ) || inference::literal_var_kind(*id).is_some()
                    });
                let mut subs = self.env.substitutions.clone();
                let mut const_subs = self.env.const_substitutions.clone();
                if only_literals
                    && self.is_copy_type_during_check(inner)
                    && !matches!(expected, Type::Ref(_) | Type::MutRef(_))
                    && inference::unify_types(expected, inner, &mut subs, &mut const_subs)
                {
                    self.env.substitutions = subs;
                    self.env.const_substitutions = const_subs;
                    let resolved = self.resolved_now(found);
                    if resolved != *found {
                        return self.check_assignable(expected, &resolved, span);
                    }
                }
            }
        }
        // B-2026-10-20-18 — the converse: a slot whose type still carries an
        // unsolved variable (`fold(Vec.new(), ..)` makes fold's accumulator
        // `Vec[?T]`) is pinned by the concrete value that flows into it, the
        // closure's `acc` annotation or its returned `acc`.
        let found_now = inference::resolve_type_vars(
            found,
            &self.env.substitutions,
            &std::collections::HashMap::new(),
            &self.env.const_substitutions,
            &std::collections::HashMap::new(),
        );
        // A slot whose variables are all solved already is that type: a
        // `fold((0, 0), ..)` accumulator part a use fixed as `i64` takes an
        // element `x: ref i64` of the closure's tail as its value, as a
        // `(i64, i64)` slot does (B-2026-11-27-6). Read as the variable, the
        // scalar `ref` met a slot no longer a literal and was refused.
        if exprs::contains_type_var(expected) && !types::contains_type_param(expected) {
            let solved = self.resolved_now(expected);
            if !exprs::contains_type_var(&solved) && solved != *expected {
                return self.check_assignable(&solved, found, span);
            }
        }
        if exprs::contains_type_var(expected)
            && !exprs::contains_type_var(&found_now)
            && !types::contains_type_param(&found_now)
        {
            let found = &found_now;
            let mut subs = self.env.substitutions.clone();
            let mut const_subs = self.env.const_substitutions.clone();
            // A `ref` scalar, alone or as a tuple's part, reads as its
            // value, as the tuple literal's own check took it, so it solves
            // the slot's variables as the value: `(x, Some(y))` with
            // `x: ref i64` for `fold`'s `(i64, Option[?T])` accumulator, and
            // `x` for `fold(0, ..)`'s literal (kata 2036). A bare `ref` for
            // any other variable stays one: that slot may hold the borrow.
            // So does a literal's slot that an earlier use in the closure
            // already fixed (`|(below, s), r| { let g = r - below; (r, ..) }`
            // makes `below`'s literal an `i64` before the tail is checked):
            // the slot is that number now, and the `ref` reads as it
            // (core-semantics §5.10, kata 1936, B-2026-12-02-224).
            let literal_slot =
                match inference::resolve_type_var_top(expected, &self.env.substitutions) {
                    Type::TypeVar(id) => inference::literal_var_kind(id).is_some(),
                    t => matches!(expected, Type::TypeVar(_)) && Self::scalar_reads_as_value(&t),
                };
            let peeled = Some(Self::peel_scalar_refs_in_tuple(found))
                .filter(|p| p != found && (matches!(found, Type::Tuple(_)) || literal_slot));
            let unified = inference::unify_types(expected, found, &mut subs, &mut const_subs)
                || peeled.as_ref().is_some_and(|p| {
                    subs = self.env.substitutions.clone();
                    const_subs = self.env.const_substitutions.clone();
                    inference::unify_types(expected, p, &mut subs, &mut const_subs)
                });
            if unified {
                self.env.substitutions = subs;
                self.env.const_substitutions = const_subs;
                let resolved = inference::resolve_type_vars(
                    expected,
                    &self.env.substitutions,
                    &std::collections::HashMap::new(),
                    &self.env.const_substitutions,
                    &std::collections::HashMap::new(),
                );
                if resolved != *expected {
                    return self.check_assignable(&resolved, found, span);
                }
            }
        }
        // Both still open, of one shape (`last: Option[?B]` for a `fold`
        // accumulator's `Option[?A]` part, kata 2038): the two variables
        // are one, as unification makes them. Unified on copies, so a pair
        // that does not agree is reported below.
        let expected_now = self.resolved_now(expected);
        let same_shape = match (&expected_now, &found_now) {
            (Type::Named { name: a, .. }, Type::Named { name: b, .. }) => a == b,
            (Type::Tuple(a), Type::Tuple(b)) => a.len() == b.len(),
            // A closure checked against a slot of an open accumulator:
            // `fold(Set.new(), |m, x| ..)` leaves the set's hasher open on
            // both sides, so the tail's `Set[i64, ?H]` solves the slot's
            // `Set[?T, ?H]` as the two whole types do.
            // A `Fn` value into an `OnceFn` slot (`unwrap_or_else(|| ..)`)
            // unifies the same way.
            (
                Type::Function { params: a, .. } | Type::OnceFunction { params: a, .. },
                Type::Function { params: b, .. } | Type::OnceFunction { params: b, .. },
            ) => a.len() == b.len(),
            // A slot that is one open variable, such as the `T` of an
            // `Option[T]` whose `map` closure ends in a `collect` no use has
            // fixed yet, takes the open value handed to it whole:
            // `.map(|x| (0..x).collect()).unwrap_or(Vec.new())` makes the
            // `T` a `Vec[?U]`, as unification would (kata 2177). A number
            // literal's variable takes only a number, so it is left out.
            (Type::TypeVar(id), other) | (other, Type::TypeVar(id))
                if inference::literal_var_kind(*id).is_none()
                    && !matches!(other, Type::TypeVar(_)) =>
            {
                true
            }
            _ => false,
        };
        if same_shape
            && exprs::contains_type_var(&expected_now)
            && exprs::contains_type_var(&found_now)
            && !types::contains_type_param(&expected_now)
            && !types::contains_type_param(&found_now)
        {
            let mut subs = self.env.substitutions.clone();
            let mut const_subs = self.env.const_substitutions.clone();
            if inference::unify_types(&expected_now, &found_now, &mut subs, &mut const_subs) {
                self.env.substitutions = subs;
                self.env.const_substitutions = const_subs;
                let (want, have) = (self.resolved_now(expected), self.resolved_now(found));
                if want != *expected || have != *found {
                    return self.check_assignable(&want, &have, span);
                }
            }
        }
        // B-2026-08-20-13 — a FLOAT never flows implicitly into an INTEGER
        // slot. `types_compatible` treats any int/uint/float pair as
        // compatible and says so explicitly ("bidirectional for compatibility
        // checks"), which is right for the direction the comment names — an
        // `i64` value into an `f64` parameter, the documented widening — but
        // the rule is SYMMETRIC, so the lossy direction rode along with it and
        // `let n: i64 = 1.5` compiled, printing `1.5`. The annotation was not
        // merely unenforced, it was discarded: every downstream consumer that
        // trusts the declared type (width for the range check, signedness for
        // display and division, the LLVM type for codegen) then reasons about
        // an integer over a float value, and `s.x + 1` on an `i64`-declared
        // field yields `4.5`.
        //
        // Every other literal class was already rejected here (`bool`, `char`,
        // `String`, and an out-of-range `i8`), so this closes the one gap in an
        // otherwise complete check rather than adding a new kind of strictness.
        //
        // Sited at the ASSIGNMENT boundary, not in `types_compatible`, for the
        // same reason B-2026-08-05-19 put the generic-argument layout rule
        // here: `types_compatible` is also the unification predicate, where the
        // symmetric numeric arm is load-bearing during inference. This gate
        // only fires where a VALUE flows into a DECLARED slot — which is every
        // check-mode position (`let`, argument, return, struct field), all of
        // which funnelled through here and all of which accepted a float.
        //
        // An integral-valued float (`let n: i64 = 2.0`) is rejected too: the
        // literal is still an `f64`, nothing in the language says a `.0` suffix
        // means "integer", and accepting it would make the rule depend on the
        // VALUE rather than the TYPE. `as` remains the way to convert.
        //
        // The same holds through a borrow (B-2026-11-09-19): a `ref u8` or
        // `mut ref u8` parameter, and the needle of `Vec[u8].contains`, are
        // integer slots too. A float handed to one was accepted, and the
        // backends then compared an integer with a float.
        let peel = |t: &Type| -> Type {
            match t {
                Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref().clone(),
                other => other.clone(),
            }
        };
        let (want, got) = (peel(expected), peel(found));
        if matches!(want, Type::Int(_) | Type::UInt(_)) && matches!(got, Type::Float(_)) {
            let advice = if matches!(expected, Type::MutRef(_)) {
                format!(
                    "a float is not an integer, so it cannot be written through a \
                     `{}`",
                    type_display(expected)
                )
            } else {
                format!(
                    "a float does not implicitly convert to an integer — use `as {}` \
                     to truncate",
                    type_display(&want)
                )
            };
            self.type_error_with_types(
                format!(
                    "expected '{}', found '{}'; {advice}",
                    type_display(expected),
                    type_display(found),
                ),
                span,
                TypeErrorKind::TypeMismatch,
                expected,
                found,
            );
            return false;
        }
        // B-2026-10-23-12 — a tuple VALUE holds each element in place, so a
        // numeric element keeps its exact type, as a generic argument does
        // (`numeric_args_agree`): `let b: (i64, i8) = a` over an `(i64, i64)`
        // converts nothing, and the MIR builder refuses it as invalid MIR. A
        // tuple LITERAL is exempt: its elements were each checked against
        // their slots (the widening and narrowing gates), and an unsuffixed
        // literal takes its slot's type.
        if let (Type::Tuple(es), Type::Tuple(fs)) = (expected, found) {
            let read = |t: &Type| match t {
                Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref().clone(),
                t => t.clone(),
            };
            if es.len() == fs.len()
                && !self
                    .tuple_literal_spans
                    .contains_key(&SpanKey::from_span(&span))
                && es
                    .iter()
                    .zip(fs)
                    .any(|(e, f)| !types::numeric_args_agree(e, &read(f)))
            {
                let mut msg =
                    nested_numeric_mismatch_message(expected, found).unwrap_or_else(|| {
                        format!(
                            "expected '{}', found '{}'",
                            type_display(expected),
                            type_display(found),
                        )
                    });
                if let Some(why) = self.range_literal_suffix_fix(&span, expected, found) {
                    msg = format!(
                        "expected '{}', found '{}'{why}",
                        type_display(expected),
                        type_display(found)
                    );
                }
                self.type_error_with_types(msg, span, TypeErrorKind::TypeMismatch, expected, found);
                return false;
            }
        }
        // B-2026-07-15-3: a `ref` / `mut ref` SCALAR reads as its value type
        // in any value position (annotated let, argument passing, …) — the
        // same auto-deref arithmetic already performs
        // (`deref_numeric_scalar`). One peel level: scalar borrows don't
        // nest. Gated to scalars so heap borrows keep their explicit-borrow
        // typing discipline.
        if let Type::Ref(inner) | Type::MutRef(inner) = found {
            if self.number_reads_as_value(inner)
                && self.is_subtype_with_projections(expected, inner)
            {
                return true;
            }
            // Both still open number literals of one kind (a held `fold`
            // seed slot and an item of `[1, 2, 3].iter()`): the slot takes
            // the item's number, as `let mut s = 0; s = *x;` does
            // (B-2026-11-22-3).
            if let (Some((_, want)), Some((_, have))) = (
                self.unbound_literal_var(expected),
                self.unbound_literal_var(inner),
            ) {
                if want == have
                    && inference::unify_types(
                        expected,
                        inner,
                        &mut self.env.substitutions,
                        &mut self.env.const_substitutions,
                    )
                {
                    return true;
                }
            }
        }
        // On the MIR pipeline, core semantics §5.10 and §6.1 in full: a
        // `ref` to a `Copy` value or a handle reads as the value (a copy, or
        // a counted copy), also as an element of a tuple literal.
        if self.library_methods_from_source && self.reads_into(expected, found) {
            return true;
        }
        // design.md § `dyn Trait`: a value of a type that implements the
        // trait becomes a `dyn` value where one is expected.
        if let Some(ok) = self.dyn_coercion(expected, found, span) {
            return ok;
        }
        // `-> impl Iterator[Item = i32] { 0..3 }`: the promise types the
        // witness's open literals before the witness is judged against it.
        if let Type::Existential { assoc_bindings, .. } = self.resolve_assoc_projections(expected) {
            if !matches!(found, Type::Existential { .. }) {
                self.settle_existential_literals(found, &assoc_bindings);
            }
        }
        // A variable of the slot that a check since then solved (`T` of
        // `Fn() -> Result[T, E]`, fixed by the body of `|| Ok(one())`) is
        // that type now: compared as the bare variable, it refused the
        // closure (B-2026-11-19-53).
        if self.is_subtype_with_projections(expected, found)
            || (exprs::contains_type_var(expected)
                && self.is_subtype_with_projections(
                    &self.resolved_now(expected),
                    &self.resolved_now(found),
                ))
        {
            // Record a concrete witness flowing into the current function's
            // return-position `impl Trait`, so the end-of-body single-witness
            // check can reject a multi-witness existential. No-op unless
            // `expected` IS that existential and `found` is concrete.
            self.note_return_impl_trait_witness(expected, found, &span);
            return true;
        }
        if self.erased_impl_self_matches(expected, found) {
            return true;
        }
        if self.refuse_missing_dyn_marker(expected, found, span) {
            return false;
        }
        if Self::is_once_into_fn_shape(expected, found) {
            let slot = self.fn_slot_display(expected, span);
            // B-2026-11-15-32: a closure that only reads a capture, inside
            // the closure it returns (a lazy adaptor's included), moves it
            // there (§9.3) and can run once. Borrowing the capture before the
            // statement makes the returned closure copy the borrow instead.
            let returned = self
                .closure_once_reasons
                .get(&SpanKey::from_span(&span))
                .filter(|r| r.into_returned && r.consumed_binding != "self")
                .map(|r| r.consumed_binding.clone());
            if let (Some(n), Some(stmt)) = (returned, self.current_stmt) {
                // B-2026-11-17-150: the shadow `let n = ref n;` stands for
                // the rest of the block, so a later write or move of `n`
                // there would be refused. Then the borrow takes its own name
                // and the statement reads it.
                if let Some(node) = self.statement_rewritten_if_name_used_later(stmt, &n) {
                    let fresh = format!("{n}_ref");
                    let msg = format!(
                        "this closure can run only once, but this slot ('{}') calls it again: \
                         the closure it returns reads `{n}`, and a returned closure takes its \
                         captures by move (core semantics §9.3), so each call would move `{n}` \
                         out of this one (§9.6). Borrow `{n}` under a new name before the \
                         statement (`let {fresh} = ref {n};`) and read `{fresh}` in it, so the \
                         returned closure copies the borrow; a shadowing `let {n} = ref {n};` \
                         would stand for the rest of the block, where `{n}` is used again",
                        slot,
                    );
                    let fix = FixIt {
                        span: stmt,
                        replacement: format!(
                            "let {fresh} = ref {n};\n{}{}",
                            " ".repeat(stmt.column.saturating_sub(1)),
                            node
                        ),
                    };
                    self.once_slot_types.push(type_display(found));
                    self.type_error_with_fix_it(msg, span, TypeErrorKind::OnceFnIntoFnSlot, fix);
                    return false;
                }
                let msg = format!(
                    "this closure can run only once, but this slot ('{}') calls it again: \
                     the closure it returns reads `{n}`, and a returned closure takes its \
                     captures by move (core semantics §9.3), so each call would move `{n}` \
                     out of this one (§9.6). Borrow `{n}` before the statement \
                     (`let {n} = ref {n};`) so the returned closure copies the borrow",
                    slot,
                );
                let fix = FixIt {
                    span: Span { length: 0, ..stmt },
                    replacement: format!(
                        "let {n} = ref {n};\n{}",
                        " ".repeat(stmt.column.saturating_sub(1))
                    ),
                };
                self.once_slot_types.push(type_display(found));
                self.type_error_with_fix_it(msg, span, TypeErrorKind::OnceFnIntoFnSlot, fix);
                return false;
            }
            let mut msg = format!(
                "cannot pass once-callable closure where '{}' is expected; \
                 the slot promises repeatable invocation but the closure has type '{}'",
                slot,
                type_display(found),
            );
            let consumed = self
                .closure_once_reasons
                .get(&SpanKey::from_span(&span))
                .map(|r| r.consumed_binding.clone());
            if let Some(name) = &consumed {
                msg.push_str(&format!(
                    " (closure becomes once-callable because it consumes captured binding '{}')",
                    name
                ));
            }
            // B-2026-08-15-26 — the routes are ordered by what the reader can
            // actually DO, and every one of them was compiled before being
            // named here. The clone route used to lead, phrased as a
            // caller-side fix; it is neither. Measured across the shapes that
            // still reach this diagnostic (owned user-fn param, `Vec.push`,
            // `Map.insert`, struct-literal capture, `join`), cloning compiles
            // only with FOUR things together: the clone inside the body (an
            // outside clone is consumed just the same and stays `OnceFn`), an
            // `own` capture prefix (without it the bare closure's `ref`
            // capture trips the escape check), a `Clone` impl on the captured
            // type (a plain user struct has no `clone` at all), and an
            // `allocates` effect on the slot, since cloning allocates and a
            // bare `Fn()` slot is pure. That last one means editing the
            // declaration — the same precondition attached to the `OnceFn`
            // route, which needs none of the other three. So the clone route
            // is strictly harder than the alternative it was printed above,
            // and leading with it walked the reader away from the simpler fix.
            // The strict check has no capture prefixes (§9.6), so there the
            // clone route needs the other three only.
            let prefix = if self.cli_lint_overrides.strict_core {
                ""
            } else {
                " an `own` capture prefix,"
            };
            msg.push_str(&format!(
                "; help: invoke the closure locally instead of routing it through this \
                 slot, or change the slot type to `OnceFn(...)` if you control its \
                 declaration. Cloning the capture is not a caller-side fix here: it \
                 additionally needs the clone inside the body,{prefix} \
                 `Clone` on the captured type, and an `allocates` effect on the slot — \
                 so it requires editing the declaration too, where `OnceFn(...)` is the \
                 smaller change",
            ));
            self.type_error(msg, span, TypeErrorKind::OnceFnIntoFnSlot);
            return false;
        }
        // `impl Trait` slice 3 — focused diagnostic for the body-return-
        // doesn't-satisfy-trait case. When the expected slot is a return-
        // position `impl Trait` (or any other existential-typed slot) and
        // the found type is a concrete witness that does not implement
        // the declared trait, surface `E_IMPL_TRAIT_MISSING_BOUND` rather
        // than the generic "expected X, found Y" so the user sees the
        // missing trait by name. The opaque cross-direction (expected:
        // Concrete, found: Existential) falls through to the generic
        // diagnostic — that case is "caller named the witness", and the
        // expected / found type names are already informative.
        if let Type::Existential {
            trait_name,
            assoc_bindings,
            ..
        } = expected
        {
            if !matches!(found, Type::Existential { .. }) {
                self.settle_existential_literals(found, assoc_bindings);
                // Two ways to fail one check, and they want different
                // messages: the witness may not implement the trait at all,
                // or it may implement it with a DIFFERENT associated type
                // than the inline binding promised. Naming the missing trait
                // in the second case sends the reader to fix an impl that is
                // already there (B-2026-08-22-4).
                if let Some((assoc, promised, actual)) = self
                    .existential_binding_mismatch(found, assoc_bindings)
                    .filter(|_| self.type_satisfies_bound(found, trait_name))
                {
                    let msg = assoc_mismatch_message(trait_name, &assoc, &promised, found, &actual);
                    self.type_error(msg, span, TypeErrorKind::TypeMismatch);
                    return false;
                }
                self.type_error(
                    format!(
                        "error[E_IMPL_TRAIT_MISSING_BOUND]: function returns \
                         `impl {trait_name}` but body type `{}` does not \
                         implement `{trait_name}`",
                        type_display(found),
                    ),
                    span,
                    TypeErrorKind::TypeMismatch,
                );
                return false;
            }
        }
        // Phase 11 Q1 — E_SHAPE: when both sides are the same named type
        // and the mismatch is inside a shape argument, surface the dim
        // (or rank) that disagrees instead of the generic expected/found
        // pair (design.md § Numerical Types > Generic dims with
        // relations). Falls through when nothing concrete disagrees.
        if let (
            Type::Named {
                name: e_name,
                args: e_args,
            },
            Type::Named {
                name: f_name,
                args: f_args,
            },
        ) = (expected, found)
        {
            if e_name == f_name && e_args.len() == f_args.len() {
                for (e_arg, f_arg) in e_args.iter().zip(f_args.iter()) {
                    let (Type::Shape(ed), Type::Shape(fd)) = (e_arg, f_arg) else {
                        continue;
                    };
                    let has_splice = |dims: &[DimArg]| {
                        dims.iter()
                            .any(|d| matches!(d, DimArg::Splice(_) | DimArg::SpliceVar(_)))
                    };
                    if has_splice(ed) || has_splice(fd) {
                        continue;
                    }
                    if ed.len() != fd.len() {
                        self.type_error(
                            format!(
                                "error[E_SHAPE]: shape rank mismatch: expected {} dim(s), \
                                 found {} — '{}' vs '{}'",
                                ed.len(),
                                fd.len(),
                                type_display(expected),
                                type_display(found),
                            ),
                            span,
                            TypeErrorKind::TypeMismatch,
                        );
                        return false;
                    }
                    for (i, (e_dim, f_dim)) in ed.iter().zip(fd.iter()).enumerate() {
                        if let (
                            DimArg::Const(ConstArg::Literal(a)),
                            DimArg::Const(ConstArg::Literal(b)),
                        ) = (e_dim, f_dim)
                        {
                            if a != b {
                                self.type_error(
                                    format!(
                                        "error[E_SHAPE]: shape dim {} mismatch: expected \
                                         {}, found {} — '{}' vs '{}'",
                                        i,
                                        a,
                                        b,
                                        type_display(expected),
                                        type_display(found),
                                    ),
                                    span,
                                    TypeErrorKind::TypeMismatch,
                                );
                                return false;
                            }
                        }
                    }
                }
            }
        }
        // Same-pointee `*mut T` → `*const T` mismatch: the weakening cast
        // is safe and always sound (it only drops write capability), so
        // this mismatch carries a machine-applicable fix-it inserting
        // ` as *const T` at the end of the offending expression — the
        // shape every consume-direction FFI binding hits when passing a
        // filled `*mut` buffer to a `*const` foreign param
        // (B-2026-08-02-2, examples/interop-zlib).
        if let (
            Type::Pointer {
                is_mut: false,
                inner: expected_inner,
            },
            Type::Pointer {
                is_mut: true,
                inner: found_inner,
            },
        ) = (expected, found)
        {
            if expected_inner == found_inner {
                let insertion = format!(" as {}", type_display(expected));
                let insert_at = Span {
                    line: span.line,
                    column: span.column,
                    offset: span.offset + span.length,
                    length: 0,
                };
                self.errors.push(TypeError {
                    message: format!(
                        "expected '{}', found '{}'; help: insert `{}` — the \
                         mut-to-const weakening cast is safe (it only drops \
                         write capability)",
                        type_display(expected),
                        type_display(found),
                        insertion.trim_start(),
                    ),
                    span,
                    kind: TypeErrorKind::TypeMismatch,
                    lint_name: None,
                    fix_it: Some(FixIt {
                        span: insert_at,
                        replacement: insertion,
                    }),
                    class: class_for_type_error_kind(&TypeErrorKind::TypeMismatch),
                    expected: Some(type_display(expected)),
                    got: Some(type_display(found)),
                    help: None,
                });
                return false;
            }
        }
        // A borrow where an owned value is wanted (`let s: String =
        // p.peek().unwrap()`): the value cannot leave what it borrows from,
        // so the owned copy is taken explicitly. Copied and counted types
        // read out of a borrow freely and never reach here as a mismatch.
        if self.reject_borrowed_tuple_elements(span, expected, found) {
            return false;
        }
        if self.cli_lint_overrides.strict_core {
            if let Type::Ref(inner) | Type::MutRef(inner) = found {
                // An unbounded type parameter has no `.clone()`, though the
                // structural test lets one through (B-2026-11-18-68).
                let cloneable = self.type_supports_clone(expected)
                    && match expected {
                        Type::TypeParam(name) => self.type_param_bounded_by_clone(name),
                        _ => true,
                    };
                let bare_param = self.d5_bare_param_at(span);
                let param_element = self.d5_for_element_at(span).is_some();
                if **inner == *expected
                    && self.type_cannot_leave_a_borrowed_place(expected)
                    && (cloneable || bare_param.is_some() || param_element)
                {
                    let shown = type_display(expected);
                    let kw = if matches!(found, Type::MutRef(_)) {
                        "mut ref"
                    } else {
                        "ref"
                    };
                    // A bare parameter handed where an owned value is wanted
                    // (a generic `own` parameter, whose slot `d5_give_away`
                    // leaves alone): its `own` is the fix, as there.
                    if let Some((param, at)) = bare_param {
                        let copy = if cloneable {
                            ", or hand on a copy with `.clone()`"
                        } else {
                            ""
                        };
                        self.errors.push(TypeError {
                            message: format!(
                                "cannot give away parameter `{param}`: a bare parameter borrows \
                                 (core-semantics §4.1), and an owned '{shown}' is wanted here. \
                                 Take it by value with `{param}: own {shown}`{copy}"
                            ),
                            span,
                            kind: TypeErrorKind::TypeMismatch,
                            lint_name: None,
                            fix_it: Some(FixIt {
                                span: at,
                                replacement: "own ".to_string(),
                            }),
                            class: class_for_type_error_kind(&TypeErrorKind::TypeMismatch),
                            expected: Some(shown.clone()),
                            got: Some(format!("{kw} {shown}")),
                            help: None,
                        });
                        return false;
                    }
                    // `for h in headers { out.push(h) }` over a bare
                    // parameter: the element borrows twice over, so the fix
                    // is the parameter's `own` and `.into_iter()`, which
                    // moves the elements out.
                    if self.d5_for_element_give_away(span, expected, kw) {
                        return false;
                    }
                    // Kata 2046: a local bound out of a bare parameter
                    // (`let mut cur = head; while let Some(node) = cur ..
                    // Some(node)`) borrows because the parameter does, so
                    // the fix is the parameter's `own`, not a deep copy.
                    if let Some((param, at)) = self.d5_param_of_local_at(span) {
                        self.errors.push(TypeError {
                            message: format!(
                                "expected '{shown}', found '{kw} {shown}': this is bound out \
                                 of parameter `{param}`, and a bare parameter borrows \
                                 (core-semantics §4.1). Take `{param}` by value with `own`, \
                                 or take an owned copy with `.clone()`"
                            ),
                            span,
                            kind: TypeErrorKind::TypeMismatch,
                            lint_name: None,
                            fix_it: Some(FixIt {
                                span: at,
                                replacement: "own ".to_string(),
                            }),
                            class: class_for_type_error_kind(&TypeErrorKind::TypeMismatch),
                            expected: Some(shown.clone()),
                            got: Some(format!("{kw} {shown}")),
                            help: None,
                        });
                        return false;
                    }
                    // `let mut next = team; next.push(p); out[k] = next;`
                    // copies where `next` is bound (B-2026-11-11-84).
                    let at_let = self.let_mut_view_init_at(span);
                    let (message, at) = match at_let {
                        Some((name, end)) => (
                            format!(
                                "expected '{shown}', found '{kw} {shown}': `{name}` is bound \
                                 from a borrowed value, which cannot be moved out of what it \
                                 borrows. Take an owned copy with `.clone()` where `{name}` \
                                 is bound"
                            ),
                            end,
                        ),
                        None => (
                            match self.named_binding_at(span) {
                                Some((name, line, column)) => {
                                    if let Some(at) = self.binding_offset_at(span) {
                                        self.fix_awaits_binding.insert(span.offset, at);
                                    }
                                    format!(
                                        "expected '{shown}', found '{kw} {shown}': a borrowed \
                                     value cannot be moved out of what it borrows, and \
                                     `{name}` (bound at {line}:{column}) borrows its value \
                                     (core-semantics.md §3.7, §4.6). Take an owned copy \
                                     with `.clone()`"
                                    )
                                }
                                None => format!(
                                    "expected '{shown}', found '{kw} {shown}': a borrowed \
                                     value cannot be moved out of what it borrows. Take an \
                                     owned copy with `.clone()`"
                                ),
                            },
                            Span {
                                line: span.line,
                                column: span.column,
                                offset: span.offset + span.length,
                                length: 0,
                            },
                        ),
                    };
                    self.errors.push(TypeError {
                        message,
                        span,
                        kind: TypeErrorKind::TypeMismatch,
                        lint_name: None,
                        fix_it: Some(FixIt {
                            span: at,
                            replacement: ".clone()".to_string(),
                        }),
                        class: class_for_type_error_kind(&TypeErrorKind::TypeMismatch),
                        expected: Some(shown.clone()),
                        got: Some(format!("{kw} {shown}")),
                        help: None,
                    });
                    return false;
                }
            }
        }
        // An iterator where a `Vec` of its items is wanted (`let ks: Vec[K] =
        // m.keys()`, docs/library: `keys` lends each key): collect it,
        // cloning each borrowed item.
        // A `Str` where a `String` is wanted (a piece of `split` handed to a
        // `String` parameter, B-2026-10-12-7): `.to_string()` copies it.
        if self.library_methods_from_source {
            let want = match expected {
                Type::Ref(t) => t.as_ref(),
                t => t,
            };
            // A `ref Str` too: a `for (k, v) in pairs.iter()` element of a
            // `Slice[(Str, Str)]` handed to `RequestBuilder.header`
            // (B-2026-11-09-95).
            let found_view = match inference::resolve_type_var_top(found, &self.env.substitutions) {
                Type::Ref(t) | Type::MutRef(t) => *t,
                t => t,
            };
            let is_view = matches!(
                found_view,
                Type::Named { ref name, ref args } if name == "StringSlice" && args.is_empty()
            );
            if *want == Type::Str && is_view {
                if let Some(fix) = self.drop_as_str_fix(expected, span) {
                    self.type_error_with_fix_it(
                        format!(
                            "expected '{}', found 'Str': drop the `.as_str()`, and the \
                             `String` itself is borrowed",
                            type_display(expected)
                        ),
                        span,
                        TypeErrorKind::TypeMismatch,
                        fix,
                    );
                    return false;
                }
                self.type_error_with_fix_it(
                    format!(
                        "expected '{}', found '{}': `.to_string()` copies the text into a \
                         `String`",
                        type_display(expected),
                        type_display(found)
                    ),
                    span,
                    TypeErrorKind::TypeMismatch,
                    FixIt {
                        span: Span {
                            line: span.line,
                            column: span.column,
                            offset: span.offset + span.length,
                            length: 0,
                        },
                        // `E { kind }` becomes `E { kind: kind.to_string() }`.
                        replacement: match self
                            .shorthand_field_values
                            .get(&SpanKey::from_span(&span))
                        {
                            Some(name) => format!(": {name}.to_string()"),
                            None => ".to_string()".to_string(),
                        },
                    },
                );
                return false;
            }
        }
        // A read-only `Slice[T]` binding passed where a `mut ref Vec[T]` is
        // wanted (`let mut s = str1.bytes(); convert(mut s)`): `let mut`
        // does not make a view writable, and `.to_vec()` at the argument
        // would hand the callee a temporary whose changes are lost, so the
        // fix copies the elements where the binding is made
        // (B-2026-11-14-29).
        if let Type::MutRef(want) = expected {
            if let (
                Type::Named { name, args },
                Type::Slice {
                    element,
                    mutable: false,
                },
            ) = (
                want.as_ref(),
                inference::resolve_type_var_top(found, &self.env.substitutions),
            ) {
                if name == "Vec" && args.len() == 1 && args[0] == *element {
                    let binding = self
                        .read_only_slice_let_uses
                        .get(&SpanKey::from_span(&span))
                        .cloned();
                    let init = binding
                        .as_ref()
                        .and_then(|b| self.read_only_slice_lets.get(b.as_str()).copied());
                    if let (Some(binding), Some(init)) = (binding, init) {
                        self.type_error_with_fix_it(
                            format!(
                                "expected '{}', found '{}': `{binding}` is a read-only \
                                 `Slice`, a view of another value's elements, and `let mut` \
                                 does not make a view writable; `.to_vec()` where `{binding}` \
                                 is bound gives it a `Vec` of its own",
                                type_display(expected),
                                type_display(found),
                            ),
                            span,
                            TypeErrorKind::TypeMismatch,
                            FixIt {
                                span: Span {
                                    offset: init.offset + init.length,
                                    length: 0,
                                    ..init
                                },
                                replacement: ".to_vec()".to_string(),
                            },
                        );
                        return false;
                    }
                }
            }
        }
        // A `Slice[T]` where a `Vec[T]` is wanted (`total(s.bytes())`,
        // B-2026-10-25-9): `.to_vec()` copies the elements into a `Vec`.
        if self.library_methods_from_source {
            let (want, borrowed) = match expected {
                Type::Ref(t) => (t.as_ref(), true),
                t => (t, false),
            };
            if let (Type::Named { name, args }, Type::Slice { element, .. }) = (
                want,
                inference::resolve_type_var_top(found, &self.env.substitutions),
            ) {
                if name == "Vec" && args.len() == 1 && args[0] == *element {
                    let elem = type_display(&element);
                    let param = if borrowed {
                        format!("; a `Slice[{elem}]` parameter would take both")
                    } else {
                        String::new()
                    };
                    self.type_error_with_fix_it(
                        format!(
                            "expected '{}', found '{}': `.to_vec()` copies the elements into \
                             a `Vec`{param}",
                            type_display(expected),
                            type_display(found),
                        ),
                        span,
                        TypeErrorKind::TypeMismatch,
                        FixIt {
                            span: Span {
                                line: span.line,
                                column: span.column,
                                offset: span.offset + span.length,
                                length: 0,
                            },
                            replacement: ".to_vec()".to_string(),
                        },
                    );
                    return false;
                }
            }
        }
        // Text where bytes are wanted (`sha256("abc")`, `hex_encode(name)`):
        // a digest or an encoding is defined over bytes, and `.bytes()` gives
        // a string's UTF-8 bytes (library/crypto.md § Inputs are bytes,
        // B-2026-11-18-57).
        if self.library_methods_from_source {
            let want = match expected {
                Type::Ref(t) => t.as_ref(),
                t => t,
            };
            let found_now = inference::resolve_type_var_top(found, &self.env.substitutions);
            let text = match &found_now {
                Type::Str => true,
                Type::Named { name, args } => name == "String" && args.is_empty(),
                Type::Ref(t) => {
                    matches!(t.as_ref(), Type::Str)
                        || matches!(t.as_ref(), Type::Named { name, .. } if name == "String")
                }
                _ => false,
            };
            if text
                && matches!(
                    want,
                    Type::Slice { element, mutable: false }
                        if matches!(element.as_ref(), Type::UInt(types::UIntSize::U8))
                )
            {
                // A branch whose result is a temporary drops it at the tail
                // (core-semantics §7.4), so a view of it cannot leave the
                // branch: those tails copy the bytes out.
                let copy = self.bytes_copy_tails.contains(&SpanKey::from_span(&span));
                let (fix, how) = if copy {
                    (
                        ".bytes().to_vec()",
                        "`.bytes().to_vec()` copies its UTF-8 bytes out of the branch, \
                         whose temporary text drops at the branch's end",
                    )
                } else {
                    (".bytes()", "`.bytes()` gives its UTF-8 bytes")
                };
                self.type_error_with_fix_it(
                    format!(
                        "expected '{}', found '{}': this takes bytes, and a text has more \
                         than one byte encoding; {how}",
                        type_display(expected),
                        type_display(&found_now),
                    ),
                    span,
                    TypeErrorKind::TypeMismatch,
                    FixIt {
                        span: Span {
                            line: span.line,
                            column: span.column,
                            offset: span.offset + span.length,
                            length: 0,
                        },
                        replacement: fix.to_string(),
                    },
                );
                return false;
            }
        }
        if let Some(name) = self
            .list_lit_let_uses
            .get(&SpanKey::from_span(&span))
            .cloned()
        {
            let want = match expected {
                Type::Ref(t) | Type::MutRef(t) => t.as_ref(),
                t => t,
            };
            let want = inference::resolve_type_var_top(want, &self.env.substitutions);
            let found_now = inference::resolve_type_var_top(found, &self.env.substitutions);
            let shape = self
                .list_lit_lets
                .get(name.as_str())
                .map(|r| r.shape.clone());
            // A list of open literals (`[1, 2, 3]`) or of list literals of
            // one shape (`[[1, 0], [0, 1]]`, kata 1137).
            if shape.is_some_and(|sh| self.list_shape_is_array(&want, &found_now, &sh)) {
                self.type_error_with_types(
                    format!(
                        "expected '{}', found '{}'",
                        type_display(&want),
                        type_display(&found_now)
                    ),
                    span,
                    TypeErrorKind::TypeMismatch,
                    expected,
                    found,
                );
                let at = self.errors.len() - 1;
                if let Some(rec) = self.list_lit_lets.get_mut(name.as_str()) {
                    rec.uses.push((at, SpanKey::from_span(&span)));
                    rec.want.get_or_insert_with(|| want.clone());
                }
                return false;
            }
        }
        if let Some(name) = self
            .str_lit_let_uses
            .get(&SpanKey::from_span(&span))
            .cloned()
        {
            let want = match expected {
                Type::Ref(t) => t.as_ref(),
                t => t,
            };
            let view = matches!(
                inference::resolve_type_var_top(want, &self.env.substitutions),
                Type::Named { ref name, ref args } if name == "StringSlice" && args.is_empty()
            );
            if view && *found == Type::Str && self.str_lit_lets.contains_key(name.as_str()) {
                self.type_error_with_types(
                    format!("expected '{}', found 'String'", type_display(expected)),
                    span,
                    TypeErrorKind::TypeMismatch,
                    expected,
                    found,
                );
                let at = self.errors.len() - 1;
                if let Some(rec) = self.str_lit_lets.get_mut(name.as_str()) {
                    rec.uses.push(at);
                }
                return false;
            }
        }
        if let Some(name) = self.iter_let_uses.get(&SpanKey::from_span(&span)).cloned() {
            let elem = match expected {
                Type::Ref(t) => t.as_ref(),
                t => t,
            };
            if let Type::Named { name: vec, args } = elem {
                if vec == "Vec"
                    && args.len() == 1
                    && self.collect_fix_for(expected, found).is_some()
                {
                    let elem = args[0].clone();
                    let message = format!(
                        "expected '{}', found '{}'",
                        type_display(expected),
                        type_display(found),
                    );
                    if self.report_iter_let_use(
                        &name,
                        Some(&elem),
                        message,
                        span,
                        TypeErrorKind::TypeMismatch,
                    ) {
                        return false;
                    }
                }
            }
        }
        if let Some(fix) = self.collect_fix_for(expected, found) {
            let message = format!(
                "expected '{}', found '{}', an iterator: collect its items into a \
                 `Vec` with `{fix}`",
                type_display(expected),
                type_display(found),
            );
            self.errors.push(TypeError {
                message,
                span,
                kind: TypeErrorKind::TypeMismatch,
                lint_name: None,
                fix_it: Some(FixIt {
                    span: Span {
                        line: span.line,
                        column: span.column,
                        offset: span.offset + span.length,
                        length: 0,
                    },
                    replacement: fix.to_string(),
                }),
                class: class_for_type_error_kind(&TypeErrorKind::TypeMismatch),
                expected: Some(type_display(expected)),
                got: Some(type_display(found)),
                help: None,
            });
            return false;
        }
        // A `Result` where an `Option` of its value is wanted (`let n:
        // Option[i64] = i64.parse(s)`, B-2026-10-12-6): `.ok()` keeps the
        // value and drops the error, which is what the `Option` held before.
        if self.result_where_option_wanted(expected, found) {
            let message = format!(
                "expected '{}', found '{}': `.ok()` turns the `Result` into an `Option`, \
                 dropping the error",
                type_display(expected),
                type_display(found),
            );
            self.errors.push(TypeError {
                message,
                span,
                kind: TypeErrorKind::TypeMismatch,
                lint_name: None,
                fix_it: Some(FixIt {
                    span: Span {
                        line: span.line,
                        column: span.column,
                        offset: span.offset + span.length,
                        length: 0,
                    },
                    replacement: ".ok()".to_string(),
                }),
                class: class_for_type_error_kind(&TypeErrorKind::TypeMismatch),
                expected: Some(type_display(expected)),
                got: Some(type_display(found)),
                help: None,
            });
            return false;
        }
        // design.md §5: `s[a..b]` is a `Str` view. Where an owned `String`
        // is wanted, `.to_string()` takes the copy the view's slice used to
        // allocate implicitly, so the fix keeps the program's meaning.
        if self.cli_lint_overrides.strict_core
            && matches!(expected, Type::Str)
            && matches!(found, Type::Named { name, args } if name == "StringSlice" && args.is_empty())
        {
            self.errors.push(TypeError {
                message: "expected 'String', found 'Str': a `Str` is a view and the \
                          `String` here owns its text (design.md §5). Take an owned \
                          copy with `.to_string()`"
                    .to_string(),
                span,
                kind: TypeErrorKind::TypeMismatch,
                lint_name: None,
                fix_it: Some(FixIt {
                    span: Span {
                        line: span.line,
                        column: span.column,
                        offset: span.offset + span.length,
                        length: 0,
                    },
                    replacement: ".to_string()".to_string(),
                }),
                class: class_for_type_error_kind(&TypeErrorKind::TypeMismatch),
                expected: Some(type_display(expected)),
                got: Some(type_display(found)),
                help: None,
            });
            return false;
        }
        // A `Slice[Str]` parameter given a `Vec[String]` (`Command.args(a)`,
        // B-2026-10-21-79): each element owns its text, so the vector lends
        // no `Str` views. Name the two spellings that do.
        let str_view = |t: &Type| matches!(t, Type::Named { name, args } if name == "StringSlice" && args.is_empty());
        let owned_strings = |t: &Type| {
            let mut t = t;
            while let Type::Ref(inner) | Type::MutRef(inner) = t {
                t = inner;
            }
            matches!(t, Type::Named { name, args } if name == "Vec" && args.len() == 1 && matches!(args[0], Type::Str))
        };
        if matches!(expected, Type::Slice { element, mutable: false } if str_view(element))
            && owned_strings(found)
        {
            // `let names = ["a", "b"];` read here: its elements took
            // `String`, and `: Vec[Str]` on the binding keeps them views.
            let str_list = self
                .str_list_let_uses
                .get(&SpanKey::from_span(&span))
                .and_then(|n| self.str_list_lets.get(n).map(|s| (n.clone(), *s)));
            if let Some((name, at)) = str_list {
                self.type_error_with_fix_it(
                    format!(
                        "expected 'Slice[Str]', found 'Vec[String]': each `String` owns its \
                         text, so a `Vec[String]` lends no `Str` views. The string literals \
                         `{name}` is built from took `String`, since nothing at its `let` asked \
                         for views; declare it `{name}: Vec[Str]` (bound at {}:{})",
                        at.line, at.column
                    ),
                    span,
                    TypeErrorKind::TypeMismatch,
                    FixIt {
                        span: Span {
                            line: at.line,
                            column: at.column + at.length,
                            offset: at.offset + at.length,
                            length: 0,
                        },
                        replacement: ": Vec[Str]".to_string(),
                    },
                );
                return false;
            }
            self.type_error_with_types(
                "expected 'Slice[Str]', found 'Vec[String]': each `String` owns its text, so a \
                 `Vec[String]` lends no `Str` views. Build the list as `Str`s (`let a: \
                 Vec[Str] = [...]` or `Array[Str, N]`), or pass the elements one at a time"
                    .to_string(),
                span,
                TypeErrorKind::TypeMismatch,
                expected,
                found,
            );
            return false;
        }
        // A binding whose element literal kept the default, read here:
        // the annotation that gives it the type wanted (design.md §8
        // Literals; B-2026-11-08-57).
        let want = match expected {
            Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
            t => t,
        };
        // A fill of fills, `Vec.filled(n, Vec.filled(n, 0))` returned as a
        // `Vec[Vec[i32]]`, holds its literal two levels down (kata 2373,
        // B-2026-11-21-42).
        let mut elem = None;
        let mut depth = 0;
        let mut at = want;
        loop {
            let inner = match at {
                Type::Array { element, .. } => element.as_ref(),
                Type::Named { name, args } if name == "Vec" && args.len() == 1 => &args[0],
                _ => break,
            };
            depth += 1;
            elem = Some(inner.clone());
            at = inner;
        }
        if let Some((_, fix, why)) =
            elem.and_then(|e| self.literal_collection_annotation(&span, &e, depth))
        {
            self.type_error_with_fix_it(
                format!(
                    "expected '{}', found '{}': {why}",
                    type_display(expected),
                    type_display(found),
                ),
                span,
                TypeErrorKind::TypeMismatch,
                fix,
            );
            return false;
        }
        // B-2026-10-23-12 — the two types differ only in a number nested in
        // them, which nothing converts: say where the type has to be given.
        // The types are read as they display: variables resolved, and a
        // `Map` / `Set` hasher left off when it is the default. A
        // `Map.new()` carries `SipHash13BuildHasher` as a third argument a
        // written `Map[usize, i32]` field does not, and with it the two never
        // looked like one shape, so the field's `usize` got no fix (kata
        // 1570, B-2026-11-14-24).
        let resolved = |t: &Type| {
            types::without_hidden_hashers(&inference::resolve_type_vars(
                t,
                &self.env.substitutions,
                &std::collections::HashMap::new(),
                &self.env.const_substitutions,
                &std::collections::HashMap::new(),
            ))
        };
        let (want_now, found_now) = (resolved(expected), resolved(found));
        if let Some(msg) = nested_numeric_mismatch_message(&want_now, &found_now) {
            // `let mut res = Vec.with_capacity(n)` took its element type from
            // what was pushed, and `res` is refused where it goes: the
            // binding's annotation gives it the type it is used as (kata
            // 1178's Rust arm, `res.push(cnt)` with an `i64` `cnt` into a
            // `Vec[i32]` return, B-2026-11-16-229). A narrowing push is the next round's.
            let open_let = self
                .open_collection_let_uses
                .get(&SpanKey::from_span(&span))
                .and_then(|n| self.open_collection_lets.get(n).map(|s| (n.clone(), *s)));
            if let Some((name, at)) = open_let {
                let want = match &want_now {
                    Type::Ref(t) | Type::MutRef(t) => t.as_ref().clone(),
                    t => t.clone(),
                };
                if matches!(&want, Type::Named { name, .. } if name == "Vec" || name == "VecDeque")
                    && !types::type_display(&want).contains('?')
                {
                    let want = type_display(&want);
                    self.type_error_with_fix_it(
                        format!(
                            "{msg}: `{name}` (bound at {}:{}) took its element type from \
                             what was pushed into it; declare it `{name}: {want}`",
                            at.line, at.column
                        ),
                        span,
                        TypeErrorKind::TypeMismatch,
                        FixIt {
                            span: Span {
                                line: at.line,
                                column: at.column + at.length,
                                offset: at.offset + at.length,
                                length: 0,
                            },
                            replacement: format!(": {want}"),
                        },
                    );
                    return false;
                }
            }
            // `Vec[Vec[usize]]` for a `Vec[Vec[i64]]` is a `usize` meeting
            // the `i64` an index is: the written `usize` gets its fix to
            // `i64` (kata 2049's Rust arm, `children: &Vec<Vec<usize>>`).
            let peel = |t: &Type| match t {
                Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref().clone(),
                t => t.clone(),
            };
            self.note_pointer_int_mix_within(&peel(&want_now), &peel(&found_now));
            self.type_error_with_types(msg, span, TypeErrorKind::TypeMismatch, expected, found);
            return false;
        }
        // An owned `String` where a `Str` view is wanted outside a call
        // boundary (`let mut kept: Str = digits;`): `as_str()` is the
        // conversion strings.md names for those places (kata 2117). A
        // borrowed `String` (`for w in names.iter() { views[i] = w; }`)
        // takes the same edit (kata 1258).
        // The borrow's target is resolved too: a `String` parameter read
        // as `ref String` carries its `String` behind a type variable
        // (`let mut rest: Str = s;`, kata 1750, B-2026-11-20-105).
        let found_top = inference::resolve_type_var_top(found, &self.env.substitutions);
        let is_string =
            |t: &Type| inference::resolve_type_var_top(t, &self.env.substitutions) == Type::Str;
        let string_found = match &found_top {
            Type::Str => Some("String"),
            Type::Ref(t) if is_string(t) => Some("ref String"),
            Type::MutRef(t) if is_string(t) => Some("mut ref String"),
            _ => None,
        };
        if matches!(expected, Type::Named { name, args } if (name == "StringSlice" || name == "Str") && args.is_empty())
            && string_found.is_some()
            && !self.loose_expr_spans.contains(&SpanKey::from_span(&span))
        {
            // A function's result read out of a list of string literals:
            // a view of the list's `String` would outlive it. A binding
            // takes `: Vec[Str]`, which keeps its elements views; a list
            // written in place has no `let` to annotate (kata 2525).
            if let Some(root) = self
                .str_list_results
                .get(&SpanKey::from_span(&span))
                .cloned()
            {
                let found_name = string_found.unwrap_or_default();
                let in_place = root.is_none();
                let binding = root.and_then(|n| self.str_list_lets.get(&n).map(|at| (n, *at)));
                match binding {
                    Some((name, at)) => {
                        self.str_retyped_uses.insert(SpanKey::from_span(&span));
                        self.type_error_with_fix_it(
                            format!(
                                "expected 'Str', found '{found_name}': the string literals `{name}` is \
                                 built from took `String`, since nothing at its `let` asked for \
                                 views, and a `Str` view of one cannot outlive this function; \
                                 declare it `{name}: Vec[Str]` (bound at {}:{})",
                                at.line, at.column
                            ),
                            span,
                            TypeErrorKind::TypeMismatch,
                            FixIt {
                                span: Span {
                                    line: at.line,
                                    column: at.column + at.length,
                                    offset: at.offset + at.length,
                                    length: 0,
                                },
                                replacement: ": Vec[Str]".to_string(),
                            },
                        );
                        return false;
                    }
                    None if in_place => {
                        self.type_error_with_types(
                            format!(
                                "expected 'Str', found '{found_name}': the string literals of this list \
                                 took `String`, since nothing asked for views where it is \
                                 written, and a `Str` view of one cannot outlive this function. \
                                 Bind the list with its element type first (`let table: \
                                 Vec[(Str, ..)] = [..]`), or return a `String`"
                            ),
                            span,
                            TypeErrorKind::TypeMismatch,
                            expected,
                            found,
                        );
                        return false;
                    }
                    None => {}
                }
            }
            self.type_error_with_fix_it(
                format!(
                    "expected 'Str', found '{}': a `String` is passed as a `Str` only at a \
                     call; elsewhere take the view with `.as_str()` (library/strings.md)",
                    string_found.unwrap_or_default()
                ),
                span,
                TypeErrorKind::TypeMismatch,
                FixIt {
                    span: Span {
                        offset: span.offset + span.length,
                        length: 0,
                        ..span
                    },
                    replacement: ".as_str()".to_string(),
                },
            );
            return false;
        }
        // An `Option[ref T]` where an `Option[T]` is wanted (`return
        // nodes.get(v);` from a `-> Option[TreeNode]`): `.cloned()` copies
        // the item out (library/core-types.md), the edit the comparison
        // operators already offer (kata 2196, B-2026-11-15-37).
        if let Some(fix) = self.option_ref_value_fix(&want_now, &found_now, span) {
            self.type_error_with_fix_it(
                format!(
                    "expected '{}', found '{}': the `Option` views its item rather than \
                     holding one; `.cloned()` copies the item out (library/core-types.md)",
                    type_display(&want_now),
                    type_display(&found_now)
                ),
                span,
                TypeErrorKind::TypeMismatch,
                fix,
            );
            return false;
        }
        // A binding that holds `Vec`s where `Array`s are wanted (`let mut
        // queries = Vec.new(); queries.push([a, b, c, d]); queries` from a
        // `-> Vec[Array[i64, 4]]`): a list literal is a `Vec` unless its
        // slot asks for an `Array`, and nothing at the `let` asked. Its
        // annotation does, and then each literal put into it builds an
        // `Array` (kata 2536, B-2026-12-02-8).
        if let Some((name, end)) = self.vec_for_array_binding(&want_now, &found_now, span) {
            let want = type_display(&want_now);
            self.type_error_with_fix_it(
                format!(
                    "expected '{want}', found '{}': `{name}` holds `Vec`s where `Array`s are \
                     wanted, because a list literal is a `Vec` unless its slot asks for an \
                     `Array` (design.md § Collection literals), and nothing at its `let` \
                     asked; declare it `{name}: {want}`",
                    type_display(&found_now)
                ),
                span,
                TypeErrorKind::TypeMismatch,
                FixIt {
                    span: Span {
                        offset: end,
                        length: 0,
                        ..span
                    },
                    replacement: format!(": {want}"),
                },
            );
            return false;
        }
        // Canonical assignment-mismatch site. Use the typed-fields
        // helper so the JSON consumer gets `expected` / `got` as
        // structured fields rather than having to parse the prose
        // message body. Line 619 slice 4.
        // B-2026-08-08-11 — name the SURFACE spelling when `found` is a
        // `frozen` parameter read. `frozen T` lowers to `ref T` at parse time,
        // so without this the message reports a type the author never wrote,
        // immediately above an ownership diagnostic about the same parameter
        // that names it correctly. Scoped to the renderer: the type itself is
        // still the borrow every other phase agreed on.
        let found_display = self.display_type_at_use(found, &span);
        // A bare parameter borrows, so the slot reads `ref P`; the caller
        // wrote `P`, passes a value, and the borrow is not what differs
        // (B-2026-11-04-24). A mismatch in the borrow itself keeps it.
        let expected_display = match expected {
            Type::Ref(inner)
                if !matches!(found, Type::Ref(_) | Type::MutRef(_))
                    && type_display(inner) != type_display(found) =>
            {
                type_display(inner)
            }
            _ => type_display(expected),
        };
        // A parameter of the library signature the slot came from, which
        // nothing at this call has bound (`scan`'s `OutV` when the closure
        // returned no pair), means nothing where the user stands: it reads
        // as `_` (kata 2104).
        let expected_display = if self.mentions_foreign_param(expected) {
            let blank = self.blank_foreign_params(expected);
            match (&blank, expected) {
                (Type::Ref(inner), Type::Ref(_)) if expected_display != type_display(expected) => {
                    type_display(inner)
                }
                _ => type_display(&blank),
            }
        } else {
            expected_display
        };
        self.type_error_with_types(
            format!(
                "expected '{}', found '{}'{}",
                expected_display,
                found_display,
                Self::wrapper_unwrap_hint(expected, found)
            ),
            span,
            TypeErrorKind::TypeMismatch,
            expected,
            found,
        );
        false
    }

    /// B-2026-08-08-24 — an explicit closure-parameter annotation still WINS
    /// over the combinator's seed, but it no longer wins SILENTLY when the seed
    /// says the payload is BORROWED and the annotation claims it owned.
    ///
    /// ```text
    /// let out: Vec[String] = vec![f"hi", f"yo"];
    /// out.first().map(|x: String| x.to_uppercase())   // <- rejected here
    /// ```
    ///
    /// `Vec.first()/.last()/.get()` mint `Option[ref T]`, so the mapper is
    /// handed a borrow. The annotation used to be taken at face value and the
    /// seed dropped on the floor (the `.or_else` at the call site), leaving the
    /// typechecker recording `Fn(ref String) -> String` for the same closure
    /// whose surface annotation said `String` — two phases disagreeing about
    /// one parameter, which codegen resolved by reading the borrow AS the owned
    /// value. Measured results of that: an empty `String`, a `Vec[i64].len()`
    /// of 0, and — for a scalar payload — a raw stack address printed as the
    /// program's answer (it varies run to run under ASLR).
    ///
    /// Rejecting is the answer the rest of the language already gives: the
    /// equivalent binding `let s: Option[String] = out.first();` is a type
    /// error today, for both heap AND scalar payloads. Kāra has no implicit
    /// deep copy and moving out of the borrowed container is unsound, so there
    /// is no coercion to reach for — `ref T` (or no annotation at all) is the
    /// only correct spelling, and both already compile and run correctly.
    ///
    /// Deliberately narrow, because the cost of a false positive here is
    /// rejecting a valid program:
    ///   * fires ONLY when the seed is `ref`/`mut ref` and the annotation is
    ///     not — an owned seed can never trip it;
    ///   * skips generic annotations (`TypeParam`/`TypeVar`), which may still
    ///     legitimately bind to a borrow;
    ///   * hand-rolled rather than delegated to `check_assignable`, whose
    ///     `scalar_reads_as_value` peel peels `ref i64` to `i64` and would wave
    ///     through the scalar case — the very shape that leaks an address.
    fn check_closure_param_annotation_against_seed(
        &mut self,
        annotated: &Type,
        seed: &Type,
        ty_expr: &TypeExpr,
    ) {
        if !matches!(seed, Type::Ref(_) | Type::MutRef(_)) {
            return;
        }
        // Refused already as an `own` parameter in a borrowed slot.
        if self.errors.iter().any(|e| e.span == ty_expr.span) {
            return;
        }
        if matches!(
            annotated,
            Type::Ref(_) | Type::MutRef(_) | Type::TypeParam(_) | Type::TypeVar(_)
        ) {
            return;
        }
        let want = type_display(seed);
        let got = type_display(annotated);
        self.errors.push(TypeError {
            message: format!(
                "expected '{want}', found '{got}'; this closure parameter is \
                 annotated as owned but receives a borrowed value; help: write \
                 `{want}` (or drop the annotation — it is inferred)"
            ),
            span: ty_expr.span,
            kind: TypeErrorKind::TypeMismatch,
            lint_name: None,
            // Machine-applicable: the annotation's own span is exactly the text
            // to replace, so `karac fix` can rewrite `|x: String|` to
            // `|x: ref String|` unattended.
            fix_it: Some(FixIt {
                span: ty_expr.span,
                replacement: want.clone(),
            }),
            class: class_for_type_error_kind(&TypeErrorKind::TypeMismatch),
            expected: Some(want),
            got: Some(got),
            help: None,
        });
    }

    /// Render `ty` for a diagnostic at `span`, preferring the surface spelling
    /// the author wrote. Today that means one thing: a `frozen` parameter read
    /// prints `frozen T` rather than the `ref T` it lowers to
    /// (B-2026-08-08-11). `karac fmt` solves the same problem the same way —
    /// it unwraps the borrow so `frozen N` round-trips instead of printing
    /// `frozen ref N`.
    pub(super) fn display_type_at_use(&self, ty: &Type, span: &Span) -> String {
        if !self
            .frozen_param_use_spans
            .contains(&SpanKey::from_span(span))
        {
            return type_display(ty);
        }
        match ty {
            Type::Ref(inner) => format!("frozen {}", type_display(inner)),
            other => type_display(other),
        }
    }

    /// Returns `true` iff the assignment is a once-callable closure flowing
    /// into a `Fn`-shaped slot. Both `Fn(...)` and `ref Fn(...)` slots
    /// reject `OnceFn` arguments — the callee in either case may invoke
    /// the parameter many times, which violates the once-callable contract.
    /// Refs on either side are stripped before comparison so cross-wrapping
    /// (e.g., bare `OnceFn` arg into `ref Fn` slot) is also recognized as
    /// the once-callability violation rather than a generic ref-mismatch.
    /// Step 3 / round 12.45.
    /// The statement at `stmt`, rendered with every `name` in it read as
    /// `{name}_ref`, when a later statement of its block mentions `name`
    /// again; `None` when nothing after it does (or it cannot be found), so
    /// a shadowing borrow is safe (B-2026-11-17-150).
    fn statement_rewritten_if_name_used_later(&self, stmt: Span, name: &str) -> Option<String> {
        use crate::span_visitor::MutVisitor;
        struct Find<'a> {
            at: Span,
            name: &'a str,
            found: Option<(Stmt, bool)>,
        }
        fn mentions_in(e: &mut Expr, name: &str) -> bool {
            let mut hit = false;
            crate::span_visitor::for_each_expr(e, &mut |x| {
                hit |= matches!(&x.kind, ExprKind::Identifier(b) if b == name);
            });
            hit
        }
        struct Mentions<'a>(&'a str, bool);
        impl MutVisitor for Mentions<'_> {
            fn span(&mut self, _: &mut Span) {}
            fn expr(&mut self, e: &mut Expr) {
                self.1 |= matches!(&e.kind, ExprKind::Identifier(b) if b == self.0);
            }
        }
        impl MutVisitor for Find<'_> {
            fn span(&mut self, _: &mut Span) {}
            fn block(&mut self, b: &mut Block) {
                if self.found.is_some() {
                    return;
                }
                let Some(i) = b.stmts.iter().position(|s| {
                    s.span.offset == self.at.offset && s.span.length == self.at.length
                }) else {
                    return;
                };
                let mut later = Mentions(self.name, false);
                for s in &mut b.stmts[i + 1..] {
                    crate::span_visitor::walk_stmt_mut_with(s, &mut later);
                }
                if let Some(e) = b.final_expr.as_mut() {
                    later.1 |= mentions_in(e, self.name);
                }
                self.found = Some((b.stmts[i].clone(), later.1));
            }
        }
        let inside = |sp: &Span| sp.offset <= stmt.offset && stmt.offset < sp.offset + sp.length;
        let mut item = self
            .program
            .items
            .iter()
            .find(|it| match it {
                Item::Function(f) => inside(&f.span),
                Item::ImplBlock(imp) => inside(&imp.span),
                Item::TraitDef(t) => inside(&t.span),
                _ => false,
            })?
            .clone();
        let mut find = Find {
            at: stmt,
            name,
            found: None,
        };
        crate::span_visitor::walk_item_mut_with(&mut item, &mut find);
        let (mut node, used_later) = find.found?;
        if !used_later {
            return None;
        }
        struct Rename<'a>(&'a str);
        impl MutVisitor for Rename<'_> {
            fn span(&mut self, _: &mut Span) {}
            fn expr(&mut self, e: &mut Expr) {
                if matches!(&e.kind, ExprKind::Identifier(b) if b == self.0) {
                    e.kind = ExprKind::Identifier(format!("{}_ref", self.0));
                }
            }
        }
        crate::span_visitor::walk_stmt_mut_with(&mut node, &mut Rename(name));
        Some(crate::formatter::render_stmt(&node))
    }

    fn is_once_into_fn_shape(expected: &Type, found: &Type) -> bool {
        fn unwrap(t: &Type) -> &Type {
            match t {
                Type::Ref(inner) | Type::MutRef(inner) => unwrap(inner),
                _ => t,
            }
        }
        matches!(
            (unwrap(expected), unwrap(found)),
            (Type::Function { .. }, Type::OnceFunction { .. })
        )
    }

    /// v2 typed HIR: record `ty` as the type of `id`. A later record for the
    /// same node wins, as in `expr_types` (a checking-position type overrides
    /// the synthesized one).
    pub(super) fn record_node_type(&mut self, id: crate::ids::NodeId, ty: &Type) {
        if !id.is_dummy() {
            self.node_types
                .insert(id, (ty.clone(), self.current_generic_frame));
        }
    }

    /// Record a method call's `Type.method` callee key, by span for the
    /// legacy backends and by the enclosing call's node for typed HIR.
    pub(super) fn record_method_callee(&mut self, key: SpanKey, callee: String) {
        if self.blanket_method_spans.contains(&key) {
            return;
        }
        if let Some((node, call_key)) = self.current_call_node {
            if call_key == key && !node.is_dummy() {
                self.node_method_callees.insert(node, callee.clone());
            }
        }
        self.method_callee_types.insert(key, callee);
    }

    /// Record the `Type.method` the operator at `span` runs, under the node
    /// of the operator being checked (an `assert_eq` call's node for its
    /// comparison).
    pub(super) fn record_operator_callee(&mut self, span: &Span, callee: String) {
        let key = SpanKey::from_span(span);
        let node = [self.current_op_node, self.current_call_node]
            .into_iter()
            .flatten()
            .find(|(node, k)| *k == key && !node.is_dummy());
        if let Some((node, _)) = node {
            self.node_operator_calls.insert(node, callee);
        }
    }

    /// Record the impl-parameter bindings of a method call on a named
    /// receiver, for the dispatch paths that do not pass through
    /// `record_node_impl_subs` (the builtin `Column` / `Tensor` surfaces among
    /// them). The impl is the one generic impl of `type_name` that declares
    /// `method` and whose target matches the receiver; with more than one
    /// match nothing is recorded, rather than a guess. Entries already
    /// recorded for the call are kept.
    pub(super) fn record_node_receiver_impl_subs(
        &mut self,
        span: &Span,
        receiver: &Type,
        type_name: &str,
        method: &str,
    ) {
        let Some((node, key)) = self.current_call_node else {
            return;
        };
        if key != SpanKey::from_span(span) || node.is_dummy() {
            return;
        }
        self.record_receiver_impl_subs_at(node, receiver, type_name, method);
    }

    /// [`Self::record_node_receiver_impl_subs`] for the call `node`.
    pub(super) fn record_receiver_impl_subs_at(
        &mut self,
        node: crate::ids::NodeId,
        receiver: &Type,
        type_name: &str,
        method: &str,
    ) {
        fn bind(
            pat: &Type,
            actual: &Type,
            params: &[String],
            out: &mut std::collections::HashMap<String, Type>,
        ) -> bool {
            match (pat, actual) {
                (Type::TypeParam(n), _) if params.contains(n) => {
                    out.entry(n.clone()).or_insert_with(|| actual.clone()) == actual
                }
                (Type::Named { name: a, args: x }, Type::Named { name: b, args: y }) => {
                    a == b
                        && x.len() == y.len()
                        && x.iter().zip(y).all(|(p, t)| bind(p, t, params, out))
                }
                (Type::Tuple(x), Type::Tuple(y)) => {
                    x.len() == y.len() && x.iter().zip(y).all(|(p, t)| bind(p, t, params, out))
                }
                (Type::Ref(p), Type::Ref(t)) | (Type::MutRef(p), Type::MutRef(t)) => {
                    bind(p, t, params, out)
                }
                _ => pat == actual,
            }
        }
        let mut recv = receiver;
        while let Type::Ref(t) | Type::MutRef(t) = recv {
            recv = t;
        }
        let Type::Named { args, .. } = recv else {
            return;
        };
        let mut found: Option<std::collections::HashMap<String, Type>> = None;
        for imp in &self.env.impls {
            let Some(gp) = imp.generic_params.as_ref() else {
                continue;
            };
            if imp.target_type != type_name
                || !imp.methods.contains_key(method)
                || imp.target_generic_args.len() != args.len()
            {
                continue;
            }
            let params: Vec<String> = gp.params.iter().map(|p| p.name.clone()).collect();
            let mut out = std::collections::HashMap::new();
            let all = imp
                .target_generic_args
                .iter()
                .zip(args)
                .all(|(p, t)| bind(p, t, &params, &mut out));
            if !all || params.iter().any(|p| !out.contains_key(p)) {
                continue;
            }
            if found.is_some() {
                return;
            }
            found = Some(out);
        }
        if let Some(out) = found {
            let frame = self.node_call_subs.entry(node).or_default();
            for (n, t) in out {
                frame.entry(n).or_insert(t);
            }
        }
    }

    /// Whether `ty` names a generic parameter that is not in scope where the
    /// node being recorded sits: a leftover from a signature, such as the
    /// `Option[T]` a bare `None` synthesizes before its context decides `T`.
    pub(super) fn mentions_foreign_param(&self, ty: &Type) -> bool {
        fn walk(ty: &Type, scope: &[String]) -> bool {
            match ty {
                Type::TypeParam(n) => !scope.iter().any(|s| s == n),
                Type::Tuple(ts) => ts.iter().any(|t| walk(t, scope)),
                Type::Named { args, .. } => args.iter().any(|t| walk(t, scope)),
                Type::Array { element, .. }
                | Type::Vector { element, .. }
                | Type::Slice { element, .. } => walk(element, scope),
                Type::Ref(t) | Type::MutRef(t) | Type::Weak(t) | Type::Rc(t) | Type::Arc(t) => {
                    walk(t, scope)
                }
                Type::Pointer { inner, .. } => walk(inner, scope),
                Type::Function {
                    params,
                    return_type,
                    ..
                }
                | Type::OnceFunction {
                    params,
                    return_type,
                    ..
                } => params.iter().any(|t| walk(t, scope)) || walk(return_type, scope),
                _ => false,
            }
        }
        let scope = self
            .node_generic_frames
            .get(self.current_generic_frame as usize)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        walk(ty, scope)
    }

    /// `ty` with every generic parameter not in scope here (see
    /// `mentions_foreign_param`) a fresh variable.
    pub(super) fn foreign_params_as_vars(&mut self, ty: &Type) -> Type {
        let mut names = Vec::new();
        expr_method_call::collect_type_param_names(ty, &mut names);
        let scope = self
            .node_generic_frames
            .get(self.current_generic_frame as usize)
            .cloned()
            .unwrap_or_default();
        let subs: std::collections::HashMap<String, types::SubstValue> = names
            .into_iter()
            .filter(|n| !scope.contains(n))
            .map(|n| (n, types::SubstValue::Type(self.env.fresh_type_var())))
            .collect();
        inference::substitute_type_params(ty, &subs)
    }

    /// `ty` with every generic parameter not in scope here (see
    /// `mentions_foreign_param`) written `_`, for a message.
    pub(super) fn blank_foreign_params(&self, ty: &Type) -> Type {
        fn walk(ty: &Type, scope: &[String]) -> Type {
            let w = |t: &Type| walk(t, scope);
            match ty {
                Type::TypeParam(n) if !scope.iter().any(|s| s == n) => Type::TypeParam("_".into()),
                Type::Tuple(ts) => Type::Tuple(ts.iter().map(w).collect()),
                Type::Named { name, args } => Type::Named {
                    name: name.clone(),
                    args: args.iter().map(w).collect(),
                },
                Type::Ref(t) => Type::Ref(Box::new(w(t))),
                Type::MutRef(t) => Type::MutRef(Box::new(w(t))),
                Type::Function {
                    params,
                    return_type,
                    ..
                } => {
                    let mut f = ty.clone();
                    if let Type::Function {
                        params: p,
                        return_type: r,
                        ..
                    } = &mut f
                    {
                        *p = params.iter().map(w).collect();
                        **r = w(return_type);
                    }
                    f
                }
                _ => ty.clone(),
            }
        }
        let scope = self
            .node_generic_frames
            .get(self.current_generic_frame as usize)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        walk(ty, scope)
    }

    /// Record a method call's impl-parameter bindings (read off the
    /// receiver's type) as part of the call's node-keyed type arguments, so a
    /// method's frame holds the impl's parameters as well as its own.
    /// Record that the method call at `span` resolved to the impl whose
    /// target is written at `target`, for typed HIR.
    pub(super) fn record_node_method_impl(&mut self, span: &Span, target: &Span) {
        let Some((node, key)) = self.current_call_node else {
            return;
        };
        if key != SpanKey::from_span(span) || node.is_dummy() {
            return;
        }
        self.node_method_impls
            .insert(node, SpanKey::from_span(target));
    }

    pub(super) fn record_node_impl_subs(
        &mut self,
        span: &Span,
        recv_subs: &std::collections::HashMap<String, types::SubstValue>,
    ) {
        let Some((node, key)) = self.current_call_node else {
            return;
        };
        if key != SpanKey::from_span(span) || node.is_dummy() {
            return;
        }
        let frame = self.node_call_subs.entry(node).or_default();
        for (name, sv) in recv_subs {
            if let types::SubstValue::Type(t) = sv {
                frame.insert(name.clone(), t.clone());
            }
        }
    }

    /// The node tables with every inference variable resolved through the
    /// final substitutions. An unsolved variable stays a `TypeVar`, which the
    /// typed-HIR builder reports instead of guessing.
    #[allow(clippy::type_complexity)]
    fn resolved_node_tables(
        &mut self,
    ) -> (
        FxHashMap<crate::ids::NodeId, (Type, u32)>,
        FxHashMap<crate::ids::NodeId, FxHashMap<String, Type>>,
    ) {
        let no_names: std::collections::HashMap<types::TypeVarId, String> =
            std::collections::HashMap::new();
        let no_const_names: std::collections::HashMap<types::ConstVarId, String> =
            std::collections::HashMap::new();
        let node_types = std::mem::take(&mut self.node_types);
        let node_call_subs = std::mem::take(&mut self.node_call_subs);
        // Every chain of variables made two links long first, so resolving
        // each node's type does not walk one again (B-2026-12-03-83).
        let vars: Vec<types::TypeVarId> = self.env.substitutions.keys().copied().collect();
        for v in vars {
            inference::resolve_var_compressing(v, &mut self.env.substitutions);
        }
        let resolve = |ty: &Type| {
            inference::resolve_type_vars(
                ty,
                &self.env.substitutions,
                &no_names,
                &self.env.const_substitutions,
                &no_const_names,
            )
        };
        let mut node_types: FxHashMap<_, _> = node_types
            .into_iter()
            .map(|(id, (ty, frame))| (id, (resolve(&ty), frame)))
            .collect();
        let links = std::mem::take(&mut self.node_type_links);
        refine_node_types_from_wholes(&mut node_types, &links, &self.node_generic_frames);
        // A call argument typed with a parameter its own call left undecided
        // takes the slot it was passed for, so the callee's arguments can be
        // read off it below: `bags.push(Bag.new())` is a `Bag[i64]`.
        for (id, slot) in std::mem::take(&mut self.node_type_slots) {
            let slot = resolve(&slot);
            let Some((ty, frame)) = node_types.get_mut(&id) else {
                continue;
            };
            let scope = self
                .node_generic_frames
                .get(*frame as usize)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if names_foreign_param(ty, scope)
                && !names_foreign_param(&slot, scope)
                && !exprs::contains_type_var(&slot)
                && same_named_head(ty, &slot)
            {
                *ty = slot;
            }
        }
        let mut node_call_subs: FxHashMap<_, FxHashMap<String, Type>> = node_call_subs
            .into_iter()
            .map(|(id, frame)| {
                let frame = frame.into_iter().map(|(n, t)| (n, resolve(&t))).collect();
                (id, frame)
            })
            .collect();
        // A call's type argument that inference never bound (`E` of
        // `Ok(5)`) is read off the call's own type, which the context fixed:
        // the callee's declared return type matched against it.
        for (&call, &callee) in &self.node_call_callees {
            let (Some((call_ty, _)), Some((Type::Function { return_type, .. }, frame))) =
                (node_types.get(&call), node_types.get(&callee))
            else {
                continue;
            };
            let scope = self
                .node_generic_frames
                .get(*frame as usize)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut bound = std::collections::HashMap::new();
            bind_params(return_type, call_ty, scope, &mut bound);
            let call_frame = node_call_subs.entry(call).or_default();
            for (name, ty) in bound {
                let caller_scope = self
                    .node_generic_frames
                    .get(node_types[&call].1 as usize)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                if !names_foreign_param(&ty, caller_scope) {
                    call_frame.entry(name).or_insert(ty);
                }
            }
        }
        // `collect`'s `ItemV` is the item read as a value (`i64` for a
        // `ref i64` item), unless the collection holds the references
        // themselves: `let v: Vec[ref i64] = a.iter().collect()` collects
        // `ref i64`, the `ItemV` its `C: FromIterator[ItemV]` bound asks for.
        for frame in node_call_subs.values_mut() {
            let (Some(v), Some(Type::Named { args, .. })) = (frame.get("ItemV"), frame.get("C"))
            else {
                continue;
            };
            // A tuple holding the references keeps them too (B-2026-10-26-3).
            if let [elem] = args.as_slice() {
                if elem != v && self.read_as_value(elem) == *v {
                    let elem = elem.clone();
                    frame.insert("ItemV".to_string(), elem);
                }
            }
        }
        (node_types, node_call_subs)
    }

    /// B-2026-10-15-54: an unsuffixed literal outside `i64` is legal only
    /// where an integer context range-checked it (`let a: u64 = ...`, a `u64`
    /// operand's peer, a `u128` argument). One no context reached has the
    /// default type, `i64`, and is out of range for it.
    /// design.md § Type inference: "Literals default last". Each literal
    /// variable recorded since `from` that nothing fixed takes `i64` or
    /// `f64`; then each literal is range-checked against the type it ended
    /// with, and the spans typed with one are re-read (B-2026-11-07-3).
    pub(super) fn default_literal_vars(&mut self, from: usize) {
        let from = from.min(self.body_literal_vars.len());
        let sites = self.body_literal_vars.split_off(from);
        for site in &sites {
            let root = inference::resolve_var_compressing(site.id, &mut self.env.substitutions);
            if let Type::TypeVar(r) = root {
                let default = match site.kind {
                    inference::LiteralKind::Int => Type::Int(IntSize::I64),
                    inference::LiteralKind::Float => Type::Float(types::FloatSize::F64),
                };
                self.env.substitutions.insert(r, default);
            }
        }
        let resolve = |this: &Self, t: &Type| {
            inference::resolve_type_vars(
                t,
                &this.env.substitutions,
                &std::collections::HashMap::new(),
                &this.env.const_substitutions,
                &std::collections::HashMap::new(),
            )
        };
        // Only once the outermost open body ends: an inner one's spans may
        // name an outer body's literals, which are still open.
        if from == 0 || self.body_literal_vars.is_empty() {
            for (id, n, span) in std::mem::take(&mut self.pending_const_shifts) {
                let t = resolve(self, &Type::TypeVar(id));
                self.check_shift_amount_value(n, &t, &span);
            }
            for (span, name, id, bounds) in std::mem::take(&mut self.pending_literal_bounds) {
                let t = resolve(self, &Type::TypeVar(id));
                if matches!(t, Type::TypeVar(_)) {
                    continue;
                }
                for bound in &bounds {
                    let Some(trait_name) = bound.path.last() else {
                        continue;
                    };
                    if !self.type_satisfies_bound(&t, trait_name) {
                        let message =
                            self.render_unsatisfied_bound_message(&name, trait_name, &t, bound);
                        self.type_error(message, span, TypeErrorKind::TypeMismatch);
                    }
                }
            }
            for (span, name, id) in std::mem::take(&mut self.pending_literal_call_subs) {
                let t = resolve(self, &Type::TypeVar(id));
                if !matches!(t, Type::TypeVar(_)) {
                    // Kept beside the parameters the call already recorded.
                    let key = SpanKey::from_span(&span);
                    let before = (
                        self.call_type_subs.remove(&key),
                        self.call_type_subs_mangle.remove(&key),
                        self.call_type_subs_te.remove(&key),
                    );
                    let one: std::collections::HashMap<String, Type> =
                        std::iter::once((name, t)).collect();
                    self.record_call_type_subs(&span, &one);
                    if let Some(old) = before.0 {
                        let f = self.call_type_subs.entry(key).or_default();
                        for (k, v) in old {
                            f.entry(k).or_insert(v);
                        }
                    }
                    if let Some(old) = before.1 {
                        let f = self.call_type_subs_mangle.entry(key).or_default();
                        for (k, v) in old {
                            f.entry(k).or_insert(v);
                        }
                    }
                    if let Some(old) = before.2 {
                        let f = self.call_type_subs_te.entry(key).or_default();
                        for (k, v) in old {
                            f.entry(k).or_insert(v);
                        }
                    }
                }
            }
            for key in std::mem::take(&mut self.literal_typed_spans) {
                if let Some(t) = self.expr_types.get(&key) {
                    if exprs::contains_type_var(t) {
                        let t = resolve(self, t);
                        self.expr_types.insert(key, t);
                    }
                }
            }
            // A comparison that left its literal open is judged at the type
            // the literal ended with (B-2026-11-14-1).
            for (left, right, span) in std::mem::take(&mut self.deferred_literal_compares) {
                let side = |this: &Self, e: &Expr| {
                    this.expr_types
                        .get(&SpanKey::from_span(&e.span))
                        .map(|t| expr_ops::strip_refs_for_compare(&resolve(this, t)).clone())
                };
                if let (Some(l), Some(r)) = (side(self, &left), side(self, &right)) {
                    self.reject_mixed_signedness_compare((&left, &l), (&right, &r), &span);
                }
            }
        }
        for site in &sites {
            let ty = resolve(self, &Type::TypeVar(site.id));
            // A literal a context typed directly was range-checked there.
            let Some(&(span, node)) = site.nodes.first() else {
                continue;
            };
            // A literal a context typed directly was range-checked there; one
            // whose node holds the variable, or what it was fixed to, is
            // checked here.
            let node_ty = self.node_types.get(&node).map(|(t, _)| t.clone());
            if let Some(t) = node_ty {
                if !matches!(t, Type::TypeVar(_)) && resolve(self, &t) != ty {
                    continue;
                }
            }
            if !inference::literal_takes(site.kind, &ty) {
                let what = match site.kind {
                    inference::LiteralKind::Int => "an integer literal",
                    inference::LiteralKind::Float => "a float literal",
                };
                self.type_error(
                    format!("expected '{}', found {what}", type_display(&ty)),
                    span,
                    TypeErrorKind::TypeMismatch,
                );
                continue;
            }
            if let (Some(value), Type::Int(_) | Type::UInt(_)) = (site.value, &ty) {
                // A literal only `u128` holds, left at the default, is
                // judged by `check_wide_int_literals`, which says to write
                // its `u128` suffix (B-2026-11-14-40); a printed one stays
                // open to here since B-2026-11-18-13.
                if ty == Type::Int(IntSize::I64) && self.is_unsuffixed_u128_literal(&span) {
                    continue;
                }
                self.wide_int_literals_judged
                    .insert(SpanKey::from_span(&span));
                self.check_int_literal_fits(value, &ty, &span, None);
            }
        }
    }

    fn check_wide_int_literals(&mut self) {
        let pending = std::mem::take(&mut self.wide_int_literals);
        for (span, value) in pending {
            if self
                .wide_int_literals_judged
                .insert(SpanKey::from_span(&span))
            {
                if self.is_unsuffixed_u128_literal(&span) {
                    // design.md § 8: an unsuffixed literal nothing types takes
                    // the `i64` default, so a magnitude in `u128`'s upper half
                    // is a range error there (B-2026-11-14-40). The parser's
                    // `u128` carrier only lets a `u128` context accept it.
                    self.type_error(
                        format!(
                            "integer literal {} out of range for 'i64' (expected {}..={}); \
                             help: an unsuffixed integer literal defaults to `i64`; \
                             write `{}u128` or annotate the binding `: u128`",
                            value as u128,
                            i64::MIN,
                            i64::MAX,
                            value as u128
                        ),
                        span,
                        TypeErrorKind::TypeMismatch,
                    );
                    continue;
                }
                self.check_int_literal_fits(value, &Type::Int(IntSize::I64), &span, None);
            }
        }
    }

    /// B-2026-11-16-340: an unsuffixed float literal is range-checked
    /// against the type its context gave it, as `1e39f32` is in the lexer
    /// (design.md §3), where `let a: f32 = 1e39;` was an `f32` infinity.
    fn check_narrow_float_literals(&mut self) {
        let pending = std::mem::take(&mut self.narrow_float_literals);
        let mut judged = FxHashSet::default();
        for (span, value) in pending {
            let key = SpanKey::from_span(&span);
            if !judged.insert(key) {
                continue;
            }
            let (suffix, name, max) = match self.expr_types.get(&key) {
                Some(Type::Float(FloatSize::F32)) => {
                    (crate::token::FloatSuffix::F32, "f32", "3.4028235e38")
                }
                Some(Type::Float(FloatSize::F16)) => {
                    (crate::token::FloatSuffix::F16, "f16", "65504.0")
                }
                Some(Type::Float(FloatSize::BF16)) => {
                    (crate::token::FloatSuffix::BF16, "bf16", "3.3895314e38")
                }
                _ => continue,
            };
            if !crate::lexer::float_literal_overflows(value, Some(suffix)) {
                continue;
            }
            let shown = if value.abs() >= 1e16 {
                format!("{value:e}")
            } else {
                format!("{value:?}")
            };
            self.type_error(
                format!(
                    "float literal `{shown}` is out of range for '{name}', the type its \
                     context gives it (the largest finite value is {max}); write \
                     `{name}.INFINITY` for infinity"
                ),
                span,
                TypeErrorKind::TypeMismatch,
            );
        }
    }

    fn record_expr_type(&mut self, span: &Span, ty: &Type) {
        let key = SpanKey::from_span(span);
        // Capture the scope-dependent half of the clone predicate while the
        // enclosing bounds are still in scope (B-2026-09-03-26). Insert *or
        // remove* within this arm, mirroring the overwrite semantics of
        // `expr_types`: a span re-recorded as a DIFFERENT type parameter must
        // not keep the previous one's answer.
        //
        // There is deliberately no `else` clearing the entry when a span is
        // re-recorded as a concrete type. It would be dead work: the sweep in
        // `check()` consults this set only for spans whose FINAL type is still
        // a `TypeParam`, so an entry for a span that ended up concrete is
        // never read. Since this runs once per recorded expression, the whole
        // cost on non-generic code is the `matches!` — no hash probe.
        if let Type::TypeParam(p) = ty {
            if self.type_param_has_clone_bound(p) {
                self.typeparam_clone_bound_spans.insert(key);
            } else {
                self.typeparam_clone_bound_spans.remove(&key);
            }
        }
        // B-2026-09-10-13 — the INSTANTIATION half of
        // `validate_enum_payload_no_nested_enum`. That pass reads each variant's
        // DECLARED payload head, so `enum G[T] { X(T), Y }` shows it `T` and it
        // correctly says nothing; the nesting is created later, by the type
        // ARGUMENT at `G[Mono]` / `G[G[R2]]`, which no declaration-site walk can
        // see. Captured here rather than swept out of `expr_types` afterwards
        // because a `SpanKey` is `(offset, length)` with no line/column, so the
        // sweep could not render a diagnostic; this site still holds the real
        // `Span`. Same reason B-2026-09-03-26's clone predicate is captured here.
        //
        // Cost on code with no generic value enum is one `matches!` and one
        // `is_empty` — the watch map is empty, so there is no hash probe.
        if let Type::Named { name, args } = ty {
            if !args.is_empty() && !self.nested_enum_param_payloads.is_empty() {
                self.note_nested_enum_instantiation(name, args, span);
            }
        }
        // A type holding a literal's variable is re-read when its body ends
        // (B-2026-11-07-3): the ownership pass asks these spans whether a
        // value is `Copy`.
        if exprs::contains_type_var(ty) {
            let mut ids = Vec::new();
            exprs::type_var_ids(ty, &mut ids);
            if ids
                .iter()
                .any(|id| inference::literal_var_kind(*id).is_some())
            {
                self.literal_typed_spans.push(key);
            }
        }
        self.expr_types.insert(key, ty.clone());
    }

    // ── Check Items (Pass 2) ────────────────────────────────────

    // ── Match ───────────────────────────────────────────────────
}

fn has_unknown_lint(overrides: &[crate::lints::LintLevelOverride]) -> bool {
    overrides
        .iter()
        .any(|ov| crate::lints::lint_by_name(&ov.lint).is_none())
}

/// Extract `(span, lint_name)` for every `#[allow(NAME)]` whose
/// `NAME` appears in `cli.forbidden`. Helper for
/// `emit_forbidden_lint_allow_errors` (slice 4b polish). Captures
/// by value so the caller can drain into `type_error` without
/// holding a borrow of the program AST.
fn collect_forbidden_allows(
    overrides: &[crate::lints::LintLevelOverride],
    cli: &crate::lints::CliLintOverrides,
    out: &mut Vec<(Span, String)>,
) {
    for ov in overrides {
        if ov.level == crate::lints::LintLevel::Allow && cli.is_forbidden(&ov.lint) {
            out.push((ov.span, ov.lint.clone()));
        }
    }
}

/// Extract every `#[expect(unfulfilled_lint_expectation)]` span
/// from an `lint_overrides` slice (slice 5 circular-guard pre-pass).
/// The form would be inert: the unfulfilled warning the expect
/// silences would itself fulfil the expect, so no signal ever
/// surfaces — the spec rejects the form outright with
/// `E_EXPECT_ON_UNFULFILLED`.
fn collect_expect_on_unfulfilled(
    overrides: &[crate::lints::LintLevelOverride],
    out: &mut Vec<Span>,
) {
    for ov in overrides {
        if ov.level == crate::lints::LintLevel::Expect && ov.lint == "unfulfilled_lint_expectation"
        {
            out.push(ov.span);
        }
    }
}

/// Collect every `Expect` override whose `(span.offset, lint_name)`
/// key is *not* in `fulfilled` — these are the unfulfilled
/// expectations that the slice-5 end-of-typecheck sweep emits.
/// Captures the outer (impl-block) and inner (item) cascade frames
/// alongside each emission so the caller can push them in the right
/// order, matching the cascade-walker shape that
/// `emit_unknown_lint_warnings` already uses for self-suppression.
fn collect_unfulfilled_expects(
    overrides: &[crate::lints::LintLevelOverride],
    fulfilled: &FxHashSet<(usize, String)>,
    outer_frame: Vec<crate::lints::LintLevelOverride>,
    inner_frame: Vec<crate::lints::LintLevelOverride>,
    out: &mut Vec<(
        Vec<crate::lints::LintLevelOverride>,
        Vec<crate::lints::LintLevelOverride>,
        Span,
        String,
    )>,
) {
    for ov in overrides {
        if ov.level == crate::lints::LintLevel::Expect
            && !fulfilled.contains(&(ov.span.offset, ov.lint.clone()))
            // Skip the rejected-at-pre-pass `unfulfilled_lint_expectation`
            // name — the pre-pass already emitted E_EXPECT_ON_UNFULFILLED
            // for it; we don't also want to flag it as unfulfilled.
            && ov.lint != "unfulfilled_lint_expectation"
        {
            out.push((
                outer_frame.clone(),
                inner_frame.clone(),
                ov.span,
                ov.lint.clone(),
            ));
        }
    }
}

/// The lint levels in force around the statement keyed `at`, outermost first:
/// its impl block's, its function's or method's, then those of each enclosing
/// statement in `stmts`. A frame read last-first gives the innermost its say.
fn enclosing_lint_levels(
    program: &Program,
    stmts: &[(
        &crate::resolver::SpanKey,
        &Vec<crate::lints::LintLevelOverride>,
    )],
    at: &crate::resolver::SpanKey,
) -> Vec<crate::lints::LintLevelOverride> {
    let inside = |span: &Span| span.offset <= at.0 && at.0 + at.1 <= span.offset + span.length;
    let mut out = Vec::new();
    for item in &program.items {
        match item {
            Item::Function(f) if inside(&f.span) => out.extend(f.lint_overrides.iter().cloned()),
            Item::ImplBlock(imp) if inside(&imp.span) => {
                out.extend(imp.lint_overrides.iter().cloned());
                for impl_item in &imp.items {
                    if let ImplItem::Method(f) = impl_item {
                        if inside(&f.span) {
                            out.extend(f.lint_overrides.iter().cloned());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    // Enclosing statements, widest first.
    let mut around: Vec<_> = stmts
        .iter()
        .filter(|(k, _)| (k.0, k.1) != (at.0, at.1) && k.0 <= at.0 && at.0 + at.1 <= k.0 + k.1)
        .collect();
    around.sort_by_key(|(k, _)| std::cmp::Reverse(k.1));
    for (_, overs) in around {
        out.extend(overs.iter().cloned());
    }
    out
}

/// The attribute that sets `lint`'s level at `span`, innermost first: a
/// statement's at exactly `span`, the statements around it, then its
/// function's and its impl block's. `None` when no attribute in scope names
/// the lint. For a lint reported after typechecking, from source text
/// (`crate::style_lints`).
pub(crate) fn attribute_lint_level_at(
    program: &Program,
    span: &Span,
    lint: &str,
) -> Option<crate::lints::LintLevelOverride> {
    let stmts: Vec<_> = program.stmt_lint_overrides.iter().collect();
    let at = crate::resolver::SpanKey::from_span(span);
    let mut frames = enclosing_lint_levels(program, &stmts, &at);
    if let Some(own) = program.stmt_lint_overrides.get(&at) {
        frames.extend(own.iter().cloned());
    }
    frames.into_iter().rev().find(|ov| ov.lint == lint)
}

/// The item's own lint overrides (the attached `#[allow]` / `#[warn]`
/// / `#[deny]` / `#[expect]` slice from slice 4a). `None` for item
/// kinds that don't carry attributes (`Import`, etc.) —
/// callers skip them. `ImplBlock` returns the *block's* overrides;
/// per-method overrides are walked separately at the call site.
fn item_own_lint_overrides(item: &Item) -> Option<&[crate::lints::LintLevelOverride]> {
    match item {
        Item::Function(f) => Some(&f.lint_overrides),
        Item::StructDef(s) => Some(&s.lint_overrides),
        Item::EnumDef(e) => Some(&e.lint_overrides),
        Item::TraitDef(t) => Some(&t.lint_overrides),
        Item::TraitAlias(t) => Some(&t.lint_overrides),
        Item::MarkerTrait(t) => Some(&t.lint_overrides),
        Item::ImplBlock(i) => Some(&i.lint_overrides),
        Item::ConstDecl(c) => Some(&c.lint_overrides),
        Item::TypeAlias(t) => Some(&t.lint_overrides),
        Item::DistinctType(d) => Some(&d.lint_overrides),
        _ => None,
    }
}

/// Does `ty` name a generic parameter outside `scope`, or an unsolved
/// variable?
fn names_foreign_param(ty: &Type, scope: &[String]) -> bool {
    match ty {
        Type::TypeParam(n) => !scope.iter().any(|s| s == n),
        Type::TypeVar(_) => true,
        Type::Tuple(ts) => ts.iter().any(|t| names_foreign_param(t, scope)),
        Type::Named { args, .. } => args.iter().any(|t| names_foreign_param(t, scope)),
        Type::Array { element, .. }
        | Type::Vector { element, .. }
        | Type::Slice { element, .. } => names_foreign_param(element, scope),
        Type::Ref(t) | Type::MutRef(t) | Type::Weak(t) | Type::Rc(t) | Type::Arc(t) => {
            names_foreign_param(t, scope)
        }
        Type::Pointer { inner, .. } => names_foreign_param(inner, scope),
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
            params.iter().any(|t| names_foreign_param(t, scope))
                || names_foreign_param(return_type, scope)
        }
        _ => false,
    }
}

/// Both are the same named type with the same number of arguments.
fn same_named_head(a: &Type, b: &Type) -> bool {
    matches!(
        (a, b),
        (Type::Named { name: x, args: xs }, Type::Named { name: y, args: ys })
            if x == y && xs.len() == ys.len()
    )
}

/// Bind the generic parameters `pattern` names (outside `scope`) to the
/// matching parts of `actual`. The first binding of a parameter wins.
pub(super) fn bind_params(
    pattern: &Type,
    actual: &Type,
    scope: &[String],
    out: &mut std::collections::HashMap<String, Type>,
) {
    match (pattern, actual) {
        (Type::TypeParam(n), t) if !scope.iter().any(|s| s == n) => {
            out.entry(n.clone()).or_insert_with(|| t.clone());
        }
        (Type::Tuple(xs), Type::Tuple(ys)) if xs.len() == ys.len() => {
            for (x, y) in xs.iter().zip(ys) {
                bind_params(x, y, scope, out);
            }
        }
        (Type::Named { name: a, args: xs }, Type::Named { name: b, args: ys })
            if a == b && xs.len() == ys.len() =>
        {
            for (x, y) in xs.iter().zip(ys) {
                bind_params(x, y, scope, out);
            }
        }
        (Type::Ref(x), Type::Ref(y)) | (Type::MutRef(x), Type::MutRef(y)) => {
            bind_params(x, y, scope, out)
        }
        // A const parameter binds as the length of a `()` array, the way a
        // call records it (B-2026-11-06-17).
        (
            Type::Array {
                element: x,
                size: ConstArg::ConstParam(n),
            },
            Type::Array { element: y, size },
        ) if !scope.iter().any(|s| s == n)
            && matches!(size, ConstArg::Literal(_) | ConstArg::ConstParam(_)) =>
        {
            out.entry(n.clone()).or_insert_with(|| Type::Array {
                element: Box::new(Type::Unit),
                size: size.clone(),
            });
            bind_params(x, y, scope, out)
        }
        (Type::Array { element: x, .. }, Type::Array { element: y, .. })
        | (Type::Slice { element: x, .. }, Type::Slice { element: y, .. }) => {
            bind_params(x, y, scope, out)
        }
        _ => {}
    }
}

/// How a node's type follows from another node's: see
/// `TypeChecker::node_type_links`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum PartOf {
    /// The same type: a branch of an `if` or `match`, a block's tail.
    Same,
    /// Element `i` of a tuple.
    TupleElem(usize),
    /// The element of an array or `Vec`.
    Elem,
    /// Argument `index` of a call whose callee expression is `callee`: the
    /// callee's declared parameter type, with the generic parameters bound by
    /// matching its declared return type against the call's type. This is how
    /// `None` in `Ok(None)` gets `Option[i64]` from the call's
    /// `Result[Option[i64], i64]`.
    CallArg {
        callee: crate::ids::NodeId,
        index: usize,
    },
}

/// A synthesized type that still names a generic parameter of some signature
/// (`None` as `Option[T]`, `Ho.Empty` as `Ho[T]`) is less precise than the
/// type of the whole it is part of: `None` in `if c { a } else { None }` has
/// the `if`'s `Option[R]`, and `Result.Ok(x)` in `(mk(1), Result.Ok(x))`
/// passed as `(R, Result[R, String])` has `Result[R, String]`. This replaces
/// such a part's type by the projection of its whole's, once inference has
/// resolved both. Links are applied whole-first (reverse recording order), so
/// a refinement reaches nested parts. Only a part whose type names a foreign
/// parameter is replaced, and only by a type with the same head and none.
pub(crate) fn refine_node_types_from_wholes(
    node_types: &mut FxHashMap<crate::ids::NodeId, (Type, u32)>,
    links: &[(crate::ids::NodeId, crate::ids::NodeId, PartOf)],
    frames: &[Vec<String>],
) {
    fn same_head(a: &Type, b: &Type) -> bool {
        match (a, b) {
            (Type::Named { name: x, args: xs }, Type::Named { name: y, args: ys }) => {
                x == y && xs.len() == ys.len()
            }
            (Type::Tuple(xs), Type::Tuple(ys)) => xs.len() == ys.len(),
            _ => std::mem::discriminant(a) == std::mem::discriminant(b),
        }
    }
    let scope = |frame: u32| frames.get(frame as usize).map(Vec::as_slice).unwrap_or(&[]);
    for &(part, whole, how) in links.iter().rev() {
        let Some((whole_ty, whole_frame)) = node_types.get(&whole) else {
            continue;
        };
        let projected = match (how, whole_ty) {
            (PartOf::Same, t) => t.clone(),
            (PartOf::TupleElem(i), Type::Tuple(ts)) => match ts.get(i) {
                Some(t) => t.clone(),
                None => continue,
            },
            (PartOf::Elem, Type::Array { element, .. }) => (**element).clone(),
            (PartOf::Elem, Type::Named { name, args }) if name == "Vec" && args.len() == 1 => {
                args[0].clone()
            }
            (PartOf::CallArg { callee, index }, call_ty) => {
                let Some((
                    Type::Function {
                        params,
                        return_type,
                        ..
                    }
                    | Type::OnceFunction {
                        params,
                        return_type,
                        ..
                    },
                    callee_frame,
                )) = node_types.get(&callee)
                else {
                    continue;
                };
                let Some(param) = params.get(index) else {
                    continue;
                };
                let mut bound = std::collections::HashMap::new();
                bind_params(return_type, call_ty, scope(*callee_frame), &mut bound);
                let subs = bound
                    .into_iter()
                    .map(|(n, t)| (n, types::SubstValue::Type(t)))
                    .collect();
                inference::substitute_type_params(param, &subs)
            }
            _ => continue,
        };
        if names_foreign_param(&projected, scope(*whole_frame)) {
            continue;
        }
        let Some((part_ty, part_frame)) = node_types.get_mut(&part) else {
            continue;
        };
        if names_foreign_param(part_ty, scope(*part_frame)) && same_head(part_ty, &projected) {
            *part_ty = projected;
        }
    }
}

/// A function type's parameters, return type and whether it is `OnceFn`.
fn fn_parts(t: &Type) -> Option<(&[Type], &Type, bool)> {
    match t {
        Type::Function {
            params,
            return_type,
            ..
        } => Some((params, return_type, false)),
        Type::OnceFunction {
            params,
            return_type,
            ..
        } => Some((params, return_type, true)),
        _ => None,
    }
}

/// The library's provider trait for a program-rooted resource
/// (core-semantics.md §14.7).
pub(crate) fn library_provider_trait(resource: &str) -> Option<&'static str> {
    match resource {
        "Env" => Some("EnvProvider"),
        "Clock" => Some("ClockProvider"),
        "RandomSource" => Some("RandomProvider"),
        "Stdout" => Some("StdoutProvider"),
        "Stderr" => Some("StderrProvider"),
        "Stdin" => Some("StdinProvider"),
        "FileSystem" => Some("FileSystemProvider"),
        "Network" => Some("NetworkProvider"),
        _ => None,
    }
}

/// `E_IMPL_TRAIT_ASSOC_MISMATCH`: a return-position `impl Trait[A = P]`
/// whose witness `found` declares `A = actual`.
fn assoc_mismatch_message(
    trait_name: &str,
    assoc: &str,
    promised: &Type,
    found: &Type,
    actual: &Type,
) -> String {
    let (promised, found, actual) = (
        type_display(promised),
        type_display(found),
        type_display(actual),
    );
    format!(
        "error[E_IMPL_TRAIT_ASSOC_MISMATCH]: function returns \
         `impl {trait_name}[{assoc} = {promised}]` but body type `{found}` \
         declares `{assoc} = {actual}`. An inline associated-type \
         binding is a promise to every caller — they type \
         `{assoc}` as `{promised}` on the strength of it — so the \
         witness must match it exactly. Change the binding to \
         `{assoc} = {actual}`, or return a type whose `{assoc}` is \
         `{promised}`."
    )
}
