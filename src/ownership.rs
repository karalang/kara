// src/ownership.rs

//! Ownership analysis for the Kāra language.
//!
//! Tracks value moves, detects use-after-move, infers parameter ownership
//! modes (own/ref/mut ref), and checks for ownership cycles in the type graph.

use crate::ast::*;
use crate::cfg::ConsumeOrigin;
use crate::rc_predicate::run_predicate_classified;
use crate::resolver::SpanKey;
use crate::token::Span;
use crate::typechecker::{FloatSize, IntSize, Type, TypeCheckResult, UIntSize};
use crate::use_classifier::ClassifierPrelude;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::{HashMap, HashSet};

mod block_stmt;
mod borrow;
mod capture_body;
mod closure_escape;
mod concurrent_shared;
mod d5_migrate;
mod elision;
mod expr_check;
mod fixed_array_fix;
mod frozen_escape;
mod frozen_freeze_site;
mod index_let;
pub use index_let::WrittenIndexLet;
mod par_capture_classify;
mod par_helpers;
mod rc_promote;
mod ref_return;

/// A `#[compiler_builtin]` function/method has a never-evaluated placeholder
/// body (its real behavior is a codegen/interpreter intercept), so the
/// ownership checker skips it — analyzing the placeholder would flag borrow
/// forms the surface language deliberately doesn't support (e.g. the
/// `Secret.expose` field-borrow placeholder spliced from `std.secret`).
fn is_compiler_builtin_fn(f: &Function) -> bool {
    f.attributes.iter().any(|a| a.is_bare("compiler_builtin"))
}

// Re-export for `cli::cmd_migrate` (phase-7 L215a): the migrate tool
// reuses `build_fix_diff_edits` + `BindingKind` to emit the same type-
// definition rewrite the `karac fix` diagnostic path produces, without
// having to fire the underlying `E_CONCURRENT_*_STRUCT` diagnostic.
// L215b1 adds `build_consumer_rewrite_edits_in_program`, the consumer-
// site write-rewrite walker the migrate tool runs after the type-def
// rewrite. L215b3 adds `ConsumerRewriteTypeCtx` so the migrate tool can
// thread typecheck-derived data (inferred-binding discovery + mutating-
// method-call classifier) when the full pipeline succeeded.
pub use d5_migrate::d5_own_param_edits;
pub use elision::{ElidedCluster, ElisionBlocked, ReturnedChain};

// These edit-builders are consumed only by `cli::cmd_migrate` / `cmd_fix`,
// and `crate::cli` is native-only (`#[cfg(not(target_arch = "wasm32"))]`),
// so the re-export is native-only too. The `concurrent_shared` module itself
// stays always-on — its `OwnershipChecker::check_concurrent_shared_struct`
// runs in the playground's ownership check — but its whole migrate/fix half
// is unreachable on wasm32; that dead code is allowed at the module head.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use concurrent_shared::{
    build_consumer_rewrite_edits_in_program, build_consumer_rewrite_edits_with_mut_fields,
    build_fix_diff_edits, build_fix_diff_edits_with_field_kinds, classify_field_wrap_kinds,
    collect_struct_mut_field_names, BindingKind, ConsumerRewriteTypeCtx, FieldWrapKind,
    ProjectMigrationFile,
};

// ── Core Types ──────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum OwnershipMode {
    Own,
    Ref,
    MutRef,
}

impl std::fmt::Display for OwnershipMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OwnershipMode::Own => write!(f, "own"),
            OwnershipMode::Ref => write!(f, "ref"),
            OwnershipMode::MutRef => write!(f, "mut ref"),
        }
    }
}

/// Collision-safe fallback for `method_arg_is_borrow_position` under the
/// parser's `MethodCall.span == receiver.span` aliasing. In a method CHAIN
/// (`a.zip_with(b, f).sum()`, `a.matmul(b).transpose()`) every call shares one
/// span, so the outer call's `method_callee_types` entry clobbers the inner's
/// and the span-keyed mode resolution names the WRONG method — the inner call's
/// borrowing `other: ref Self` arg then falls to the consume default and a later
/// reuse of that arg false-rejects as a use-after-move (B-2026-07-14-18 matmul,
/// B-2026-07-20-6 zip_with).
///
/// When the span-resolved key names a different method than the call actually
/// invokes, resolve the arg's borrow-ness by the call's method NAME instead:
/// `method_param_modes` is keyed by the `"Type.method"` STRING (populated from
/// the impl walk, not from spans), so it is immune to the collision. Return
/// `true` only when every `*.{method}` entry that HAS a param at `arg_index`
/// agrees it is a borrow (`Ref`/`MutRef`). An owned same-named arg forces the
/// conservative `false` — and because this call's own method is always present
/// in the string-keyed map, the fallback can never turn a genuine move into a
/// borrow; it only rescues the unambiguous all-borrow case.
/// Methods that call their closure argument during the call and keep no
/// reference to it: terminal iterator walks and in-place sorts. A lazy
/// adaptor (`map`, `filter`) is absent, since the iterator it returns holds
/// the closure.
pub(crate) fn method_runs_closure_without_keeping_it(method: &str) -> bool {
    matches!(
        method,
        "any"
            | "all"
            | "position"
            | "rposition"
            | "find"
            | "find_map"
            | "for_each"
            | "fold"
            | "reduce"
            | "count_where"
            | "min_by"
            | "max_by"
            | "min_by_key"
            | "max_by_key"
            | "sort_by"
            | "sort_by_key"
            | "retain"
            | "is_some_and"
            | "is_none_or"
            | "is_ok_and"
    )
}

/// An iterator adaptor that keeps the closure it is handed inside the
/// iterator it returns (`map`, `filter`, ..), or passes one through
/// (`rev`, `take`, ..). See [`method_drops_iterator_chain`].
pub(crate) fn method_is_lazy_adaptor(method: &str) -> bool {
    matches!(
        method,
        "map"
            | "filter"
            | "filter_map"
            | "flat_map"
            | "map_while"
            | "take_while"
            | "skip_while"
            | "inspect"
            | "scan"
            | "enumerate"
            | "rev"
            | "take"
            | "skip"
            | "step_by"
            | "peekable"
            | "cloned"
            | "copied"
            | "flatten"
            | "fuse"
    )
}

/// A method that drains an iterator into a value that is not one
/// (`collect`, `sum`, ..), or runs a closure without keeping it. Called
/// on a chain of [`method_is_lazy_adaptor`] calls, it is the chain's last
/// use: the chain is a temporary, so the closures its adaptors were
/// handed are dropped when the call returns.
pub(crate) fn method_drops_iterator_chain(method: &str) -> bool {
    method_runs_closure_without_keeping_it(method)
        || matches!(
            method,
            "collect"
                | "sum"
                | "product"
                | "count"
                | "min"
                | "max"
                | "last"
                | "nth"
                | "unzip"
                | "partition"
        )
}

/// The lowercase aliases of the ambient resources (design.md § I/O):
/// `fs.write(p, c)` calls `FileSystem.write`. Mirrors the typechecker's
/// identifier-receiver dispatch and codegen's `ambient_resource_for_alias`.
pub(crate) const AMBIENT_ALIASES: &[(&str, &str)] = &[
    ("env", "Env"),
    ("clock", "Clock"),
    ("rand", "RandomSource"),
    ("stdin", "Stdin"),
    ("stdout", "Stdout"),
    ("stderr", "Stderr"),
    ("fs", "FileSystem"),
];

/// The ambient resource an alias receiver names, `fs` → `FileSystem`.
pub(crate) fn ambient_resource_for_alias(alias: &str) -> Option<&'static str> {
    AMBIENT_ALIASES
        .iter()
        .find(|(a, _)| *a == alias)
        .map(|(_, r)| *r)
}

/// Whether argument `arg_index` of an ambient resource call (`fs.write(p,
/// c)`) is a borrow, from the resource's own declaration. Such a call is
/// typed through its alias and records no callee key, and a name lookup is
/// ambiguous (`ChildStdin.write` owns its argument). `None` when the call is
/// not one (B-2026-10-14-53).
pub(crate) fn ambient_arg_is_borrow(
    method_param_modes: &FxHashMap<String, Vec<OwnershipMode>>,
    method_call: &Expr,
    arg_index: usize,
) -> Option<bool> {
    let ExprKind::MethodCall { object, method, .. } = &method_call.kind else {
        return None;
    };
    let ExprKind::Identifier(alias) = &object.kind else {
        return None;
    };
    let resource = ambient_resource_for_alias(alias)?;
    let mode = method_param_modes
        .get(&format!("{resource}.{method}"))?
        .get(arg_index)?;
    Some(matches!(mode, OwnershipMode::Ref | OwnershipMode::MutRef))
}

/// `i64.parse(s)` / `u8.from_str_radix(s, 16)`: a number type's parser
/// reads its text (`parse(s: Str)`, docs/library/core-types.md § Parsing), so
/// under the v2 core the text argument is a borrow, a field of a value
/// included (B-2026-10-15-38).
pub(crate) fn numeric_parse_arg_is_borrow(method_call: &Expr, arg_index: usize) -> bool {
    let ExprKind::MethodCall { object, method, .. } = &method_call.kind else {
        return false;
    };
    arg_index == 0
        && core_rules()
        && matches!(method.as_str(), "parse" | "from_str_radix")
        && matches!(&object.kind, ExprKind::Identifier(t) if matches!(t.as_str(),
            "i8" | "i16" | "i32" | "i64" | "i128" | "isize"
            | "u8" | "u16" | "u32" | "u64" | "u128" | "usize"
            | "f32" | "f64"))
}

/// Whether argument `arg_index` of a method called on a `String` or `Str`
/// receiver is a borrow, decided by the receiver's type rather than the
/// method's name: the `String` declaration when there is one, and otherwise,
/// for the built-ins the standard library does not declare (`replacen`), a
/// read, since every argument of one is a needle, a replacement or a count.
/// The name lookup it replaces found an unrelated owned `find` (`Regex.find`,
/// `Iterator.find`) for a `Str` receiver, or no entry at all, and made the
/// argument a move (B-2026-10-15-23). `None` for any other receiver, and for
/// a method the `Str` view declares itself (its own key decides).
pub(crate) fn string_receiver_arg_is_borrow(
    tc: &crate::typechecker::TypeCheckResult,
    method_param_modes: &FxHashMap<String, Vec<OwnershipMode>>,
    method_call: &Expr,
    arg_index: usize,
) -> Option<bool> {
    let ExprKind::MethodCall { object, method, .. } = &method_call.kind else {
        return None;
    };
    let (ty, _) = tc.node_types.get(&object.id)?;
    let ty = match ty {
        Type::Ref(t) | Type::MutRef(t) => t.as_ref(),
        t => t,
    };
    let view = matches!(ty, Type::Named { name, args } if name == "StringSlice" && args.is_empty());
    if !view && !matches!(ty, Type::Str) {
        return None;
    }
    if view && method_param_modes.contains_key(&format!("StringSlice.{method}")) {
        return None;
    }
    if let Some(modes) = method_param_modes.get(&format!("String.{method}")) {
        return modes
            .get(arg_index)
            .map(|m| matches!(m, OwnershipMode::Ref | OwnershipMode::MutRef));
    }
    crate::typechecker::STRING_BUILTIN_METHODS
        .contains(&method.as_str())
        .then_some(true)
}

/// Whether argument `arg_index` of a method called on a `Vec`, an `Array`
/// or a `Slice` is a borrow, decided by the receiver's type: the `Vec`
/// declaration when there is one, else the `Slice` one, since a `Vec` finds
/// every `Slice` method (B-2026-10-23-5). The name lookup it stands before
/// took `words.join(sep)`'s `sep` for a move because `LazyFrame.join` owns
/// its first argument, though `Slice.join(self, sep: Str)` reads it
/// (B-2026-11-20-150). `None` for any other receiver, or a method neither
/// declares.
pub(crate) fn sequence_receiver_arg_is_borrow(
    tc: &crate::typechecker::TypeCheckResult,
    method_param_modes: &FxHashMap<String, Vec<OwnershipMode>>,
    method_call: &Expr,
    arg_index: usize,
) -> Option<bool> {
    let ExprKind::MethodCall { object, method, .. } = &method_call.kind else {
        return None;
    };
    let (ty, _) = tc.node_types.get(&object.id)?;
    let ty = match ty {
        Type::Ref(t) | Type::MutRef(t) => t.as_ref(),
        t => t,
    };
    let sequence = matches!(ty, Type::Named { name, args } if name == "Vec" && args.len() == 1)
        || matches!(ty, Type::Array { .. } | Type::Slice { .. });
    if !sequence {
        return None;
    }
    let modes = method_param_modes
        .get(&format!("Vec.{method}"))
        .or_else(|| method_param_modes.get(&format!("Slice.{method}")))?;
    modes
        .get(arg_index)
        .map(|m| matches!(m, OwnershipMode::Ref | OwnershipMode::MutRef))
}

/// A named place and its projections: `w`, `w.p`, `w.ps[i].n`, `self.x`.
pub(crate) fn is_place_projection(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Identifier(_) | ExprKind::SelfValue => true,
        ExprKind::FieldAccess { object, .. }
        | ExprKind::TupleIndex { object, .. }
        | ExprKind::Index { object, .. } => is_place_projection(object),
        _ => false,
    }
}

/// The keys of a `"Type.method"` table by the method's name.
pub(crate) fn method_keys_by_name<V>(
    table: &FxHashMap<String, V>,
) -> FxHashMap<String, Vec<String>> {
    let mut out: FxHashMap<String, Vec<String>> = FxHashMap::default();
    for key in table.keys() {
        if let Some((_, name)) = key.rsplit_once('.') {
            out.entry(name.to_string()).or_default().push(key.clone());
        }
    }
    out
}

pub(crate) fn arg_is_borrow_by_method_name(
    method_param_modes: &FxHashMap<String, Vec<OwnershipMode>>,
    keys_by_name: &FxHashMap<String, Vec<String>>,
    method: &str,
    arg_index: usize,
) -> bool {
    let mut saw_borrow = false;
    let keys = keys_by_name.get(method).map_or(&[][..], Vec::as_slice);
    for modes in keys.iter().filter_map(|k| method_param_modes.get(k)) {
        match modes.get(arg_index) {
            Some(OwnershipMode::Ref | OwnershipMode::MutRef) => saw_borrow = true,
            // An owned same-named arg → ambiguous; stay with the conservative
            // consume default rather than risk under-consuming a real move.
            Some(OwnershipMode::Own) => return false,
            // Different arity (fewer params) — irrelevant to this arg position.
            None => {}
        }
    }
    saw_borrow
}

/// Does this `gpu.<op>(…)` call READ its buffer arguments rather than consume
/// them? (B-2026-08-20-23.)
///
/// Every whole-buffer `gpu.*` reduction, scan and product copies its elements
/// to the device and reads them back: the runtime entry points take `*const`
/// throughout (`karac_runtime_gpu_reduce_f32`, `_dot_f32`, `_prefix_sum_f32`,
/// `_matmul_f32`, …), and codegen only ever loads `{ptr, len}` out of the
/// argument — it frees a FRESH temp, and leaves a named binding alone. So `ref`
/// describes them and the consume default did not: the natural
///
/// ```text
/// match gpu.min(v) { ... }
/// match gpu.max(v) { ... }
/// ```
///
/// drew `value 'v' moved here, used again here` for two reads. Nothing
/// miscompiled — the binding still got exactly one scope-end free — which is
/// why this was a diagnostics defect and not a leak.
///
/// Matched on the RECEIVER as well as the name, unlike the tensor and
/// relational predicates nearby: `gpu` is a resolver-reserved magic module, so
/// `gpu.min` is unambiguous, and a user type with its own `.min(x)` taking an
/// owned argument keeps the consume default it should have.
///
/// NOT listed, deliberately: `dispatch` (its buffer feeds a map that returns a
/// fresh buffer), and `upload` / `download`, which really do move ownership
/// across the host/device boundary.
/// `ptr.mut(place)` / `ptr.const(place)`: the special forms that take a
/// place's address. Their argument is a place, never a value, so it is
/// read, not consumed. `mut` and `const` are keywords, so no user method
/// shares the names.
pub(crate) fn is_ptr_place_call(expr: &Expr) -> bool {
    let ExprKind::MethodCall { object, method, .. } = &expr.kind else {
        return false;
    };
    matches!(&object.kind, ExprKind::Identifier(n) if n == "ptr")
        && matches!(method.as_str(), "mut" | "const")
}

pub(crate) fn is_gpu_readonly_buffer_call(expr: &Expr) -> bool {
    let ExprKind::MethodCall { object, method, .. } = &expr.kind else {
        return false;
    };
    if !matches!(&object.kind, ExprKind::Identifier(n) if n == "gpu") {
        return false;
    }
    matches!(
        method.as_str(),
        "sum"
            | "prod"
            | "min"
            | "max"
            | "mean"
            | "variance"
            | "stddev"
            | "argmin"
            | "argmax"
            | "prefix_sum"
            // The two that read a SECOND buffer, so the rule has to cover
            // argument index 1 as well as 0.
            | "dot"
            | "matmul"
    )
}

/// Per-binding capture mode for `par {}` block captures — phase-7
/// codegen tracker line 227 (L227). Drives codegen's per-capture
/// lowering in `emit_par_branch_fn`: `Copy` keeps the existing
/// by-value-through-env behavior (primitives, pointers without
/// refcount concerns); `SharedRc` adds an atomic rc_inc in the branch
/// prologue and `track_rc_var` registration so the branch-exit
/// cleanup balances the refcount with an atomic rc_dec. Captures not
/// classified here fall through to `Copy` semantics — the latent
/// miscompile risk for owned heap types (Vec / String / owned struct)
/// is documented as a v1 limitation; the diagnostic for that case
/// piggybacks on the existing `E_CONCURRENT_SHARED_STRUCT` /
/// `E_CONCURRENT_PLAIN_STRUCT` family.
#[derive(Debug, Clone, PartialEq)]
pub enum ParCaptureMode {
    /// Primitive or pointer value with no refcount semantics. Pass
    /// by value through the env struct; no inc/dec, no cleanup
    /// registration. Default for i*, u*, f*, bool, char, and any
    /// type the classifier does not promote.
    Copy,
    /// `shared struct` / `shared enum` capture. Pointer copied
    /// through the env struct, but each branch's prologue emits one
    /// `atomic rc_inc` so the branch holds its own reference, paired
    /// with a `track_rc_var` so the branch-exit scope cleanup dec's
    /// it back. The parent's owning reference stays live across the
    /// par run (parent doesn't dec until `karac_par_run` returns).
    SharedRc,
}

/// A capture path recorded by the disjoint-closure-capture analyser
/// (line 353 phase-5 checklist — disjoint capture slice 1). A path
/// names a *place* inside an outer binding that the closure body
/// references — the root identifier plus zero-or-more field-projection
/// steps. Empty `projection` means "captured whole" (the closure body
/// references the bare binding, or references the root through a
/// stopping construct like an index, method call, or deref of a
/// borrow). Non-empty `projection` lists the field chain root-to-leaf
/// — `u.profile.name` → root `"u"`, projection `["profile", "name"]`.
/// Tuple-index access (`t.0`) extends the path with the index's
/// textual form (`"0"`) so the same path-set machinery covers both
/// struct-field and tuple-position projections uniformly.
///
/// Slice 1 records the *set* of paths the body touches per closure;
/// per-path mode inference (which path is `ref` vs `mut ref` vs `own`)
/// is slice 2. Borrow-checker integration that lets outer-scope sibling
/// paths remain accessible is slice 3. Stored on
/// `OwnershipCheckResult::closure_capture_paths`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CapturePath {
    pub root: String,
    pub projection: Vec<String>,
}

/// Why a closure body forced a particular root to be captured whole
/// (empty-projection `CapturePath`) — line 353 phase-5 checklist
/// disjoint-capture slice 6. Slice 1's path enumerator commits a root
/// as captured-whole when it hits a stopping construct (method call on
/// the root, index expression, deref of a captured borrow, by-value
/// pass to a function call) *or* when the body references the bare
/// identifier directly. The reason record names the construct so the
/// RC-fallback note (`emit_rc_fallback_notes`) can explain *why* the
/// natural sibling-path access pattern doesn't compose with the
/// closure's capture choice — the spec sentence: *"call to method
/// `User.foo` on `user` captures `user` whole — disjoint capture only
/// sees through field projections"*.
///
/// Stored in `OwnershipCheckResult::whole_root_capture_reasons` and
/// keyed by `(closure SpanKey, root name)`. When a body has multiple
/// stopping constructs for the same root (e.g., both `u.show()` and
/// `u[0]`), only the *first* construct encountered wins — the user
/// only needs one explanation to understand the whole-root choice, and
/// fixing it (e.g., hoisting one field access) typically reveals the
/// remaining constructs in turn. `BareIdentifier` is the lowest-
/// priority reason: it loses to any stopping construct seen later so
/// the note steers the user toward the construct most likely to be
/// rewritable.
#[derive(Debug, Clone, PartialEq)]
pub enum WholeRootCaptureReason {
    /// `u.method(args)` — method-call receiver. The captured root is
    /// the receiver (`u`), captured whole because disjoint capture
    /// cannot see through the method body to know which fields it
    /// reads. `method_name` is the bare method identifier; `call_span`
    /// is the span of the full `MethodCall` expression.
    MethodCall {
        method_name: String,
        call_span: Span,
    },
    /// `u[index]` — index expression on a captured root. Whole-root
    /// because the index value isn't statically known (and even when
    /// it is, the index projection has no field-name to subdivide on).
    Index { call_span: Span },
    /// `*u` — deref of a captured root that is a borrow. The deref
    /// reaches the pointee whole; the projection stops at the deref.
    Deref { call_span: Span },
    /// `f(u)` — bare-identifier pass to a function call (callee
    /// parameter takes the root by value). The pass collapses the
    /// projection chain to the bare root.
    ByValuePass { call_span: Span },
    /// The body references the root as a bare identifier (e.g., `u` on
    /// its own as the final expression of a block), without going
    /// through any stopping construct. This is the natural whole-root
    /// capture — not a "could be tighter" case. The note still mentions
    /// it so the user knows the closure body did directly name the
    /// whole binding.
    BareIdentifier,
}

impl WholeRootCaptureReason {
    /// Short prose snippet for the RC-fallback note tail. Used to
    /// build the spec-mandated *"because the body called method `…`
    /// on `…`"* explanation.
    pub fn describe(&self, root: &str) -> String {
        match self {
            WholeRootCaptureReason::MethodCall { method_name, .. } => format!(
                "the closure body called method `{}` on `{}` (disjoint capture only sees through field projections)",
                method_name, root,
            ),
            WholeRootCaptureReason::Index { .. } => format!(
                "the closure body indexed into `{}` (`{}[…]` captures `{}` whole — disjoint capture only sees through field projections)",
                root, root, root,
            ),
            WholeRootCaptureReason::Deref { .. } => format!(
                "the closure body dereferenced `{}` (`*{}` captures `{}` whole — disjoint capture only sees through field projections)",
                root, root, root,
            ),
            WholeRootCaptureReason::ByValuePass { .. } => format!(
                "the closure body passed `{}` by value to a function call (disjoint capture only sees through field projections)",
                root,
            ),
            WholeRootCaptureReason::BareIdentifier => {
                format!("the closure body referenced `{}` directly", root)
            }
        }
    }

    /// Span of the construct that triggered whole-root capture.
    /// Returned `None` for `BareIdentifier` — the body's reference is
    /// a leaf identifier with no enclosing construct span to label.
    pub fn span(&self) -> Option<&Span> {
        match self {
            WholeRootCaptureReason::MethodCall { call_span, .. }
            | WholeRootCaptureReason::Index { call_span }
            | WholeRootCaptureReason::Deref { call_span }
            | WholeRootCaptureReason::ByValuePass { call_span } => Some(call_span),
            WholeRootCaptureReason::BareIdentifier => None,
        }
    }

    /// Priority for the "first reason wins" merge rule: stopping
    /// constructs outrank `BareIdentifier`, so the note steers toward
    /// a rewritable construct when both apply to the same root.
    pub(crate) fn is_bare_identifier(&self) -> bool {
        matches!(self, WholeRootCaptureReason::BareIdentifier)
    }
}

/// A projection step from a root binding to a sub-place.
/// `Field("inner")` for `c.inner`, `Index` for `arr[i]` or `tup.0`,
/// `Range` for the half-open `v[a..b]` slice form (kept distinct from
/// scalar `Index` so future tighter analyses can treat range
/// projections separately).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Projection {
    Field(String),
    Index,
    Range,
}

/// A normalized place expression rooted at a named binding. Used by
/// the slice borrow tracker to attribute every slice view to the
/// original source binding (slice-of-slice resolves transitively to
/// the original `Vec` / `Array` / `Slice` storage). `projections`
/// lists the projection chain root-to-leaf — `c.inner[0]` → root
/// `"c"`, projections `[Field("inner"), Index]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PlaceExpr {
    pub root: String,
    pub projections: Vec<Projection>,
}

/// Kind of an active borrow tracked by Slice 2's conflict matrix.
/// `Imm*` / `Mut*` distinguish read vs. write borrows; `*Ref` /
/// `*Slice` distinguish the borrow form. The four-way split lets the
/// matrix emit shape-correct diagnostics — slice-vs-slice conflicts
/// route through `SliceBorrowConflict`, slice-vs-ref through
/// `CrossBorrowConflict`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BorrowKind {
    ImmRef,
    MutRef,
    ImmSlice,
    MutSlice,
}

impl BorrowKind {
    fn is_slice(&self) -> bool {
        matches!(self, BorrowKind::ImmSlice | BorrowKind::MutSlice)
    }
    fn is_mut(&self) -> bool {
        matches!(self, BorrowKind::MutRef | BorrowKind::MutSlice)
    }
}

/// A live borrow recorded against a source binding. Pushed at slice
/// creation sites (and at fn-call boundaries for the scoped ref-side
/// push) and drained at block exit when `scope_depth > current_scope_depth`.
#[derive(Debug, Clone)]
pub struct ActiveBorrow {
    pub kind: BorrowKind,
    pub source: PlaceExpr,
    pub span: Span,
    pub scope_depth: usize,
}

/// A live closure-induced borrow against a captured *path* — disjoint
/// capture slice 3 (line 353 phase-5 checklist). Pushed at closure-
/// expression sites for every `(CapturePath, OwnershipMode)` entry in
/// the slice-2 path-mode set with mode `Ref` or `MutRef` (`Own` paths
/// are consumes routed through the legacy `Moved` state machine, not
/// borrows). Drained at the same scope-exit drain that handles
/// `ActiveBorrow`. The conflict matrix is path-aware: a later consume
/// or mutation of the captured root only conflicts when the access
/// path bidirectionally prefix-overlaps a captured path (`captured.
/// projection` is a prefix of `access.projection` OR vice versa), so
/// two captures of disjoint fields under the same root coexist with
/// outer-scope access of a third sibling field without false
/// rejection.
#[derive(Debug, Clone)]
pub struct ActiveClosureCapture {
    pub path: CapturePath,
    pub mode: OwnershipMode,
    pub closure_span: Span,
    pub scope_depth: usize,
}

/// Shape of a slice-vs-slice / slice-vs-source-state-change conflict.
/// Used to route the rendered diagnostic message variant for
/// `error[E_SLICE_BORROW_CONFLICT]`. Cross-borrow conflicts (slice +
/// `ref T` / `mut ref T` of the same root) use a separate
/// `CrossBorrowConflict` variant so their diagnostic family stays
/// distinct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SliceConflictShape {
    /// Shape A: an immutable slice and a mutable slice both borrow
    /// the same source. Either order — the existing borrow may be
    /// imm and the new one mut, or vice versa.
    ImmSliceVsMutSlice,
    /// Shape B: two mutable slices of the same source.
    MutSliceVsMutSlice,
    /// Shape C: source binding consumed (moved) while a slice borrow
    /// is live.
    MoveOfBorrowed,
    /// Shape D: slice's lifetime extends past its source binding's
    /// scope (source dropped while slice still live). v1 detects this
    /// at block-exit drain when the source's scope is exiting and a
    /// slice into it was bound at a shallower scope.
    DropOfBorrowed,
}

#[derive(Debug, Clone)]
pub(crate) enum ValueState {
    Live,
    /// Declared via `let x: T;` (LetUninit) but not yet assigned.
    /// Reading errors with UseOfUninitialized; the first assignment
    /// promotes — to `Live` if `is_mut`, to `InitOnce` otherwise.
    Uninit {
        let_span: Span,
        name_span: Span,
        is_mut: bool,
    },
    /// A non-mut LetUninit binding that has been assigned exactly once.
    /// Reads succeed, but a second assignment errors (the binding was
    /// declared without `mut`). Per design.md "first assignment is
    /// initialization, not reassignment".
    InitOnce {
        first_assign: Span,
        /// The declaration's name, where the reassignment's fix writes
        /// `mut` (B-2026-11-21-74).
        name_span: Span,
    },
    /// The binding has been consumed at `at`. Round 12.42 collapsed
    /// the former `MoveKind` enum (Direct / BranchMerged /
    /// ClosureCapture / ContainerStore) into a single `Moved` state:
    /// the predicate pipeline now drives every diagnostic and every
    /// `rc_values` flavor decision (rounds 12.16 / 12.17 / 12.21 /
    /// 12.38), so the kind tag no longer routes anything. The legacy
    /// state machine's remaining job is binary — "is this binding
    /// live or moved?" — which feeds (a) `handle_moved_use`'s
    /// short-circuit on already-erroring identifier walks and
    /// (b) the closure-capture mode classifier in `check_expr_consuming`'s
    /// `Closure` arm (Live → consumed-by-body iff post-walk `Moved`).
    Moved {
        at: Span,
    },
}

/// Trigger that caused the compiler to insert RC for a value.
#[derive(Debug, Clone, PartialEq)]
pub enum RcTrigger {
    DirectReuseAfterConsume,
    ClosureCaptureWithOuterUse,
    /// Value moved into a container (a `mut ref self` method's owned arg)
    /// and used again after the call. Per design.md § Part 4 trigger 3.
    ContainerStoreWithSubsequentUse,
}

impl RcTrigger {
    pub fn label(&self) -> &'static str {
        match self {
            RcTrigger::DirectReuseAfterConsume => "direct re-use after consume",
            RcTrigger::ClosureCaptureWithOuterUse => "closure capture with outer use",
            RcTrigger::ContainerStoreWithSubsequentUse => "container store with subsequent use",
        }
    }
}

/// Per-binding RC fallback record. Recorded once per binding per
/// function the first time the trigger fires.
#[derive(Debug, Clone)]
pub struct RcEntry {
    pub binding: String,
    pub trigger: RcTrigger,
    pub consume_span: Span,
    pub other_use_span: Span,
    /// Optional type name of the binding (used for `@no_rc` enforcement).
    pub type_name: Option<String>,
}

// ── Errors ──────────────────────────────────────────────────────

/// A `mut` marker on an argument at a method parameter that does not
/// borrow mutably ([`OwnershipCheckResult::marked_method_non_mut_args`]).
#[derive(Debug, Clone)]
pub struct MarkedNonMutArg {
    /// The argument, marker included.
    pub span: Span,
    /// The bytes that delete the marker and the space after it.
    pub deletion: Option<(usize, usize)>,
}

#[derive(Debug, Clone)]
pub struct OwnershipError {
    pub message: String,
    pub span: Span,
    pub kind: OwnershipErrorKind,
    pub suggestion: Option<String>,
    /// Machine-applicable rewrite for the diagnostic, when one exists.
    /// Today: N0507 (UnusedMutCaptureNote) carries an edit replacing
    /// `mut ref` with `ref` over the closure prefix span. Other kinds
    /// emit `None` because their suggestions are descriptive prose.
    /// Boxed so the sparse `Some` case doesn't bloat the error vector
    /// past clippy's `result_large_err` / large-enum heuristics.
    pub replacement: Option<Box<crate::resolver::TextEdit>>,
    /// Secondary span carrying the consume site for `UseAfterMove`
    /// diagnostics. `span` is the offending later-use site; this field
    /// records *where* the binding was consumed. Threaded so REPL-aware
    /// diagnostic enrichment can map the consume site to its origin
    /// cell (see `Session::cell_for_span`). `None` for every other
    /// diagnostic kind.
    pub consume_span: Option<Span>,
}

/// Whether an ownership diagnostic of this kind STOPS A BUILD.
///
/// The ownership twin of [`crate::effectchecker::kind_blocks_production`], and
/// the single classifier behind the CLI's `has_fatal_ownership_errors` and the
/// E2E harnesses' `assert_ownership_clean`. Next to the enum for the same
/// reason: a variant added above is fatal by default.
///
/// The rule is deliberately stated as an EXCLUSION rather than a list of fatal
/// kinds. B-2026-07-31-29 had it the other way — only `ExclusiveBorrowAliasedArgs`
/// was promoted, so every other kind was silently advisory at the CLI layer and
/// `karac check` reported `error[ownership]` while `karac build` produced a
/// binary and exited 0 for the same program.
///
/// Advisory, both because production is DOCUMENTED to accept them:
///
///   * [`OwnershipErrorKind::RcFallbackNote`] — "Performance note … Not
///     blocking" at its definition; the RC it reports is inserted and correct.
///     It rides `notes` rather than `errors` today, so it is listed for
///     symmetry with the production gate rather than because it is reachable.
///   * [`OwnershipErrorKind::UseAfterMove`] — codegen defensive-copies the
///     reuse, so the binary is memory-safe, and the diagnostic carries a
///     machine-applicable `.clone()` fix precisely because the program
///     compiles and runs. Gating the suite on it would have made the
///     ~1000-fixture memory suite structurally unable to contain a single test
///     of the defensive-copy mechanism whose correctness that non-fatal status
///     depends on — which is how B-2026-08-10-21 (that copy never existed for
///     any heap type) survived undetected.
pub fn kind_blocks_production(kind: &OwnershipErrorKind) -> bool {
    !matches!(
        kind,
        OwnershipErrorKind::RcFallbackNote | OwnershipErrorKind::UseAfterMove
    )
}

#[derive(Debug, Clone, PartialEq)]
pub enum OwnershipErrorKind {
    UseAfterMove,
    /// Core §11.2: one `par` branch moves a binding another branch uses.
    /// Found as a use after a move when the move comes first in the
    /// source, and reported as the branch conflict (E0418) MIR's effect
    /// pass gives the other order (B-2026-11-15-128).
    ParBranchConflict,
    /// v2 core C3 (`docs/core-semantics.md` §3.7): a non-`Copy` value is moved
    /// out of a place its owner keeps, such as an element of a collection
    /// (`v[i]` in a moving position). Legacy copies it silently. Reported
    /// only by the strict commands (`karac check`, `karac fix`).
    MoveOutOfPlace,
    /// B-2026-09-08-3 — a `Drop`-bearing field was moved out of an owned,
    /// still-live struct, and the same base was then handed to a call that
    /// assigns that field. BLOCKING, unlike its `UseAfterMove` neighbour,
    /// because neither backend can compile it correctly: the move-out record
    /// both consult is per-FRAME, so the callee's assignment runs a `Drop`
    /// body over a husk the caller already gave away, and the value the callee
    /// stored never runs its own. See `crate::moved_field_refill` for the
    /// mechanism and for why the fix is a rejection rather than a repair.
    MovedFieldRefilledAcrossCall,
    /// B-2026-09-27-15 — a value whose type runs a user `Drop` body (its own,
    /// or one reachable inside it by value) would need RC fallback: it is
    /// moved and then used again on a path the move does not dominate (a move
    /// inside a loop that runs again, or on one branch before a later use).
    /// BLOCKING. RC fallback shares the value, and a `Drop` body has no shared
    /// meaning: whichever owner runs it leaves the others holding a destroyed
    /// value, and both backends ran it early, twice or over freed memory.
    RcFallbackOfDropType,
    /// B-2026-11-06-28 — a `defer` or `errdefer` block moves a binding of
    /// the enclosing scope. design.md §10: a cleanup block never captures by
    /// move; the bindings it uses must stay valid until the scope ends.
    MoveInCleanupBlock,
    OwnershipCycle,
    /// A value of a `@no_rc` type or inside a `#[no_rc]` function
    /// would require RC fallback.
    NoRcViolation,
    /// Performance note: the compiler inserted RC fallback. Not blocking.
    RcFallbackNote,
    /// A closure declared `ref |...|` or `mut ref |...|` consumed a
    /// captured value in its body. Per Rule 2½ K2 conflict table —
    /// declared mode is the floor; body usage may not exceed it.
    CaptureModeViolation,
    /// Read of a binding declared via `let x: T;` before any assignment
    /// reached this program point. Definite-assignment failure.
    UseOfUninitialized,
    /// A `let x: T;` (no `mut`) binding was assigned more than once.
    /// First assignment is initialization; a second requires `let mut`.
    ///
    /// Also covers the `let x = e;` form: any assignment to such a binding
    /// (direct, compound, or through a field / element place) is a
    /// reassignment, since that form has no first-assignment phase.
    /// B-2026-07-27-9.
    ReassignToImmutable,
    /// `ptr.mut(place)` of a place rooted at a `let` without `mut`
    /// (design.md §15, E_PTR_MUT_REQUIRES_MUTABLE_PLACE): a write through
    /// the pointer would change an immutable binding (B-2026-11-16-235).
    PtrMutOfImmutableBinding,
    /// A `mut ref self` method was called on a binding introduced by a
    /// non-`mut` `let` — design.md § Variable Binding Rules: "`let` declares
    /// an immutable binding. Reassigning the binding or calling a method with
    /// `mut ref self` on it is a compile error." Split from
    /// `ReassignToImmutable` because the write is in-place through the
    /// receiver rather than a rebind, so the diagnostic names the method.
    /// B-2026-07-27-9.
    MutateImmutableBinding,
    /// Performance note: a closure declared with `mut ref |...|` reads but
    /// never mutates a captured name. Per Rule 2½ K2 conflict table — the
    /// declared mode is stronger than the body's actual usage; suggest
    /// dropping `mut ref` to plain `ref`.
    UnusedMutCaptureNote,
    /// A closure with one or more `ref` / `mut ref` captures escapes its
    /// creation scope (today: returned from the enclosing function, either
    /// directly or via a let-bound rebind). The captured value is owned by
    /// the current function; the ref capture would outlive its source.
    /// Per design.md § Closures Rule 2 sub-case (iv).
    RefCaptureEscapesScope,
    /// A `frozen` parameter was used in a position stage 1 does not permit
    /// (B-2026-08-01-33 mechanism 3). A `frozen` handle is non-counting, so a
    /// use that lets it outlive the call would be a use-after-free once RC
    /// suppression is wired. The permitted uses are an immutable-scalar field
    /// read and pass-through to another `frozen` parameter; see
    /// `src/ownership/frozen_escape.rs` for why the rule is a whitelist.
    FrozenParamEscapes,
    /// A `frozen` parameter names a type that may not be frozen
    /// (B-2026-08-01-33 mechanism 3): not a `shared` type, a `sync struct`
    /// (already atomic, nothing to freeze), or a `shared` type with a `mut`
    /// field somewhere in its reachable closure. See
    /// `src/ownership/frozen_freeze_site.rs` for why stage 1's form of the
    /// deep-immutability check is structural rather than per-instance.
    FrozenTypeNotFreezable,
    /// A slice was created from a temporary value (a function call result,
    /// composite literal, etc. — anything without a rooted source binding)
    /// and bound to a name that escapes the enclosing statement. The
    /// slice's storage would be dropped at end-of-statement leaving the
    /// binding pointing at freed memory. Phase-5 § Slice borrow source
    /// attribution sub-step (d).
    SliceFromTemporaryEscapes,
    /// Slice-vs-slice or slice-vs-source-state-change conflict against a
    /// shared source binding. The `shape` field selects the diagnostic
    /// message variant (imm + mut, mut + mut, move-of-borrowed,
    /// drop-of-borrowed). Phase-5 § Slice borrow conflict detection
    /// sub-step (d) / (e) / (f).
    SliceBorrowConflict {
        shape: SliceConflictShape,
    },
    /// A slice borrow and a `ref T` / `mut ref T` borrow are simultaneously
    /// live against the same source. Distinct from the slice-vs-slice
    /// `SliceBorrowConflict` family because the diagnostic wording names
    /// the cross-form pairing. v1 surfaces this for in-call mutation of
    /// a source while a slice into it is live (`v.push(...)` with
    /// `let s = v.as_slice_mut();` outstanding). Phase-5 § Slice borrow
    /// conflict detection sub-step (g).
    CrossBorrowConflict,
    /// Disjoint capture slice 3 — an outer-scope consume of a binding
    /// (whole-root or partial via field-projection) conflicts with a
    /// still-live closure-capture borrow whose captured path overlaps
    /// the consume's place expression (bidirectional projection
    /// prefix). Disjoint sibling-path access does NOT fire this — the
    /// borrow stays scoped to the captured path. The diagnostic names
    /// the consume site, the closure creation site, and the captured
    /// path's borrow mode (`ref` / `mut ref`).
    ClosureCaptureBorrowConflict,
    /// RETIRED (B-2026-11-21-76): the module-level `#![rc_budget(max: N)]`
    /// counted inserted reference counts, and the compiler inserts none
    /// (core-semantics.md §6.4), so nothing emits it; where a count would
    /// have been, the program has the move error E0500. The attribute is
    /// still accepted (design.md § Lint levels).
    RcBudgetExceeded {
        budget: usize,
        observed: usize,
    },
    /// Phase-7 line 197 (E_CONCURRENT_SHARED_STRUCT) — a `shared struct`
    /// / `shared enum` binding is referenced from two or more concurrent
    /// branches of a `par {}` block. Per design.md § Rc vs Arc — Two-Phase
    /// Algorithm "Rule for `shared struct`": `live_range(v) ∩
    /// parallel_region ≠ ∅` AND the allocation is reachable from more
    /// than one concurrent branch is a compile error. `shared struct`
    /// carries hidden per-field RC borrow flags and is single-task only;
    /// concurrent access needs `sync struct` (`Atomic[T]` / `Mutex[T]`
    /// field constraints enforced at the definition site). The
    /// diagnostic primary span is the binding's second-branch use; the
    /// `consume_span` slot carries the first-branch use as a secondary
    /// span. The suggestion text spells out the four-step migration
    /// (rename keyword, wrap mut fields, add lock blocks, Rc→Arc clone
    /// semantics) from design.md § Compiler-assisted migration from
    /// `shared struct` to `sync struct`.
    ConcurrentSharedStruct {
        type_name: String,
        binding: String,
    },
    /// Phase-7 line 197 sibling (E_CONCURRENT_PLAIN_STRUCT) — a plain
    /// (non-shared, non-par) `struct` binding is referenced from two or
    /// more concurrent branches of a `par {}` block. Per design.md §
    /// Compiler-assisted migration from plain `struct` to `sync struct`:
    /// silent promotion is rejected (the field constraints differ
    /// structurally — bare fields vs. `Atomic[T]` / `Mutex[T]` only), so
    /// the compiler emits a structured error with a machine-applicable
    /// fix-diff. Companion to [`ConcurrentSharedStruct`]: same detection
    /// pass, same per-mut-field `fix_diff` wrap edits, same migration
    /// shape — only the leading-keyword rewrite differs (insert `par `
    /// before `struct` rather than replace `shared`).
    ConcurrentPlainStruct {
        type_name: String,
        binding: String,
    },
    /// A function declared `-> ref T` / `-> mut ref T` returns a borrow
    /// whose source is not a `ref` parameter (or a field reached through
    /// one). Per design.md § Feature 4 Part 3 source-pinning: "every `ref`
    /// value in a well-typed program has a traceable source ... if a `ref`
    /// can't be traced to a parameter, that's a source pinning error." A
    /// borrow of a local / owned value / temporary would dangle once the
    /// function returns. The `shape` distinguishes a genuinely-dangling
    /// source (permanent error) from a return form whose codegen support
    /// is still pending (B-2026-06-07-5 Tiers 2/3).
    BorrowReturnNotSourcePinned {
        shape: BorrowReturnShape,
    },
    /// An auto-RC fallback site (the compiler would emit `Rc.new(...)` /
    /// `Arc.new(...)`) appears under `panic_on_alloc_failure = false`
    /// (phase-8-stdlib-floor item 6). The fallback allocation may panic on OOM
    /// and there is no fallible form the compiler can synthesize, so it is a
    /// hard error: the author restructures to remove the fallback or moves to
    /// an explicit `Rc.try_new(...)?`. A profile-flag-gated transformation of
    /// the existing RC-fallback records (`rc_values`) — no new dataflow.
    RcFallbackAllocatesUnderFallibleProfile,
    /// Two arguments of a single call borrow overlapping places, and at least
    /// one of those parameters is `mut ref T` / `mut Slice[T]` (an exclusive
    /// borrow). The exclusive-borrow rule (design.md § Ownership) requires a
    /// `mut ref`/`mut Slice` borrow to be the *only* active borrow of its
    /// place; `f(mut v, mut v)` / `f(mut v, v)` violate it. `split_at_mut` is
    /// the sanctioned way to obtain two disjoint mutable borrows. Enforcing
    /// this is the soundness precondition for emitting LLVM `noalias` on
    /// `mut ref`/`mut Slice` parameters (B-2026-06-17-6 / B-2026-06-17-5).
    ExclusiveBorrowAliasedArgs,
}

/// Broad-category class for an ownership diagnostic, mirroring
/// [`crate::typechecker::class_for_type_error_kind`].
///
/// `None` means "not individually classified" and renders as `OTHER` in the
/// JSON `class` field — the honest answer wherever no published class covers
/// the kind. See the note on
/// [`crate::effectchecker::class_for_effect_error_kind`] for why a wrong class
/// is worse than `OTHER` here (B-2026-08-20-31).
///
/// Worth noting what this reveals: `OwnershipBorrowConflict` names "the borrow
/// checker's conflict matrix", and every member of that matrix — slice, cross,
/// closure-capture, aliased-args — is emitted under a SYMBOLIC `E_*` code
/// rather than a numeric `E05xx` one. The class is well populated; it just has
/// no numerically-coded members.
pub(crate) fn class_for_ownership_error_kind(
    kind: &OwnershipErrorKind,
) -> Option<crate::diagnostic_class::DiagnosticClass> {
    use crate::diagnostic_class::DiagnosticClass as DC;
    match kind {
        // "Use of a binding after its value was moved" — verbatim.
        OwnershipErrorKind::UseAfterMove => Some(DC::OwnershipMoveAfterUse),
        OwnershipErrorKind::ParBranchConflict => Some(DC::EffectConflict),
        // A move the v2 core forbids at its source (C3), named by the same
        // class as the use-after-move it would otherwise become.
        OwnershipErrorKind::MoveOutOfPlace => Some(DC::OwnershipMoveAfterUse),

        // "Read of a binding before it was initialised (let-uninit DFA)" —
        // verbatim.
        OwnershipErrorKind::UseOfUninitialized => Some(DC::OwnershipUseOfUninitialized),

        // "Live-borrow / live-slice / cross-borrow conflict in the borrow
        // checker's conflict matrix."
        OwnershipErrorKind::SliceBorrowConflict { .. }
        | OwnershipErrorKind::CrossBorrowConflict
        | OwnershipErrorKind::ClosureCaptureBorrowConflict
        | OwnershipErrorKind::ExclusiveBorrowAliasedArgs => Some(DC::OwnershipBorrowConflict),

        // Deliberately unclassified. Escapes, freeze rules, immutability and
        // the RC-budget/fallback family are each a distinct shape from the
        // three published ownership classes, and folding an escape into
        // "borrow conflict" would tell a consumer the borrow checker found an
        // overlap when it found a lifetime problem.
        // B-2026-09-08-3 is a move-after-use in substance — the base is used
        // (as a call receiver) after one of its fields was moved out — so it
        // shares `UseAfterMove`'s class rather than going unclassified.
        OwnershipErrorKind::MovedFieldRefilledAcrossCall => Some(DC::OwnershipMoveAfterUse),
        // A move followed by a use the move does not dominate: the same
        // move-after-use substance, rejected rather than RC-boxed.
        OwnershipErrorKind::RcFallbackOfDropType => Some(DC::OwnershipMoveAfterUse),
        // A move where the block's bindings must stay usable: the same
        // move-restriction substance as a move out of a kept place.
        OwnershipErrorKind::MoveInCleanupBlock => Some(DC::OwnershipMoveAfterUse),

        OwnershipErrorKind::OwnershipCycle
        | OwnershipErrorKind::NoRcViolation
        | OwnershipErrorKind::RcFallbackNote
        | OwnershipErrorKind::CaptureModeViolation
        | OwnershipErrorKind::ReassignToImmutable
        | OwnershipErrorKind::PtrMutOfImmutableBinding
        | OwnershipErrorKind::MutateImmutableBinding
        | OwnershipErrorKind::FrozenParamEscapes
        | OwnershipErrorKind::FrozenTypeNotFreezable
        | OwnershipErrorKind::UnusedMutCaptureNote
        | OwnershipErrorKind::RefCaptureEscapesScope
        | OwnershipErrorKind::SliceFromTemporaryEscapes
        | OwnershipErrorKind::RcBudgetExceeded { .. }
        | OwnershipErrorKind::ConcurrentSharedStruct { .. }
        | OwnershipErrorKind::ConcurrentPlainStruct { .. }
        | OwnershipErrorKind::BorrowReturnNotSourcePinned { .. }
        | OwnershipErrorKind::RcFallbackAllocatesUnderFallibleProfile => None,
    }
}

/// Why a `-> ref T` return failed the source-pinning check — selects the
/// diagnostic wording for [`OwnershipErrorKind::BorrowReturnNotSourcePinned`].
#[derive(Debug, Clone, PartialEq)]
pub enum BorrowReturnShape {
    /// The returned borrow's source is a local binding, owned parameter,
    /// temporary, or literal — it is dropped at function exit, so the
    /// returned reference would dangle. Permanent source-pinning error.
    DanglingSource,
    /// The return form (e.g. a method-call chain, or a destructuring /
    /// guarded `match` arm) is valid per the spec but not yet supported by
    /// the code generator (B-2026-06-07-5 follow-on tiers). `if` and
    /// scalar-selector `match` over `ref` params are supported. Temporary
    /// limitation.
    UnsupportedForm,
}

impl std::fmt::Display for OwnershipError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{}: {}",
            self.span.line, self.span.column, self.message
        )
    }
}

// ── Result ──────────────────────────────────────────────────────

/// A `let mut` whose binding is never written (`unused_mut`).
#[derive(Debug, Clone)]
pub struct UnusedMut {
    /// The `let` statement, from `let`.
    pub let_span: Span,
    /// The names the pattern binds, in order.
    pub names: Vec<String>,
    /// A lint attribute naming `unused_mut` on the function, else on its
    /// `impl` block.
    pub source_level: Option<crate::lints::LintLevel>,
}

/// One `let mut` of the function being checked, and whether a write to one
/// of its names has been seen.
#[derive(Debug, Clone)]
pub(crate) struct MutLet {
    let_span: Span,
    names: Vec<String>,
    written: bool,
}

pub struct OwnershipCheckResult {
    /// Inferred parameter modes: function name → [(param_name, mode)].
    pub param_modes: HashMap<String, Vec<(String, OwnershipMode)>>,
    /// Declared parameter modes, the calling convention (D5, core-semantics
    /// §4.1): `own T` owns, `mut ref T` writes, and a bare `T` or `ref T`
    /// borrows. Same keys and order as `param_modes`, which holds what the
    /// body does with each parameter instead (B-2026-10-30-35).
    pub declared_param_modes: HashMap<String, Vec<(String, OwnershipMode)>>,
    /// Why each parameter has its body-level mode in `param_modes`: per
    /// function, `(parameter, line, reason)`, the line of the first
    /// statement that wrote or moved it, or the function's line when the
    /// body only reads it. `karac query ownership` answers with it as the
    /// `derivation` (design.md § Compiler query API; B-2026-11-05-29).
    pub param_mode_derivation: HashMap<String, Vec<(String, usize, String)>>,
    /// B-2026-08-10-21 — span keys (`(offset, length)`) of every CONSUME site
    /// that a `UseAfterMove` diagnostic reported, i.e. every move whose source
    /// is read again afterwards.
    ///
    /// Exists because `UseAfterMove` is deliberately NON-FATAL for `karac
    /// build` (`cli.rs`'s `is_fatal_ownership_kind`), on the documented promise
    /// that "codegen defensive-copies the reuse, so the binary is memory-safe".
    /// That copy has to be told WHERE, and the ownership pass is the only phase
    /// that knows: it already computes both spans for the diagnostic. Shipping
    /// them as plain span data keeps codegen-containment intact — no analysis
    /// moves into codegen, and no LLVM type moves out of it.
    ///
    /// Consumed by codegen's `uam_consume_sites`, which does two things at each
    /// flagged site: deep-copy the value being moved, and skip the source's
    /// cleanup disarm. Both are required — a copy alone leaks the source, a
    /// disarm-skip alone turns the use-after-free into a double free.
    pub use_after_move_consume_sites: std::collections::HashSet<(usize, usize)>,
    /// `unused_mut` (design.md § Built-in lints, B-2026-11-09-55): each
    /// `let mut` nothing in its function writes, assigns through or borrows
    /// as `mut`. The CLI reports them at the lint's level with a fix that
    /// deletes the `mut`, since only it holds the source text.
    pub unused_muts: Vec<UnusedMut>,
    /// Arguments at a method's `mut ref` parameter written without the
    /// call-site `mut` marker, from a place that is not itself a `mut ref`
    /// (design.md § Call-site `mut` markers). A deprecation in 0.8.x, an
    /// error at the next minor (B-2026-11-09-100).
    pub unmarked_method_mut_args: Vec<Span>,
    /// Arguments marked `mut` at a method parameter that does not borrow
    /// mutably (`s.poke(mut n)` for `fn poke(self, n: i64)`), each with the
    /// marker's deletion when its span is on record: refused as E0219, as
    /// at a function's parameter
    /// (B-2026-11-20-124).
    pub marked_method_non_mut_args: Vec<MarkedNonMutArg>,
    /// RC-elision safety set (env `KARAC_RC_ELIDE_REF_PARAMS`): function name →
    /// `(param_name, position)` of every `Ref`-mode parameter that is sound to
    /// RC-elide — no call site passes it a fresh rvalue and its function never
    /// escapes as a value. Computed by [`crate::rc_elide::safe_elidable_ref_params`];
    /// consumed by codegen's `borrowed_arg_skip` / `borrowed_param_dec_skip`.
    /// Empty unless the env flag is set.
    pub elidable_ref_params: HashMap<String, Vec<(String, usize)>>,
    /// Inferred per-closure parameter modes (round 12.23 — Closure
    /// ownership Step 1). Keyed by `SpanKey` of the closure
    /// expression. Each entry lists the closure's parameters in
    /// source order with the inferred mode (`own` / `ref` /
    /// `mut ref`) derived from a use-predicate scan over the body
    /// — the same `ParamUsage`-driven classification fn-param
    /// inference uses, applied with each closure parameter as the
    /// subject.
    pub closure_param_modes: FxHashMap<SpanKey, Vec<(String, OwnershipMode)>>,
    /// Inferred per-closure capture lists (round 12.24 — Closure
    /// ownership Step 2). Keyed by `SpanKey` of the closure
    /// expression. Each entry lists the names captured from an
    /// enclosing scope along with the capture mode derived from
    /// body usage: `Own` for consume-captures (the body moved the
    /// outer binding via the closure), `MutRef` when the body only
    /// mutates the captured binding through projection / call-site
    /// `mut` markers / `mut ref self` receivers, and `Ref` for
    /// read-only captures. Names that are referenced only as
    /// closure-local rebindings (let-shadowed inside the body) are
    /// not captured. The ordering inside each `Vec` is unspecified
    /// — captures form a set semantically; the alphabetic sort at
    /// emission time gives stable output for tests / `karac
    /// explain`.
    pub closure_captures: FxHashMap<SpanKey, Vec<(String, OwnershipMode)>>,
    /// Per-closure capture-path sets — line 353 phase-5 checklist
    /// disjoint-capture slice 1. Keyed by the closure expression's
    /// `SpanKey`. Each entry lists the distinct
    /// `CapturePath { root, projection }` records the body's
    /// place-expression scan produced, sorted lexicographically by
    /// `(root, projection)`. Paths with empty projection mean
    /// "captured whole" (bare-identifier reference, or root reached
    /// through a stopping construct like index, method call, or
    /// deref). Field chains accumulate as the projection vector.
    /// Read-only surface for now: per-path mode inference (slice 2)
    /// and borrow-checker integration that lets outer-scope sibling
    /// paths remain accessible (slice 3) consume this map without
    /// changing existing per-name semantics. Empty for any closure
    /// whose body references no outer bindings.
    pub closure_capture_paths: FxHashMap<SpanKey, Vec<CapturePath>>,
    /// Per-closure capture-path *modes* — line 353 phase-5 checklist
    /// disjoint-capture slice 2. Keyed by the closure expression's
    /// `SpanKey`. Each entry is the same `CapturePath` list as
    /// `closure_capture_paths` (in the same order) paired with the
    /// per-path inferred mode: `Own` for an empty-projection path
    /// whose root was consumed whole, `MutRef` for any path overlapping
    /// a mutation event (assignment target, `mut`-marker arg, or
    /// `mut ref self` method-call receiver), `Ref` otherwise. Lets two
    /// disjoint paths under the same root take independent modes —
    /// e.g. `(u, ["age"])` `MutRef` while `(u, ["name"])` stays `Ref`
    /// when the body writes only one of them. Read-only surface for
    /// now: borrow-checker integration (slice 3) and codegen
    /// environment layout (slice 4) consume this map without changing
    /// existing per-name semantics.
    pub closure_capture_path_modes: FxHashMap<SpanKey, Vec<(CapturePath, OwnershipMode)>>,
    /// Per-`par {}` block capture modes — phase-7 codegen tracker
    /// line 227 (L227). Keyed by the par expression's `SpanKey`. Each
    /// entry lists the captures the codegen path-collector sees
    /// (free identifiers referenced inside the par body that resolve
    /// to outer-scope bindings) paired with the inferred
    /// [`ParCaptureMode`] — currently `SharedRc` for `shared struct`
    /// / `shared enum` captures (codegen emits one atomic rc_inc per
    /// branch plus `track_rc_var` registration to keep refcounts
    /// balanced through the branch's scope-exit cleanup), `Copy` for
    /// everything else (current by-value-through-env behavior).
    /// Captures not present in this map fall through to `Copy`
    /// behavior. Missing entries (par block not analysed because the
    /// pre-walk didn't reach it under error recovery) are also
    /// treated as `Copy` — never `SharedRc` by default, so the
    /// classifier failing to fire degrades to today's behavior
    /// rather than emitting an inc against a non-RC payload.
    pub par_capture_modes: FxHashMap<SpanKey, Vec<(String, ParCaptureMode)>>,
    /// Per-closure whole-root capture *reasons* — line 353 phase-5
    /// checklist disjoint-capture slice 6. Keyed by the closure
    /// expression's `SpanKey`. The inner map is per captured root
    /// (only roots with a `(root, [])` entry in `closure_capture_paths`
    /// appear here) and records *why* the path enumeration committed
    /// the root as captured-whole: a method call on the root, an
    /// index expression, a deref of a captured borrow, a by-value
    /// pass to a function call, or — when nothing else applies — a
    /// bare-identifier reference. Consumed by `emit_rc_fallback_notes`
    /// to enrich the N0503 note with the spec-mandated *"because the
    /// closure body called method `…` on `…` — disjoint capture only
    /// sees through field projections"* explanation. Empty for any
    /// closure whose body does not commit any root to whole-root
    /// capture. The first stopping construct encountered per root
    /// wins; `BareIdentifier` loses to any stopping construct so the
    /// note steers toward a rewritable cause.
    pub whole_root_capture_reasons: FxHashMap<SpanKey, HashMap<String, WholeRootCaptureReason>>,
    /// Closure expression span → enclosing function key (round
    /// 12.25). Lets `karac query ownership <fn>` filter
    /// `closure_param_modes` / `closure_captures` to closures whose
    /// creation site lies within the queried function. The function
    /// key follows the same convention as `param_modes` /
    /// `rc_values`: bare name for free functions, `"Type.method"`
    /// for impl methods.
    pub closure_function: FxHashMap<SpanKey, String>,
    /// Closure expression `SpanKey` → full `Span`. The other
    /// closure-keyed maps store only `SpanKey` (offset+length); this
    /// table makes line/column available to consumers that surface
    /// closure-creation locations (e.g. `karac query ownership`).
    pub closure_spans: FxHashMap<SpanKey, Span>,
    pub errors: Vec<OwnershipError>,
    /// Non-blocking notes (e.g. RC fallback perf notes). Distinct from
    /// `errors` so callers can render them separately.
    pub notes: Vec<OwnershipError>,
    /// v2 core E0500 errors (`docs/core-semantics.md` §3.2–§3.3, §6.4): one
    /// per site legacy resolves with an implicit RC (a maybe-moved use, a move
    /// in a loop, a move into a container or closure followed by a use). Kept
    /// apart from `errors` because only the strict commands report them —
    /// `karac check` and `karac fix` merge them in, while `build` / `run` keep
    /// compiling these programs under the legacy rules. See
    /// [`OwnershipChecker::core_move_errors`].
    pub core_errors: Vec<OwnershipError>,
    /// Span keys of consume sites that legacy treats as moves and the v2 core
    /// does not: every `let _ = <expr>` initializer (`_` never binds and never
    /// moves, `docs/core-semantics.md` §4.6) and the right operand of `String`
    /// `+` (borrowed, §3.1). The strict commands drop any E0500 whose consume
    /// site is one of these; the legacy backends keep their defensive copy.
    pub core_non_move_sources: HashSet<SpanKey>,
    /// The initializer of each `let t = v[i];` whose binding is only read
    /// afterwards: the E_INDEX_MOVE_NON_COPY repair there is `ref v[i]`, not
    /// a copy (B-2026-10-24-18). Strict commands only.
    pub core_read_only_index_lets: HashSet<SpanKey>,
    /// The initializer of each `let t = v[i];` on a writable collection
    /// whose binding's fields are written afterwards: the repair there is
    /// `mut ref v[i]`, since a copy would take the writes away from the
    /// element (B-2026-11-07-15). Strict commands only.
    pub core_written_index_lets: HashMap<SpanKey, index_let::WrittenIndexLet>,
    /// Each of [`Self::core_read_only_index_lets`] on a writable collection,
    /// with every later use of its binding: a use the pass refuses as a
    /// write to a binding without `mut` makes it one of
    /// [`Self::core_written_index_lets`].
    pub core_only_read_index_lets: HashMap<SpanKey, index_let::WrittenIndexLet>,
    /// Each of [`Self::core_read_only_index_lets`] whose initializer is a
    /// whole element (`v[i]`) rather than a field of one, so the repair
    /// borrows the element. Only a `let … else` reaches the ownership
    /// pass's refusal that way (B-2026-11-09-27).
    pub core_read_only_index_elements: HashSet<SpanKey>,
    /// Representation for each binding/parameter: "owned (stack)", "ref (borrow)",
    /// "shared (Rc)", "shared (Arc)". Key: "function_name.binding_name".
    pub representations: HashMap<String, String>,
    /// Per-function RC values produced by Phase 1. Function name → binding name → entry.
    pub rc_values: HashMap<String, HashMap<String, RcEntry>>,
    /// Per-function Arc-promoted bindings (Phase 2). Subset of `rc_values`.
    pub arc_values: HashMap<String, HashSet<String>>,
    /// Per-slice-creation-site borrow source attribution. Keyed by the
    /// slice expression's `SpanKey` — the `.as_slice()` / `.as_slice_mut()`
    /// MethodCall, the range-indexing `Index`, the let-RHS, or the
    /// implicitly-coerced call-arg expression. The value is the resolved
    /// root place plus the slice's mutability. Slice-of-slice creations
    /// are walked through to the original root, so an entry's `root`
    /// always names the storage binding (never an intermediate slice).
    /// Populated by Phase-5 Theme 1 Slice 1 (borrow source attribution);
    /// consumed by Slice 2's conflict detector.
    pub slice_borrow_sources: FxHashMap<SpanKey, (PlaceExpr, bool)>,
    /// Phase-8 stdlib-floor § Compiler queries channel sub-item 2.
    /// Empty in v1; future P1.x catalogue entries (P1.1 RC fallback at
    /// `src/ownership.rs:360`) push `CompilerQuery` values here as
    /// they encounter decision sites with attributable alternatives.
    pub queries: Vec<crate::queries::CompilerQuery>,
    /// Phase-7-codegen.md line 27 — G12 monitoring surface. Function
    /// keys (`fn_name` / `Type.method`) that carried `#[allow(rc_fallback)]`
    /// and therefore had their RC perf notes suppressed. The function's
    /// entries in `rc_values` are still recorded — only the user-facing
    /// note is silenced — so `karac query cost-summary` can distinguish
    /// active vs suppressed fallbacks and surface AI-agent over-use of
    /// `#[allow]` (vs restructuring for zero-cost ownership).
    pub suppressed_rc_fn_keys: HashSet<String>,
    /// RC elision phase A (see `src/ownership/elision.rs` and the
    /// phase-7 tracker design record): per-function sets of shared
    /// bindings whose refcount provably never exceeds 1 — codegen
    /// replaces their scope-exit `RcDec` with an unconditional free.
    /// Keyed by fn key (bare name / `Type.method`).
    pub elided_bindings: HashMap<String, HashSet<String>>,
    /// Why phase-A candidates were rejected — recorded as data for
    /// phase-B/C corpus tuning and a future `karac explain` surface
    /// (design decision 5: record now, surface later).
    pub elision_blocked: HashMap<String, Vec<ElisionBlocked>>,
    /// Phase B1: per-function append-only chain clusters whose ROOT
    /// takes the link-following free-walk at scope exit (see
    /// `src/ownership/elision.rs` § Phase B1). Build-side count
    /// traffic is untouched in B1; only the root's cleanup action
    /// changes.
    pub elided_clusters: HashMap<String, Vec<ElidedCluster>>,
    /// Phase C2b: program-wide headerless-T candidates — member type →
    /// (link user-field index, every fn key whose body or signature
    /// touches the type). The ANALYSIS half of the gate passed
    /// (surface scan with fn-sig leniency, per-fn coverage, the
    /// fn-as-value scan); codegen reconciles the final set against
    /// coroutine compilation and link-niche shape — a type dropped
    /// there deactivates coherently (every consumer keys on the
    /// reconciled set).
    pub headerless_types: HashMap<String, (usize, Vec<String>)>,
    /// Headerless reshaper (in-place link-permuting transform) fns →
    /// their `dummy` sentinel binding name. EXPERIMENTAL, populated only
    /// under `KARAC_HEADERLESS_RESHAPER`. Codegen emits a single-node
    /// headerless free of `dummy` at the fn's scope exit — the sentinel is
    /// uniquely owned and NOT part of the returned chain (`dummy.<link>`),
    /// so it has no other cleanup. See `elision::reshaper_dummy_binding`.
    pub headerless_reshaper_dummies: HashMap<String, String>,
    /// Multi-edit `fix_diff` envelope keyed by the diagnostic's primary
    /// span — phase-7 line 197 follow-up. `ConcurrentSharedStruct` and
    /// `ConcurrentPlainStruct` populate this with the per-`mut`-field
    /// `Mutex[T]` wrap edits derivable from each `StructField.ty.span`
    /// (two pure-insertion edits per field: `Mutex[` prefix + `]`
    /// suffix around the field's type). The keyword rename
    /// (`shared struct`/`struct` → `sync struct`) and the `mut ` keyword
    /// stripping live in the suggestion prose until the parser exposes
    /// keyword spans on `StructDef` (sibling follow-up). Indexed via a
    /// sibling map keyed by `SpanKey::from_span(&err.span)` rather than
    /// a new field on `OwnershipError` to keep the 17+ existing
    /// construction sites unchanged — only the two new
    /// concurrent-struct kinds need to participate.
    pub error_fix_diffs: FxHashMap<crate::resolver::SpanKey, Vec<crate::resolver::TextEdit>>,
    /// B-2026-08-01-33 mechanism 2 — `shared` type names the concurrent-shared
    /// pass promoted to ATOMIC refcounting in order to admit a multi-branch
    /// `par {}` capture. Codegen must emit the atomic path for EVERY refcount
    /// op on these types; see `OwnershipChecker::atomic_promoted_types`.
    pub atomic_promoted_types: std::collections::HashSet<String>,
    /// B-2026-08-01-33 mechanism 3, stage 2.5 — the INITIALIZER span of every
    /// `let` the frozen-escape walk admitted as a non-counting ALIAS of a place
    /// rooted at a `frozen` parameter (`let k = n.kids[i];`). Codegen must skip
    /// three things for such a binding: the `Vec`-element deep clone, the
    /// receive-inc, and the scope-exit dec. The caller's value owns the object
    /// for the whole call and the escape check has proved the alias cannot
    /// outlive it, so the binding is a pure borrow — taking the counts instead
    /// would put non-atomic refcount traffic back into exactly the `par`
    /// branches this mode exists to admit. Empty for every program with no
    /// `frozen` parameter, which is every program that does not use the mode.
    pub frozen_alias_bindings: FxHashSet<SpanKey>,
    /// B-2026-08-01-33 mechanism 3, stage 3c — the INITIALIZER span of every
    /// `let mut c: Vec[S] = …` the frozen-escape walk proved to be a
    /// FROZEN-ELEMENT CONTAINER: a local whose every element is a non-counting
    /// alias of something that outlives it. Codegen must do two things for such
    /// a binding, and they are a pair — either alone is a bug:
    ///
    /// * skip the retain at every `c.push(x)`, because that retain is a
    ///   non-atomic write to a SHARED refcount header and a `par` branch doing
    ///   it is exactly the race `frozen` removes;
    /// * skip the per-element release in the scope-exit drop, because the
    ///   container never took those counts. Its buffer is still freed.
    ///
    /// Empty for every program with no `freeze` and no `frozen` parameter.
    pub frozen_element_containers: FxHashSet<SpanKey>,
}

// ── Copy Type Detection ─────────────────────────────────────────

/// `true` when NO borrow form (`ref` / `mut ref` / `Slice` / `weak` / raw
/// pointer / closure) appears anywhere in `ty` — the value is an
/// independent owned tree, so a binding holding it cannot be keeping a
/// borrow of its producer alive. The copy-out gate for the span-aliased
/// slice-chain false positive (B-2026-08-17-16): `let mc =
/// m.as_slice_mut().to_vec();` yields a deeply-owned `Vec[i64]`, so the
/// mut-slice borrow of `m` dies inside the statement rather than
/// extending through `mc`'s lifetime. Conservative on anything it cannot
/// see through (type params, unresolved vars, projections, closures —
/// which may capture borrows): those return `false`, keeping the
/// pre-existing propagate-the-borrow behavior.
/// The names `pattern` binds to a deeply owned part of a value of type
/// `ty`, walking tuple patterns over tuple types; any other destructuring
/// shape is left out, so its names are treated as borrow-carrying
/// (B-2026-11-08-12).
pub(crate) fn deeply_owned_pattern_names(pattern: &Pattern, ty: &Type, out: &mut Vec<String>) {
    match (&pattern.kind, ty) {
        (PatternKind::Binding(name), _) if type_is_deeply_owned(ty) => out.push(name.clone()),
        (PatternKind::Tuple(parts), Type::Tuple(elems)) if parts.len() == elems.len() => {
            for (p, t) in parts.iter().zip(elems) {
                deeply_owned_pattern_names(p, t, out);
            }
        }
        _ => {}
    }
}

pub(crate) fn type_is_deeply_owned(ty: &Type) -> bool {
    match ty {
        Type::Int(_)
        | Type::UInt(_)
        | Type::Float(_)
        | Type::Bool
        | Type::Char
        | Type::Str
        | Type::Unit
        | Type::Never
        | Type::Shape(_)
        | Type::Shared(_) => true,
        Type::Named { args, .. } => args.iter().all(type_is_deeply_owned),
        Type::Tuple(elems) => elems.iter().all(type_is_deeply_owned),
        Type::Array { element, .. } | Type::Vector { element, .. } => type_is_deeply_owned(element),
        Type::Rc(inner) | Type::Arc(inner) => type_is_deeply_owned(inner),
        Type::Ref(_)
        | Type::MutRef(_)
        | Type::Weak(_)
        | Type::Slice { .. }
        | Type::Pointer { .. }
        | Type::Function { .. }
        | Type::OnceFunction { .. } => false,
        // Type params, inference vars, projections, existentials, errors,
        // and anything future: not provably owned — stay conservative.
        _ => false,
    }
}

thread_local! {
    static CORE_RULES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While alive, the copy predicates below follow the v2 core's rules
/// (`docs/core-semantics.md` §6.1) instead of legacy's: a `Result` holding a
/// handle is move-only. Every entry that verifies or lowers a program sets
/// it: check's and fix's Pipelines, the build's MIR frontend (so the closure
/// captures it lowers are the ones check verified, B-2026-11-20-107) and the
/// REPL's ownership magics. Left unset, the pass answers with legacy's copy
/// rules, which only tests of the legacy surface still ask for.
pub(crate) struct CoreRulesGuard(bool);

impl CoreRulesGuard {
    pub(crate) fn new(on: bool) -> Self {
        CoreRulesGuard(CORE_RULES.with(|c| c.replace(on)))
    }
}

impl Drop for CoreRulesGuard {
    fn drop(&mut self) {
        CORE_RULES.with(|c| c.set(self.0));
    }
}

pub(crate) fn core_rules() -> bool {
    CORE_RULES.with(|c| c.get())
}

/// v2 core §4.6: when `let <struct pattern> = <local>` binds every part it
/// names by copy or by `ref`, the parts it reads, as `local.field` places.
/// `None` when some binding moves, or for any other shape, and outside the
/// strict commands.
pub(crate) fn core_copied_parts(
    pattern: &Pattern,
    value: &Expr,
    tc: &TypeCheckResult,
    is_copy: &dyn Fn(&Type) -> bool,
    binds: &dyn Fn(&Pattern) -> bool,
) -> Option<Vec<Expr>> {
    if !core_rules() || !matches!(value.kind, ExprKind::Identifier(_)) {
        return None;
    }
    let PatternKind::Struct { fields, .. } = &pattern.kind else {
        return None;
    };
    // A field of a type parameter's type is not known to copy, so a generic
    // struct's parts are judged conservatively below.
    let Some(Type::Named { name, .. }) = tc.expr_type(value) else {
        return None;
    };
    let info = tc.struct_info.get(name)?;
    if info.is_shared {
        return None;
    }
    let mut parts = Vec::new();
    for f in fields {
        let (_, fty, _) = info.fields.iter().find(|(n, _, _)| *n == f.name)?;
        let reads = match &f.pattern {
            Some(p) if matches!(p.kind, PatternKind::Wildcard) => false,
            Some(p) if matches!(p.kind, PatternKind::Binding(_)) => {
                if binds(p) && !is_copy(fty) {
                    return None;
                }
                true
            }
            Some(_) => return None,
            None => {
                if !is_copy(fty) {
                    return None;
                }
                true
            }
        };
        if reads {
            parts.push(Expr {
                kind: ExprKind::FieldAccess {
                    object: Box::new(value.clone()),
                    field: f.name.clone(),
                },
                span: f.span,
                id: value.id,
            });
        }
    }
    Some(parts)
}

/// The note on a use after a destructuring pattern moved the part it
/// uses (core §4.6): `ref` on that binding borrows the part instead.
pub(crate) const PATTERN_PART_MOVE: &str =
    " (a binding in that pattern moves its part out; bind it as `ref name` to borrow it)";

/// v2 core §3.6, §4.6: the parts of the local `value` a destructuring
/// pattern takes out of it or reads, when it takes some and leaves others:
/// `let P { a, .. } = p` moves `p.a` alone, as `let a = p.a` does, so `p.k`
/// stays usable after it (B-2026-11-25-45). Each entry is a non-`Copy`
/// part's projection path and whether a binding moves it (`false` for a
/// `ref` binding or a refutable sub-pattern, which read it); a part inside
/// another listed one is left out. `None` when no binding moves a part,
/// when the pattern covers the whole value, for a shape or type it does
/// not see into, and outside the strict commands.
pub(crate) fn core_pattern_parts(
    patterns: &[&Pattern],
    value: &Expr,
    tc: &TypeCheckResult,
    is_copy: &dyn Fn(&Type) -> bool,
    binds: &dyn Fn(&Pattern) -> bool,
) -> Option<Vec<(crate::cfg::PlacePath, bool)>> {
    use crate::cfg::PlaceSeg;
    if !core_rules() || !matches!(value.kind, ExprKind::Identifier(_)) {
        return None;
    }
    struct Walk<'a> {
        tc: &'a TypeCheckResult,
        is_copy: &'a dyn Fn(&Type) -> bool,
        binds: &'a dyn Fn(&Pattern) -> bool,
        taken: Vec<(crate::cfg::PlacePath, bool)>,
    }
    impl Walk<'_> {
        /// The part at `path`, of type `ty` when known, is taken (`moves`)
        /// or read by the pattern; a `Copy` one is neither.
        fn part(&mut self, path: &[PlaceSeg], ty: Option<&Type>, moves: bool) {
            if !ty.is_some_and(|t| (self.is_copy)(t)) {
                self.taken.push((path.to_vec(), moves));
            }
        }
        fn pattern(&mut self, p: &Pattern, ty: Option<&Type>, path: &mut Vec<PlaceSeg>) {
            match (&p.kind, ty) {
                (PatternKind::Wildcard, _) => {}
                (PatternKind::Struct { fields, .. }, Some(Type::Named { name, .. })) => {
                    let Some(info) = self.tc.struct_info.get(name).filter(|i| !i.is_shared) else {
                        let moves = (self.binds)(p);
                        return self.part(path, ty, moves);
                    };
                    for f in fields {
                        let fty = info
                            .fields
                            .iter()
                            .find(|(n, _, _)| *n == f.name)
                            .map(|(_, t, _)| t.clone());
                        path.push(PlaceSeg::Field(f.name.clone()));
                        match &f.pattern {
                            Some(sub) => self.pattern(sub, fty.as_ref(), path),
                            // Shorthand `P { a }` binds `a` by value.
                            None => self.part(path, fty.as_ref(), true),
                        }
                        path.pop();
                    }
                }
                (PatternKind::Tuple(ps), Some(Type::Tuple(ts))) if ps.len() == ts.len() => {
                    for (i, (sub, t)) in ps.iter().zip(ts).enumerate() {
                        path.push(PlaceSeg::TupleIndex(i));
                        self.pattern(sub, Some(t), path);
                        path.pop();
                    }
                }
                _ => {
                    let moves = (self.binds)(p);
                    self.part(path, ty, moves)
                }
            }
        }
    }
    let mut walk = Walk {
        tc,
        is_copy,
        binds,
        taken: Vec::new(),
    };
    for pattern in patterns {
        walk.pattern(pattern, tc.expr_type(value), &mut Vec::new());
    }
    let taken = walk.taken;
    if !taken.iter().any(|(_, moves)| *moves) || taken.iter().any(|(p, _)| p.is_empty()) {
        return None;
    }
    // A part inside another listed part (`p.inner` taken by one arm,
    // `p.inner.x` by another) is covered by it: keep the outer one, moving
    // when either moves.
    let mut out: Vec<(crate::cfg::PlacePath, bool)> = Vec::new();
    for (path, moves) in taken {
        if let Some(outer) = out.iter_mut().find(|(o, _)| path.starts_with(o)) {
            outer.1 |= moves;
            continue;
        }
        let inner_moves = out.iter().any(|(o, m)| o.starts_with(&path) && *m);
        out.retain(|(o, _)| !o.starts_with(&path));
        out.push((path, moves || inner_moves));
    }
    Some(out)
}

/// `value.path` as an expression: the place a part of a local is.
pub(crate) fn place_expr(value: &Expr, path: &[crate::cfg::PlaceSeg]) -> Option<Expr> {
    let mut place = value.clone();
    for seg in path {
        let object = Box::new(place);
        place = Expr {
            kind: match seg {
                crate::cfg::PlaceSeg::Field(field) => ExprKind::FieldAccess {
                    object,
                    field: field.clone(),
                },
                crate::cfg::PlaceSeg::TupleIndex(i) => ExprKind::TupleIndex {
                    object,
                    index: *i as u64,
                },
                _ => return None,
            },
            span: value.span,
            id: value.id,
        };
    }
    Some(place)
}

fn is_copy_type_basic(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Int(_)
            | Type::UInt(_)
            | Type::Float(_)
            | Type::Bool
            | Type::Char
            | Type::Unit
            | Type::Never
            | Type::Error
    )
}

/// The names of a function's in-scope generic TYPE PARAMETERS that its own
/// bounds guarantee are `Copy` — `T` in `fn f[T: Copy](..)`, in a
/// `where T: Copy` clause, or on the enclosing `impl[T: Copy]` block.
///
/// `Numeric` counts, for the reason spelled out on the typechecker's
/// `type_param_has_copy_bound`: design.md defines it as
/// `Copy + Add + Sub + Mul + Div + PartialOrd`. User-written trait aliases do
/// NOT, because they are still `E_TRAIT_ALIAS_NOT_IMPLEMENTED_YET` — when they
/// land, the alias expansion belongs here and in that helper together.
///
/// Appends into `out` so an impl block's parameters and its method's own can
/// be merged (B-2026-09-02-19).
pub(crate) fn collect_copy_bounded_type_params(
    generics: &Option<GenericParams>,
    where_clause: &Option<WhereClause>,
    out: &mut HashSet<String>,
) {
    let names_copy = |bounds: &[crate::ast::TraitBound]| {
        bounds
            .iter()
            .any(|b| b.path.last().is_some_and(|t| t == "Copy" || t == "Numeric"))
    };
    if let Some(gp) = generics {
        for param in &gp.params {
            if names_copy(&param.bounds) {
                out.insert(param.name.clone());
            }
        }
    }
    if let Some(wc) = where_clause {
        for c in &wc.constraints {
            if let WhereConstraint::TypeBound {
                type_name, bounds, ..
            } = c
            {
                if names_copy(bounds) {
                    out.insert(type_name.clone());
                }
            }
        }
    }
}

/// Free-function form of `OwnershipChecker::is_copy_type`. Lives here so
/// auxiliary passes (use classifier, future RC-fallback predicate driver)
/// can answer the same question without instantiating an `OwnershipChecker`.
///
/// `copy_params` is the enclosing signature's `Copy`-bounded generic type
/// parameters, from [`collect_copy_bounded_type_params`]; pass an empty set
/// outside a generic body.
///
/// B-2026-09-02-19 — without the scope, a parameter declared `T: Copy` was
/// classified non-`Copy` inside its own body, so `fn f[T: Copy](x: T) { let a
/// = x; let b = x; }` reported a use-after-move against the very bound its
/// signature declares. The `Named` spelling is what a body annotation and
/// `lower_type_for_ownership` both produce for a type parameter; `TypeParam`
/// is what reaches here from `tc.expr_types`. Both are accepted — see the
/// typechecker's `type_param_has_trait_bound` for the Named-vs-TypeParam trap.
/// The closure literal last bound to `name` by a `let` before `before`, so a
/// second call of an `OnceFn` local can name what made it `OnceFn`
/// (B-2026-11-04-67).
/// A `par` branch's number (from 1), with whether the site in it is the
/// move.
type ParBranch = (usize, bool);

/// When `a` and `b` lie in different branches of one `par { x, y, .. }`:
/// the `par`'s span, then each branch, lower first, with whether its site
/// is `a`.
fn par_branches_of(body: &Block, a: &Span, b: &Span) -> Option<(Span, ParBranch, ParBranch)> {
    let within =
        |s: &Span, x: &Span| x.offset >= s.offset && x.offset + x.length <= s.offset + s.length;
    let mut found = None;
    crate::span_visitor::for_each_expr_in_block(body, &mut |e| {
        if found.is_some() {
            return;
        }
        let ExprKind::Par(blk) = &e.kind else {
            return;
        };
        if !blk.stmts.is_empty() {
            return;
        }
        let Some(ExprKind::Tuple(branches)) = blk.final_expr.as_deref().map(|t| &t.kind) else {
            return;
        };
        let ia = branches.iter().position(|br| within(&br.span, a));
        let ib = branches.iter().position(|br| within(&br.span, b));
        if let (Some(ia), Some(ib)) = (ia, ib) {
            if ia != ib {
                let (lo, hi) = if ia < ib {
                    ((ia + 1, true), (ib + 1, false))
                } else {
                    ((ib + 1, false), (ia + 1, true))
                };
                found = Some((e.span, lo, hi));
            }
        }
    });
    found
}

/// How many branches the `par` at `at` has.
fn par_branch_count(body: &Block, at: &Span) -> usize {
    let mut n = 2;
    crate::span_visitor::for_each_expr_in_block(body, &mut |e| {
        if e.span.offset != at.offset || e.span.length != at.length {
            return;
        }
        if let ExprKind::Par(blk) = &e.kind {
            if let Some(ExprKind::Tuple(branches)) = blk.final_expr.as_deref().map(|t| &t.kind) {
                n = branches.len();
            }
        }
    });
    n
}

fn once_closure_of(body: &Block, name: &str, before: &Span) -> Option<SpanKey> {
    fn block(b: &Block, name: &str, before: &Span, out: &mut Option<SpanKey>) {
        for st in &b.stmts {
            match &st.kind {
                StmtKind::Let { pattern, value, .. } => {
                    if value.span.offset < before.offset {
                        if let (PatternKind::Binding(n), ExprKind::Closure { .. }) =
                            (&pattern.kind, &value.kind)
                        {
                            if n == name {
                                *out = Some(SpanKey::from_span(&value.span));
                            }
                        }
                    }
                    expr(value, name, before, out);
                }
                StmtKind::Expr(e) => expr(e, name, before, out),
                _ => {}
            }
        }
        if let Some(e) = &b.final_expr {
            expr(e, name, before, out);
        }
    }
    fn expr(e: &Expr, name: &str, before: &Span, out: &mut Option<SpanKey>) {
        crate::index_disjoint::for_each_child_public(e, &mut |c| match c {
            crate::index_disjoint::Child::Expr(x) => expr(x, name, before, out),
            crate::index_disjoint::Child::Block(b) => block(b, name, before, out),
        });
    }
    let mut out = None;
    block(body, name, before, &mut out);
    out
}

/// Whether the use at `at` is the root of a plain assignment into one of the
/// root's parts (`p.a = v`, `p.0.b = v`). After a whole move that is the
/// refused partial reinitialization of core semantics §3.4, whose remedy is
/// assigning the whole root, not a copy of the value (B-2026-11-13-23).
/// Puts back the operators lowering made calls of (`i64.add(a, b)` is
/// `a + b` again) on a primitive, so a fix rendered from the lowered AST reads
/// as the author wrote it.
pub(crate) struct Resugar;

impl crate::span_visitor::MutVisitor for Resugar {
    fn span(&mut self, _: &mut Span) {}
    fn expr(&mut self, e: &mut Expr) {
        let ExprKind::Call { callee, args } = &e.kind else {
            return;
        };
        let ExprKind::Path { segments, .. } = &callee.kind else {
            return;
        };
        let [ty, method] = segments.as_slice() else {
            return;
        };
        if !crate::prelude::PRELUDE_PRIMITIVES.contains(&ty.as_str()) {
            return;
        }
        let op = match method.as_str() {
            "add" => BinOp::Add,
            "sub" => BinOp::Sub,
            "mul" => BinOp::Mul,
            "div" => BinOp::Div,
            "rem" => BinOp::Mod,
            "eq" => BinOp::Eq,
            "ne" => BinOp::NotEq,
            "lt" => BinOp::Lt,
            "le" => BinOp::LtEq,
            "gt" => BinOp::Gt,
            "ge" => BinOp::GtEq,
            "bitand" => BinOp::BitAnd,
            "bitor" => BinOp::BitOr,
            "bitxor" => BinOp::BitXor,
            "shl" => BinOp::Shl,
            "shr" => BinOp::Shr,
            _ => return,
        };
        let [l, r] = args.as_slice() else {
            return;
        };
        e.kind = ExprKind::Binary {
            op,
            left: Box::new(l.value.clone()),
            right: Box::new(r.value.clone()),
        };
    }
}

/// `push(acc, acc.len() + i)`: the first argument moves `acc` and a later
/// one reads it. Arguments evaluate left to right, so the read is taken first
/// in a `let` and the move needs no copy (B-2026-11-17-145):
/// `{ let acc_len = acc.len(); push(acc, acc_len + i) }`. Only a read that is
/// a field or a no-argument method call on the binding with a `Copy` result,
/// and the only mention of the binding in that argument, is hoisted; a clone
/// per call is what the fallback gives, quadratic in a `fold`.
fn hoist_later_read(
    body: &Block,
    binding: &str,
    consume: &Span,
    used: &Span,
    tc: &TypeCheckResult,
) -> Option<crate::resolver::TextEdit> {
    fn mentions(e: &Expr, binding: &str) -> usize {
        let mut n = 0;
        crate::span_visitor::for_each_expr(e, &mut |x| {
            if matches!(&x.kind, ExprKind::Identifier(b) if b == binding) {
                n += 1;
            }
        });
        n
    }
    let within = |outer: &Span, inner: &Span| {
        outer.offset <= inner.offset && inner.offset < outer.offset + outer.length.max(1)
    };
    let mut found: Option<(Expr, usize)> = None;
    crate::span_visitor::for_each_expr_in_block(body, &mut |e| {
        if found.is_some() {
            return;
        }
        let args = match &e.kind {
            ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. } => args,
            _ => return,
        };
        let Some(i) = args.iter().position(|a| {
            matches!(&a.value.kind, ExprKind::Identifier(b) if b == binding)
                && a.value.span.offset == consume.offset
        }) else {
            return;
        };
        if let Some(j) = args.iter().position(|a| within(&a.value.span, used)) {
            if j > i {
                found = Some((e.clone(), j));
            }
        }
    });
    let (call, j) = found?;
    let arg = match &call.kind {
        ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. } => &args[j].value,
        _ => return None,
    };
    if mentions(arg, binding) != 1 {
        return None;
    }
    // The read: `acc.len()` or `acc.n`, rooted at the use.
    let mut read: Option<(Expr, String)> = None;
    crate::span_visitor::for_each_expr(arg, &mut |x| {
        if read.is_some() {
            return;
        }
        let (object, what) = match &x.kind {
            ExprKind::MethodCall {
                object,
                method,
                args,
                ..
            } if args.is_empty() => (object, method),
            ExprKind::FieldAccess { object, field, .. } => (object, field),
            _ => return,
        };
        if matches!(&object.kind, ExprKind::Identifier(b) if b == binding)
            && within(&object.span, used)
        {
            read = Some((x.clone(), format!("{binding}_{what}")));
        }
    });
    let (read, name) = read?;
    let ty = tc.expr_types.get(&SpanKey::from_span(&read.span))?;
    if !is_copy_type_basic(ty) {
        return None;
    }
    // Matched by span AND spelling: a desugared operator's callee can carry
    // its left operand's span.
    struct Swap<'a> {
        at: Span,
        text: String,
        name: &'a str,
    }
    impl crate::span_visitor::MutVisitor for Swap<'_> {
        fn span(&mut self, _: &mut Span) {}
        fn expr(&mut self, e: &mut Expr) {
            if e.span.offset == self.at.offset
                && e.span.length == self.at.length
                && matches!(
                    e.kind,
                    ExprKind::MethodCall { .. } | ExprKind::FieldAccess { .. }
                )
                && crate::formatter::render_expr(e) == self.text
            {
                e.kind = ExprKind::Identifier(self.name.to_string());
            }
        }
    }
    let mut rewritten = call.clone();
    crate::span_visitor::walk_expr_mut_with(
        &mut rewritten,
        &mut Swap {
            at: read.span,
            text: crate::formatter::render_expr(&read),
            name: &name,
        },
    );
    crate::span_visitor::walk_expr_mut_with(&mut rewritten, &mut Resugar);
    let text = format!(
        "{{ let {name} = {}; {} }}",
        crate::formatter::render_expr(&read),
        crate::formatter::render_expr(&rewritten)
    );
    Some(crate::resolver::TextEdit {
        offset: call.span.offset,
        length: call.span.length,
        replacement: text,
    })
}

fn assigns_into_part(body: &Block, at: &Span) -> bool {
    fn root_at(target: &Expr, at: &Span) -> bool {
        let mut e = target;
        let mut parts = 0;
        loop {
            match &e.kind {
                ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
                    e = object;
                    parts += 1;
                }
                ExprKind::Identifier(_) => {
                    return parts > 0 && e.span.offset == at.offset;
                }
                _ => return false,
            }
        }
    }
    fn block(b: &Block, at: &Span) -> bool {
        b.stmts.iter().any(|st| match &st.kind {
            StmtKind::Assign { target, value } => {
                root_at(target, at) || expr(target, at) || expr(value, at)
            }
            StmtKind::Let { value, .. } => expr(value, at),
            StmtKind::Expr(e) => expr(e, at),
            _ => false,
        }) || b.final_expr.as_ref().is_some_and(|e| expr(e, at))
    }
    fn expr(e: &Expr, at: &Span) -> bool {
        let mut found = false;
        crate::index_disjoint::for_each_child_public(e, &mut |c| {
            if !found {
                found = match c {
                    crate::index_disjoint::Child::Expr(x) => expr(x, at),
                    crate::index_disjoint::Child::Block(b) => block(b, at),
                };
            }
        });
        found
    }
    block(body, at)
}

/// Whether `ty` holds a `Result` by value (in itself, an `Option`, a tuple or
/// an array), which core semantics §1.1 never makes `Copy`.
fn mentions_result(ty: &Type) -> bool {
    match ty {
        Type::Named { name, args } => {
            name == "Result" || (name == "Option" && args.iter().any(mentions_result))
        }
        Type::Tuple(ts) => ts.iter().any(mentions_result),
        Type::Array { element, .. } => mentions_result(element),
        _ => false,
    }
}

pub(crate) fn is_copy_type_in_scope(
    ty: &Type,
    tc: &TypeCheckResult,
    copy_params: &HashSet<String>,
) -> bool {
    if is_copy_type_basic(ty) {
        return true;
    }
    if let Type::TypeParam(name) = ty {
        return copy_params.contains(name);
    }
    if let Type::Named { name, args } = ty {
        if args.is_empty() && copy_params.contains(name) {
            return true;
        }
    }
    match ty {
        // B-2026-07-15-3: a `ref` / `mut ref` to a plain SCALAR is a Copy
        // handle — reading it into a value (`let ci: i64 = cur;`,
        // `f(cur)`, `xs[cur]`) copies the pointee and can never move or
        // alias owned state, so the move checker must not fire
        // use-after-move on later uses of the borrow. Heap-typed borrows
        // stay non-Copy (their reads keep the borrow-discipline checks).
        Type::Ref(inner) | Type::MutRef(inner) if is_copy_type_basic(inner) => true,
        Type::Tuple(types) => types
            .iter()
            .all(|t| is_copy_type_in_scope(t, tc, copy_params)),
        Type::Array { element, .. } => is_copy_type_in_scope(element, tc, copy_params),
        // A `Vector[T, N]` is a fixed-size, register-resident SIMD value — a POD
        // bundle of `N` scalar lanes, semantically `Copy` exactly like the
        // fixed `Array` arm above (its lane type is always a primitive scalar,
        // which is always `Copy`). Without this arm a vector fell through to
        // non-`Copy`, so a bare rebind of a SIMD value (`let e1 = ux;` where
        // `ux: Vector[f64, 2]`) was treated as a MOVE and every later use of the
        // original binding fired a spurious use-after-move — even though a SIMD
        // register copy neither allocates nor aliases owned state (B-2026-07-11-1,
        // surfaced by Slipstream's `Vector[f64, 2]` collide kernel).
        Type::Vector { element, .. } => is_copy_type_in_scope(element, tc, copy_params),
        Type::Slice { mutable, .. } => !mutable,
        // Raw pointers (`*const T` / `*mut T`) are `Copy`, regardless of
        // `const`/`mut` — copying a pointer is a bitwise scalar copy that
        // can never violate ownership (Rust parity: both raw-pointer kinds
        // are `Copy`). The aliasing/validity hazards of *dereferencing* one
        // live behind `unsafe`, not in the move checker. Without this,
        // passing a `*mut T` value to an owned-param fn (the pervasive FFI
        // handle pattern — `LLVMContextRef` created once, passed to many
        // builder/dispose calls) fired a spurious use-after-move on the
        // second use. `*const T` already behaved Copy via `ref`-mode param
        // inference; this makes the rule uniform and explicit for both.
        Type::Pointer { .. } => true,
        // design.md § `impl Trait`: only a bound that is itself `Copy` (a
        // trait that is `Copy` or has it as a supertrait) makes the value
        // `Copy`, as the MIR builder's `impl_traits_are_copy` already reads
        // it (B-2026-11-24-19).
        Type::Existential { trait_name, .. } => tc
            .copy_traits
            .contains(trait_name.rsplit('.').next().unwrap_or(trait_name)),
        // RC-tier types — `shared struct S`, `Rc[T]`, `Arc[T]` — are
        // cheap-clone reference handles. A use does not consume the
        // originating binding; the runtime bumps the refcount. Without
        // this arm, `let mut q = VecDeque.new(); q.push_back(node);
        // ... return node;` fires a spurious UAM on `node` because
        // `push_back`'s owned-arg slot is classified as Consume.
        Type::Shared(_) | Type::Rc(_) | Type::Arc(_) => true,
        // An immutable borrow `ref T` is a read-only alias — Copy. A use
        // reads *through* it without consuming the binding, so multiple
        // reads (`println(w); w.len()`) don't fire a use-after-move. This
        // is what makes `Option[ref T]` accessors (Vec/Slice `get`/`first`/
        // `last`) freely re-readable. `mut ref T` is an EXCLUSIVE borrow
        // (aliasing-hazardous), so it stays non-Copy and falls through.
        Type::Ref(_) => true,
        // A bare function item / fn-pointer value (`let g = doubler`) has no
        // captures — it is a plain code pointer, freely duplicable per
        // design.md § First-Class Functions ("`User.validate` is an unbound
        // function value — no capture"). Copying it neither allocates nor
        // aliases owned state, so a fn value used at several sites
        // (`apply(doubler, 10); apply(doubler, 11)`) must not fire a
        // use-after-move (B-2026-07-02-24). `Type::OnceFunction` — a closure
        // that captured owned non-Copy values and is therefore once-callable
        // — stays non-Copy (falls through to `_ => false`), so `f(); f();` on
        // such a closure still reports the reuse.
        Type::Function { .. } => true,
        // B-2026-10-12-14 — design.md § Strings: a `Str` "is `Copy`, and it
        // borrows exactly like a `ref`". Strict commands only, as in the
        // typechecker's `is_copy_type_during_check`.
        Type::Named { name, .. } if name == "StringSlice" && core_rules() => true,
        Type::Named { name, args } => {
            if matches!(name.as_str(), "Option" | "Result") {
                // §6.1: an `Option` or `Result` of handles and `Copy` parts
                // is a handle aggregate, duplicated by counting.
                return args
                    .iter()
                    .all(|a| is_copy_type_in_scope(a, tc, copy_params));
            }
            // B-2026-10-12-14 — `Str` (lowered as `StringSlice`) is a
            // pointer and a length that borrows like a `ref`; design.md
            // § Strings makes it `Copy`, as the typechecker's
            // `is_copy_type_during_check` already does.
            if name == "StringSlice" && args.is_empty() {
                return true;
            }
            if let Some(info) = tc.struct_info.get(name) {
                // A generic `shared struct` reaches here as `Type::Named`,
                // like a `shared enum` below (B-2026-10-19-58).
                ((info.is_shared || info.is_par) && !info.generic_params.is_empty())
                    || info.derived_traits.contains("Copy")
            } else if let Some(info) = tc.enum_info.get(name) {
                // B-2026-10-02-59 — a `shared enum` / `sync enum` is the same
                // reference-counted handle as the `shared struct` arm above;
                // it only reaches here as `Type::Named` because lowering
                // turns STRUCT names alone into `Type::Shared`.
                info.is_shared || info.is_par || info.derived_traits.contains("Copy")
            } else if let Some(traits) = tc.distinct_type_traits.get(name) {
                traits.contains("Copy")
            } else {
                false
            }
        }
        _ => false,
    }
}

// ── Ownership Checker ───────────────────────────────────────────

pub struct OwnershipChecker<'a> {
    pub(crate) program: &'a Program,
    pub(crate) typecheck_result: &'a TypeCheckResult,
    pub(crate) param_modes: HashMap<String, Vec<(String, OwnershipMode)>>,
    /// See `OwnershipCheckResult::declared_param_modes`.
    pub(crate) declared_param_modes: HashMap<String, Vec<(String, OwnershipMode)>>,
    /// See `OwnershipCheckResult::param_mode_derivation`.
    pub(crate) param_mode_derivation: HashMap<String, Vec<(String, usize, String)>>,
    /// The current function's parameter-usage changes, in walk order: the
    /// parameter, the usage it reached and the statement that made it so.
    pub(crate) usage_sites: Vec<(String, ParamUsage, Span)>,
    /// B-2026-08-16-7 — the consume span of EVERY (C, U) use-after-move
    /// witness, across all functions, not merely the first per binding
    /// that the diagnostic reports. Unioned into
    /// `OwnershipCheckResult::use_after_move_consume_sites` so codegen's
    /// defensive copy fires at each reused move: a binding moved twice
    /// with reuse after each got a copy at the first move only, and the
    /// second move's source-zeroing suppression then stranded the later
    /// reuse with a zeroed value.
    pub(crate) all_uam_consume_sites: std::collections::HashSet<(usize, usize)>,
    /// B-2026-09-08-3 — `(fn_key, binding)` for every use-after-move witness,
    /// which is the DOMINANCE half of the moved-field-refill check's predicate:
    /// a binding absent here either was never moved or had its move and use
    /// dominance-incomparable (the RC-fallback shape, where the base retains
    /// the field and there is no husk). `moved_field_refill` adds the two
    /// structural halves and rejects only the intersection, which is what keeps
    /// it off the `String`-concat reuse that draws the same warning and
    /// compiles correctly.
    pub(crate) uam_bindings: std::collections::HashSet<(String, String)>,
    /// Inferred closure parameter modes (round 12.23). Keyed by the
    /// closure expression's `SpanKey`; values mirror `param_modes`'s
    /// per-fn `(name, mode)` shape. Surfaced via
    /// `OwnershipCheckResult::closure_param_modes`.
    pub(crate) closure_param_modes: FxHashMap<SpanKey, Vec<(String, OwnershipMode)>>,
    /// Inferred closure captures (round 12.24). Keyed by the closure
    /// expression's `SpanKey`. Surfaced via
    /// `OwnershipCheckResult::closure_captures`.
    pub(crate) closure_captures: FxHashMap<SpanKey, Vec<(String, OwnershipMode)>>,
    /// Per-closure capture-path sets — line 353 phase-5 checklist
    /// disjoint-capture slice 1. Populated alongside `closure_captures`
    /// in `check_expr_consuming`'s Closure arm by
    /// `classify_capture_body_paths`. Surfaced via
    /// `OwnershipCheckResult::closure_capture_paths`.
    pub(crate) closure_capture_paths: FxHashMap<SpanKey, Vec<CapturePath>>,
    /// Per-closure capture-path modes — line 353 phase-5 checklist
    /// disjoint-capture slice 2. Populated in the same Closure arm
    /// immediately after `closure_capture_paths`, combining the
    /// slice-1 path set with the slice-2 mutation walker's per-path
    /// overlap detection (see `classify_capture_path_mutations`).
    /// Surfaced via `OwnershipCheckResult::closure_capture_path_modes`.
    pub(crate) closure_capture_path_modes: FxHashMap<SpanKey, Vec<(CapturePath, OwnershipMode)>>,
    /// Per-par-block capture modes — phase-7 L227. Populated by
    /// `classify_par_capture_modes` in a final pass over the program
    /// (after typecheck data is available via `typecheck_result`),
    /// keyed by the par expression's `SpanKey`. Surfaced via
    /// `OwnershipCheckResult::par_capture_modes`.
    pub(crate) par_capture_modes: FxHashMap<SpanKey, Vec<(String, ParCaptureMode)>>,
    /// Per-closure whole-root capture reasons — line 353 phase-5
    /// checklist disjoint-capture slice 6. Populated alongside
    /// `closure_capture_paths` in `check_expr_consuming`'s Closure arm
    /// by `classify_capture_body_paths`, which now tracks the AST
    /// construct (method call / index / deref / by-value pass / bare
    /// identifier) that committed each root to whole-root capture.
    /// Surfaced via `OwnershipCheckResult::whole_root_capture_reasons`.
    pub(crate) whole_root_capture_reasons:
        FxHashMap<SpanKey, HashMap<String, WholeRootCaptureReason>>,
    /// Closure span → enclosing function key (round 12.25). Built
    /// up at every `Closure` arm visit alongside the param/capture
    /// inference. Surfaced via `OwnershipCheckResult::closure_function`.
    pub(crate) closure_function: FxHashMap<SpanKey, String>,
    /// Closure `SpanKey` → full `Span`. Surfaced via
    /// `OwnershipCheckResult::closure_spans`.
    pub(crate) closure_spans: FxHashMap<SpanKey, Span>,
    pub(crate) errors: Vec<OwnershipError>,
    pub(crate) notes: Vec<OwnershipError>,
    /// Per-function RC values populated during Phase 1.
    pub(crate) rc_values: HashMap<String, HashMap<String, RcEntry>>,
    /// Per-function Arc-promoted values populated during Phase 2.
    pub(crate) arc_values: HashMap<String, HashSet<String>>,
    /// Function currently being analysed (key into the per-function maps).
    pub(crate) current_function: String,
    /// Names of the generic TYPE PARAMETERS in scope for the function
    /// currently under check whose bounds guarantee they are `Copy`
    /// (the enclosing `impl` block's merged with the function's own).
    /// Set and restored per function by `check_function`; consulted by
    /// `is_copy_type` so a `T: Copy` parameter is not treated as a
    /// move-only value inside its own body (B-2026-09-02-19).
    copy_bounded_type_params: HashSet<String>,
    /// Whether the current function suppresses RC fallback notes via
    /// `#[allow(rc_fallback)]`. Errors from `#[no_rc]` / `@no_rc` are
    /// not suppressed.
    pub(crate) suppress_rc_notes: bool,
    /// Function keys where RC notes are suppressed via `#[allow(rc_fallback)]`.
    /// Consulted after Phase 2 when emitting flavor-annotated notes.
    pub(crate) suppressed_rc_fn_keys: HashSet<String>,
    /// Consume sites that are not moves under the v2 core. See
    /// [`OwnershipCheckResult::core_non_move_sources`].
    pub(crate) core_non_move_sources: HashSet<SpanKey>,
    /// The function being checked's own entries of
    /// [`Self::core_non_move_sources`].
    pub(crate) fn_non_move_sources: HashSet<SpanKey>,
    /// Per function, the consume sites at spans copies of one trait default
    /// body share (`TypeCheckResult::default_copy_spans`) that are not moves in
    /// that function's copy. A program-wide span set cannot say which copy
    /// borrows there, so a use after a move in one copy is matched against
    /// its own copy's entries only (B-2026-10-28-11).
    pub(crate) core_copy_non_moves: HashMap<String, HashSet<SpanKey>>,
    /// The element moves at default-copy spans that are moves in their own
    /// copy; `core_move_errors` reports them without the program-wide
    /// [`Self::core_non_move_sources`] filter (B-2026-10-28-12).
    pub(crate) core_copy_index_moves: Vec<Span>,
    /// See [`OwnershipCheckResult::core_read_only_index_lets`].
    pub(crate) core_read_only_index_lets: HashSet<SpanKey>,
    /// See [`OwnershipCheckResult::core_written_index_lets`].
    pub(crate) core_written_index_lets: HashMap<SpanKey, index_let::WrittenIndexLet>,
    /// See [`OwnershipCheckResult::core_only_read_index_lets`].
    pub(crate) core_only_read_index_lets: HashMap<SpanKey, index_let::WrittenIndexLet>,
    /// See [`OwnershipCheckResult::core_read_only_index_elements`].
    pub(crate) core_read_only_index_elements: HashSet<SpanKey>,
    /// The key of each `m[k] = v` on a map, which moves into the map before
    /// `v` runs (core semantics §8.2): the value's span, and the statement's
    /// span and hoisted spelling for a use of the key inside `v`
    /// (B-2026-11-01-46).
    pub(crate) map_assign_keys: HashMap<SpanKey, MapAssignKey>,
    /// Index projections the use classifier saw in a moving position
    /// ([`crate::cfg::Classification::core_index_moves`]), across every
    /// function; turned into `MoveOutOfPlace` errors by `core_move_errors`.
    pub(crate) core_index_moves: Vec<Span>,
    /// [`crate::cfg::Classification::core_borrow_moves`], across every
    /// function; turned into `MoveOutOfPlace` errors by `core_move_errors`.
    pub(crate) core_borrow_moves: Vec<Span>,
    /// [`crate::cfg::Classification::core_escaping_borrow_captures`], across
    /// every function; turned into `MoveOutOfPlace` errors by
    /// `core_move_errors`. The third field is where `own ` makes the
    /// captured place's root parameter owned, when it borrows only because
    /// it is bare.
    pub(crate) core_escaping_borrow_captures: Vec<(Span, String, Option<Span>)>,
    /// Non-`Copy` places returned bare into a `ref` / `mut ref` slot of the
    /// return type (B-2026-10-22-28); turned into `MoveOutOfPlace` errors by
    /// `core_move_errors`.
    pub(crate) core_bare_ref_returns: Vec<ref_return::BareRefReturn>,
    /// [`crate::cfg::Classification::core_projection_consumes`], across
    /// every function.
    pub(crate) core_projection_consumes: FxHashMap<SpanKey, (Span, String)>,
    /// [`crate::cfg::Classification::core_pattern_part_roots`], across
    /// every function.
    pub(crate) core_pattern_part_roots: rustc_hash::FxHashSet<SpanKey>,
    /// The part a use-after-move witness pairs, keyed by its consume and
    /// use spans, when the consume moves a part of its root
    /// ([`crate::cfg::witness_consume_place`], B-2026-11-25-45).
    pub(crate) core_witness_parts: FxHashMap<(SpanKey, SpanKey), crate::cfg::PlacePath>,
    /// Consume sites (keyed by span) that move a place a `let`-bound
    /// closure, used after the move, captures by borrow, with that
    /// closure's name (B-2026-11-03-6).
    pub(crate) core_live_closure_moves: FxHashMap<SpanKey, String>,
    /// Effective `panic_on_alloc_failure` (phase-8-stdlib-floor item 6). `true`
    /// (the default) leaves RC fallback as a perf note; `false` (hard mode)
    /// turns every RC-fallback site into a hard
    /// `E_RC_FALLBACK_ALLOCATES_UNDER_FALLIBLE_PROFILE` error. Set via
    /// [`Self::with_profile_config`]; defaulted `true` in [`Self::new`].
    pub(crate) panic_on_alloc_failure: bool,
    /// RC elision phase A output — populated by `compute_elision`.
    pub(crate) elided_bindings: HashMap<String, HashSet<String>>,
    pub(crate) elision_blocked: HashMap<String, Vec<ElisionBlocked>>,
    pub(crate) elided_clusters: HashMap<String, Vec<ElidedCluster>>,
    pub(crate) headerless_types: HashMap<String, (usize, Vec<String>)>,
    /// Reshaper fns → `dummy` sentinel binding (see the result-struct
    /// field of the same name). Populated by `compute_elision`.
    pub(crate) headerless_reshaper_dummies: HashMap<String, String>,
    /// `fix_diff` envelope sidecar — phase-7 line 197 follow-up. Keyed
    /// by the diagnostic's primary `SpanKey`, value is the list of
    /// machine-applicable `TextEdit`s. Populated only by the
    /// `concurrent_shared` pass for `ConcurrentSharedStruct` /
    /// `ConcurrentPlainStruct` diagnostics; other passes leave it empty.
    /// Surfaced to consumers via `OwnershipCheckResult.error_fix_diffs`.
    pub(crate) error_fix_diffs: FxHashMap<crate::resolver::SpanKey, Vec<crate::resolver::TextEdit>>,
    /// B-2026-08-01-33 mechanism 2 — `shared` type names promoted to ATOMIC
    /// refcounting so a multi-branch `par {}` capture could be admitted. Every
    /// refcount op on one of these types must take the atomic path, wherever
    /// it is emitted: an interior handle materialized by a traversal, a retain
    /// inside a callee, or a drop-walk's inner dec. Codegen ORs this into
    /// `heap_type_uses_atomic_rc`, which is the single funnel all four
    /// refcount dispatchers share.
    pub(crate) atomic_promoted_types: std::collections::HashSet<String>,
    /// B-2026-08-01-33 mechanism 3, stage 2.5 — initializer spans of the `let`
    /// bindings the frozen-escape walk admitted as non-counting aliases.
    /// Accumulated across functions (spans are unique program-wide) and
    /// surfaced via `OwnershipCheckResult::frozen_alias_bindings`.
    pub(crate) frozen_alias_bindings: FxHashSet<SpanKey>,
    /// Stage 3c — initializer spans of the `let`s proved to be frozen-element
    /// containers. Accumulated across functions (spans are unique
    /// program-wide) and surfaced via
    /// `OwnershipCheckResult::frozen_element_containers`.
    pub(crate) frozen_element_containers: FxHashSet<SpanKey>,
    /// Type name of each binding in scope for the current function.
    /// Used so RC trigger sites can look up `@no_rc` on the type.
    pub(crate) binding_type_names: FxHashMap<String, String>,
    /// Full type of each binding in scope for the current function.
    /// Parallel to `binding_type_names` but stores the structured `Type`
    /// rather than just the head name. Populated at the param-scan and
    /// at every `let` binding's RHS span (which is unaliased — unlike
    /// the LHS / chained-access spans the typechecker may overwrite).
    /// Consumed by `consume_named_binding` to look up Copy-ness without
    /// going through the unreliable `expr_types[span]` path.
    pub(crate) binding_types: FxHashMap<String, Type>,
    // Round 12.38 — once-callable closure tracking removed from the
    // ownership-side state machine. Detection now lives in
    // `use_classifier::UseClassifier::once_callable_closures` (round
    // 12.20); UAM/RC emission is owned by `populate_predicate_outputs`.
    /// Bindings introduced by a **non-`mut`** `let pat = e;`, mapped to the
    /// span of the `let` statement that introduced them. Drives design.md
    /// § Variable Binding Rules "immutable by default": reassigning such a
    /// binding, compound-assigning it, writing through one of its fields or
    /// elements, or calling a `mut ref self` method on it is a compile error
    /// (B-2026-07-27-9 — before that fix, `is_mut` was parsed, round-tripped
    /// by the formatter, and then enforced by nobody).
    ///
    /// Keyed by bare name, like the sibling `states` map: a later `let mut x`
    /// removes the entry. `check_block` restores the map when a block ends,
    /// so a `let` inside it does not outlive it: an inner `let x = 3;` once
    /// left an outer `let mut x` unwritable after the block, a false
    /// positive (B-2026-11-09-99). A binding a match arm or a `for` pattern
    /// introduces still clears the name past its scope, which can only
    /// under-report.
    ///
    /// `let x: T;` (the uninitialized form) is NOT tracked here — it has its
    /// own first-assignment-is-initialization state machine in `ValueState::
    /// {Uninit, InitOnce}`, which predates this map and already reports the
    /// same `ReassignToImmutable` diagnostic on the second write.
    pub(crate) immutable_lets: FxHashMap<String, Span>,
    /// What `immutable_lets` held before each change, so ending a
    /// block replays its changes back instead of cloning the whole
    /// map at every block (quadratic in a long function: 3200
    /// closure blocks each cloned a map of thousands of lets,
    /// B-2026-12-04-75).
    immutable_lets_undo: Vec<(String, Option<Span>)>,
    /// `unused_mut`: the current function's `let mut` statements, keyed by
    /// the statement's offset (a loop body is walked more than once). A
    /// write to a name marks every one of them that binds it, so a shadowed
    /// `let mut` is never reported for a write the checker cannot place.
    fn_mut_lets: FxHashMap<usize, MutLet>,
    /// The `unused_mut` level the current function's or `impl` block's
    /// attribute gives.
    fn_unused_mut_level: Option<crate::lints::LintLevel>,
    /// `#[allow(deprecated)]` (or `expect`) on the function or its `impl`.
    fn_allows_deprecated: bool,
    unused_muts: Vec<UnusedMut>,
    unmarked_method_mut_args: Vec<Span>,
    marked_method_non_mut_args: Vec<MarkedNonMutArg>,
    /// `Type.method` → declared receiver mode (`self` / `ref self` /
    /// `mut ref self`). Populated once at construction by walking the
    /// program's impl blocks and trait declarations. Consulted at every
    /// `MethodCall` to drive consume-vs-read classification of the receiver
    /// per design.md § Consume Predicate step 1.
    pub(crate) method_self_modes: FxHashMap<String, SelfParam>,
    /// Callee name → per-position parameter ownership modes. Free functions
    /// are keyed by bare name (`"my_fn"`); static methods (impl methods
    /// with no `self_param`) are keyed by `"Type.method"`. The mode of
    /// each position is derived from the syntactic param type — `ref T`
    /// → `Ref`, `mut ref T` / `mut Slice[T]` → `MutRef`, otherwise
    /// `Own`. Drives `Call`-arg consume-vs-read classification per
    /// design.md § Consume Predicate step 2.
    pub(crate) callee_param_modes: FxHashMap<String, Vec<OwnershipMode>>,
    /// The traits declaring each static method name
    /// ([`collect_trait_static_methods`]).
    pub(crate) trait_static_methods: FxHashMap<String, Vec<String>>,
    /// Bare names bound by this unit's `import` declarations, aliases
    /// included. Lets `arg_is_borrow_position` tell an IMPORTED free function
    /// — whose signature lives in another module, so it has no
    /// `callee_param_modes` entry under single-file `karac check` — from a
    /// function-typed local, whose absence from that table means something
    /// else. B-2026-07-29-16.
    pub(crate) imported_names: FxHashSet<String>,
    /// Instance-method key (`"Type.method"`) → per-position NON-self
    /// parameter ownership modes. Companion to `callee_param_modes` (which
    /// is static-only): instance methods dispatch as `MethodCall`, so their
    /// arg classification reads modes here. Position `i` maps 1:1 to call-arg
    /// `i` (the receiver is `method_self_modes`). Lets a `ref`/`mut ref`/
    /// `mut Slice` method arg be a borrow (read), not a consume — without it
    /// a borrowed struct arg was spuriously RC-promoted (B-2026-06-12-8).
    pub(crate) method_param_modes: FxHashMap<String, Vec<OwnershipMode>>,
    /// The keys of `method_param_modes` by method name (`"Vec.push"` under
    /// `push`): a lookup by name reads its few entries rather than walking
    /// every method of the program and the library (B-2026-11-10-29).
    pub(crate) method_keys_by_name: FxHashMap<String, Vec<String>>,
    /// Callee name → per-position "is the formal a slice?" flag. `Some(true)`
    /// for `mut Slice[T]`, `Some(false)` for `Slice[T]`, `None` for
    /// non-slice formals. Drives the Slice 1 call-arg coercion site
    /// detection: when a Vec / Array / Slice expression flows into a
    /// formal slot whose type is `Slice[T]` / `mut Slice[T]`, the
    /// implicit coercion creates a slice view that needs source
    /// attribution. Same key convention as `callee_param_modes`.
    pub(crate) callee_param_slice_kind: FxHashMap<String, Vec<Option<bool>>>,
    /// `impl Trait` slice 4 — callee name → positional indices of
    /// parameters whose borrow regions are captured by the callee's
    /// return-position `impl Trait` existential. Derived from
    /// `typecheck_result.impl_trait_captures` and the callee's param
    /// list at OwnershipChecker construction time. The `expr_check.rs`
    /// `Call` arm consults this map to register a `slice_borrow_sources`
    /// entry on the call's span for each captured argument so the
    /// existing let-binding-propagation + drain pipeline flags drops of
    /// the captured source while the returned existential is still
    /// bound. Same key convention as `callee_param_modes`.
    pub(crate) callee_existential_capture_indices: FxHashMap<String, Vec<usize>>,
    /// Slice creation sites recorded by Slice 1. Surfaced via
    /// `OwnershipCheckResult::slice_borrow_sources`. Populated at
    /// `.as_slice()` / `.as_slice_mut()`, range-indexing, and call-arg
    /// coercion sites; the let-binding-rhs site reuses whichever
    /// recording its RHS expression already produced.
    pub(crate) slice_borrow_sources: FxHashMap<SpanKey, (PlaceExpr, bool)>,
    /// Per-binding slice source attribution. Populated at `let pat = rhs`
    /// time when the RHS is a slice creation expression — the binding
    /// name maps to the same `(PlaceExpr, mutable)` pair recorded for the
    /// RHS's span. Consumed by `place_expr_root` so a use of the binding
    /// in a later slice creation chains through to the original storage
    /// root rather than the intermediate slice.
    pub(crate) slice_binding_sources: HashMap<String, (PlaceExpr, bool)>,
    /// Slice 2 — active borrow stack per source root binding name. Pushed
    /// at slice creation sites and at the call-statement-scoped ref-side
    /// boundary; drained at block exit when an entry's `scope_depth` is
    /// strictly greater than the current scope depth. Conflict detection
    /// scans this list at every push to find slice-vs-slice and
    /// slice-vs-ref overlaps against the same root.
    pub(crate) active_borrows: HashMap<String, Vec<ActiveBorrow>>,
    /// The binding that holds each returned borrow `register_ref_return_borrows`
    /// pushed, and the function or method that returned it, keyed by the
    /// borrow's span, so a move of its source can name them
    /// (B-2026-10-30-21).
    pub(crate) returned_borrow_holders: HashMap<SpanKey, (String, String)>,
    /// The field path a consume is moving out of (`p.b` in `take(p.a, p.b)`),
    /// so a live borrow of a disjoint field does not block it
    /// (B-2026-10-21-39).
    pub(crate) moving_place: Option<PlaceExpr>,
    /// Disjoint capture slice 3 — active closure-capture borrows per
    /// captured root binding name. Pushed at the `ExprKind::Closure`
    /// arm in `expr_check.rs` for each `Ref` / `MutRef` entry of the
    /// closure's `closure_capture_path_modes` (Own entries route
    /// through the consume machinery, not borrow tracking). Drained
    /// at block-exit alongside `active_borrows` when an entry's
    /// `scope_depth` strictly exceeds the exiting depth. Path-aware
    /// conflict checks at consume sites (`check_expr_consuming`'s root
    /// dispatch + `consume_named_binding`) compare the consume's place-
    /// expression projection against each entry's `path.projection`
    /// using bidirectional prefix overlap so disjoint sibling-path
    /// access remains permitted.
    pub(crate) closure_capture_borrows: HashMap<String, Vec<ActiveClosureCapture>>,
    /// Slice 2 — current block scope depth, incremented on `check_block`
    /// entry and decremented on exit. Used to stamp `ActiveBorrow` and
    /// to drive the drain-on-exit cleanup. Top-level fn body sits at
    /// depth 1 after entry; nested blocks bump deeper.
    pub(crate) current_scope_depth: usize,
    /// Slice 2 — scope depth at which each binding was declared. Used by
    /// drop-of-borrowed detection: at block-exit drain, a source binding
    /// whose scope ends now (`scope_depth == current_scope_depth`) with
    /// any live slice into it whose own binding scope is shallower
    /// triggers shape D.
    pub(crate) binding_scope_depth: HashMap<String, usize>,
    /// Slice 2 — scope depth at which each slice binding was declared.
    /// Populated at the `StmtKind::Let` arm when the RHS produced a
    /// `slice_borrow_sources` entry. Drives the drop-of-borrowed
    /// trigger comparison.
    pub(crate) slice_binding_scope_depth: HashMap<String, usize>,
    /// The creation key of the slice borrow each slice binding holds (the
    /// `slice_borrow_sources` key of its `let`'s value), so the borrow can
    /// end at the binding's last use rather than its scope's end
    /// (core-semantics.md §5: a borrow is live to its last use).
    pub(crate) slice_binding_keys: HashMap<String, SpanKey>,
    /// Phase-7-codegen.md line 45 — the use-classifier's `Classification`
    /// for the function currently being checked. Populated by
    /// `check_function` before walking the body; consulted by
    /// `check_expr_consuming`'s `Closure` arm to decide each capture's
    /// mode (`Own` if the body has a `ConsumeOrigin::ClosureCapture`-
    /// tagged consume of the binding) without consulting the legacy
    /// state-machine's post-walk `ValueState::Moved` state. `None`
    /// outside a `check_function` invocation.
    pub(crate) current_classification: Option<crate::cfg::Classification>,
    /// The D5 migration walk's state (`d5_migrate`); `None` outside it.
    pub(crate) d5: Option<d5_migrate::D5State>,
    /// This checker is a trial run of [`Self::own_param_keeps_callers`].
    pub(crate) own_trial: bool,
    /// The position that trial run takes `own`: (function key, parameter
    /// index, whether it is an instance method's).
    pub(crate) own_trial_position: Option<(String, usize, bool)>,
    /// Stack of enclosing loop / break-target frames for the walk in
    /// progress, driving post-`loop` break-dominance definite assignment
    /// (B-2026-08-17-17). Pushed/popped by the `While` / `WhileLet` /
    /// `For` / `Loop` arms of `check_expr_reading`; `Break` records a
    /// state snapshot into its resolved target frame. Cleared per
    /// function.
    pub(crate) loop_da_stack: Vec<LoopDaFrame>,
}

/// The first step of a `Clone` fix whose edit `karac fix` writes: the derive
/// on a local type, or the bound on a type parameter.
pub(crate) fn clone_step(ty: &str, edit: &crate::resolver::TextEdit) -> String {
    if edit.replacement.starts_with("#[") {
        format!("add `#[derive(Clone)]` to '{ty}'")
    } else {
        format!("bound '{ty}' by `Clone`")
    }
}

/// The use-after-move advice when the move was a `.raw()` on an owned
/// distinct wrapper, which gives the wrapper up (design.md § Distinct Types,
/// B-2026-11-18-17): no `own` parameter is involved.
pub(crate) fn raw_move_advice(binding: &str, supports_clone: bool) -> String {
    let copy = if supports_clone {
        format!(", or unwrap a copy (`{binding}.clone().raw()`)")
    } else {
        String::new()
    };
    format!(
        "`.raw()` on an owned value gives up '{binding}' (design.md § Distinct Types): keep \
         the base it returns and use that in place of '{binding}'{copy}"
    )
}

/// The derive fix-it's advice for reusing moved `binding`. When the derive
/// is only the first of several (`first_step`: `Prog { ops: Vec[Op] }` takes
/// `Copy` on `Op` before `Clone` on `Prog`), it says so rather than claim the
/// value then copies (B-2026-10-25-15).
pub(crate) fn derive_advice(
    ty: &str,
    edit: &crate::resolver::TextEdit,
    binding: &str,
    first_step: bool,
) -> String {
    let clone = edit.adds_clone();
    let add = if clone {
        clone_step(ty, edit)
    } else {
        format!("add `#[derive(Copy, Clone)]` to '{ty}' (its fields are all `Copy`)")
    };
    if first_step {
        format!(
            "{add}, the first of the derives '{binding}' needs before it can be cloned \
             (`karac fix` adds the next one)"
        )
    } else if clone {
        format!("{add} and clone '{binding}' at the move site (`{binding}.clone()`)")
    } else {
        format!(
            "add `#[derive(Copy, Clone)]` to '{ty}' (its fields are all `Copy`, so '{binding}' is \
             copied instead of moved)"
        )
    }
}

impl<'a> OwnershipChecker<'a> {
    /// Emit a "wrote to a non-`mut` binding" diagnostic (B-2026-07-27-9).
    ///
    /// `write_span` is the offending write site — that is where the message
    /// points, because that is where the programmer's mistake is visible.
    /// The machine-applicable edit, however, targets the **declaration**:
    /// `TextEdit` carries its own `offset`/`length` independent of the
    /// diagnostic's span, so `karac fix` inserts `mut` at the `let` while the
    /// message stays at the write. The insertion is a zero-length edit right
    /// after the three characters of `let`, which renders as `let mut x`
    /// regardless of how much whitespace separates the keyword from the
    /// pattern (`let   x` → `let mut   x`).
    ///
    /// No-op when `name` is not a non-`mut` `let` binding, so call sites can
    /// invoke it unconditionally on any write they see.
    pub(crate) fn report_write_to_immutable_binding(
        &mut self,
        name: &str,
        write_span: &Span,
        kind: OwnershipErrorKind,
        message: String,
    ) {
        self.mark_mut_let_written_through(name, false);
        // A binding whose type is itself a reference handle (`mut ref T` from
        // `map.entry(k).or_insert(v)`, a raw `*mut T` from `as_mut_ptr()`, a
        // `shared`/`Rc`/`Arc` value) names a referent it does not own. Every
        // write rooted at it — `*p = v`, the deref-elided `r += 1`, a field or
        // element store, a `mut ref self` method — mutates that referent and
        // leaves the binding pointing exactly where it did before. `let` froze
        // the handle, and the handle is unchanged, so the rule does not apply.
        if self.binding_is_reference_handle(name) {
            return;
        }
        self.report_immutable_binding_error(name, write_span, kind, message);
    }

    /// The error for a write to `name`, a `let` without `mut`, with the fix
    /// that adds it. Nothing when `name` is no such binding.
    pub(crate) fn report_immutable_binding_error(
        &mut self,
        name: &str,
        write_span: &Span,
        kind: OwnershipErrorKind,
        message: String,
    ) {
        let Some(let_span) = self.immutable_lets.get(name).cloned() else {
            return;
        };
        self.errors.push(OwnershipError {
            message: format!(
                "{} — `{}` is declared without `mut` at line {}:{}",
                message, name, let_span.line, let_span.column
            ),
            span: *write_span,
            kind,
            suggestion: Some(format!("change the declaration to `let mut {}`", name)),
            replacement: Some(Box::new(crate::resolver::TextEdit {
                offset: let_span.offset + "let".len(),
                length: 0,
                replacement: " mut".to_string(),
            })),
            consume_span: Some(let_span),
        });
    }

    /// `unused_mut`: a write to `name` uses every `let mut` of the current
    /// function that binds it.
    pub(crate) fn mark_mut_let_written(&mut self, name: &str) {
        for m in self.fn_mut_lets.values_mut() {
            if !m.written && m.names.iter().any(|n| n == name) {
                m.written = true;
            }
        }
    }

    /// `unused_mut`: a write rooted at `name` that is not a rebind. One
    /// through a reference handle (a `mut ref T`, a `shared` value, a raw
    /// pointer, a `mut Slice`) lands in the referent and leaves the binding
    /// as it was, so it needs no `let mut` and uses none (B-2026-11-10-19);
    /// the error path exempts it for the same reason. Not a `let mut` whose
    /// initializer is a `ref T`, or a `mut ref T` of a `Copy` `T`: that
    /// `let mut` makes the binding a copy of the value (core-semantics.md
    /// §1.1), so the write is the binding's and dropping the `mut` would
    /// turn it into a write through the reference. `whole` is a lend of the
    /// binding itself (`f(mut x)`, `x.m()` with a `mut ref self` `m`): only a
    /// `mut ref` or `mut Slice` binding forwards its borrow there, while a
    /// `shared` one is lent as the handle, which the callee can rebind
    /// (`*tail = n`), so that write uses the `mut`.
    pub(crate) fn mark_mut_let_written_through(&mut self, name: &str, whole: bool) {
        let lands_elsewhere = match self.binding_types.get(name) {
            Some(Type::Ref(_)) => false,
            Some(Type::MutRef(t)) => !self.is_copy_type(t),
            Some(Type::Slice { mutable: true, .. }) => true,
            _ => !whole && self.binding_is_reference_handle(name),
        };
        if !lands_elsewhere {
            self.mark_mut_let_written(name);
        }
    }

    /// Calling a local `MutFn` closure needs `let mut` (design.md §7), so
    /// the call uses its binding's `mut`.
    pub(crate) fn mark_mut_fn_call(&mut self, callee: &Expr) {
        // A `MutFn` in a field or a collection writes its place, so a plain
        // `let` root needs `mut` (core-semantics §9.6, B-2026-11-13-3).
        if let ExprKind::FieldAccess { object, .. }
        | ExprKind::TupleIndex { object, .. }
        | ExprKind::Index { object, .. } = &callee.kind
        {
            if self
                .typecheck_result
                .mut_fn_place_calls
                .contains(&SpanKey::from_span(&callee.span))
                && !self.receiver_is_shared_handle(object)
            {
                if let Some(root) = Self::root_identifier(callee) {
                    self.report_write_to_immutable_binding(
                        &root,
                        &callee.span,
                        OwnershipErrorKind::MutateImmutableBinding,
                        format!("cannot call the `MutFn` stored in `{root}`"),
                    );
                }
            }
            return;
        }
        if let ExprKind::Identifier(name) = &callee.kind {
            if self
                .typecheck_result
                .mut_fn_local_calls
                .contains(&SpanKey::from_span(&callee.span))
            {
                self.mark_mut_let_written(name);
            }
        }
    }

    /// A `mut ref self` method called on a constant (`TABLE.sort()`,
    /// `CC.bump()`): a constant is a value, each use a fresh one (design.md
    /// § Constants), so the write could change nothing (B-2026-11-06-21).
    /// `name` is the receiver's root; a local or parameter of that name
    /// shadows the constant. True when reported.
    pub(crate) fn report_write_to_constant(
        &mut self,
        name: &str,
        write_span: &Span,
        method: &str,
        states: &HashMap<String, ValueState>,
        param_types: &HashMap<String, Type>,
    ) -> bool {
        if states.contains_key(name)
            || param_types.contains_key(name)
            || self.binding_scope_depth.contains_key(name)
            || !self
                .program
                .items
                .iter()
                .any(|i| matches!(i, crate::ast::Item::ConstDecl(c) if c.name == name))
        {
            return false;
        }
        let shown = crate::block_consts::source_name(name);
        self.errors.push(OwnershipError {
            message: format!(
                "cannot call `{method}` on constant `{shown}`: `{method}` takes `mut ref self`, and a \
                 constant is a value, not a place; each use builds a fresh one, so the write would \
                 change nothing (design.md § Constants)"
            ),
            span: *write_span,
            kind: OwnershipErrorKind::MutateImmutableBinding,
            suggestion: Some(format!(
                "bind a copy first (`let mut v = {name};`) and call `{method}` on it"
            )),
            replacement: None,
            consume_span: None,
        });
        true
    }

    /// B-2026-08-21-7 — a call-site `mut` marker is a WRITE to the marked
    /// binding, and obeys the same `let mut` rule as every other write.
    ///
    /// The rule already covered the two shapes design.md § Variable Binding
    /// Rules names — reassignment (`v[0] = 1`, `x += 1`) and a `mut ref self`
    /// method (`v.push(x)`, caught in `check_expr_reading`'s MethodCall arm)
    /// — but not the third. So `bump(mut x)` over a `let x` mutated a binding
    /// the declaration had frozen, on every backend, with a clean `karac
    /// check`, while `x = x + 1` on that same binding was correctly refused.
    /// The marker, whose whole job is to make the mutation VISIBLE at the call
    /// site, was the one spelling that escaped the check the declaration is
    /// supposed to enforce.
    ///
    /// KEYED ON THE MARKER, not on the callee's parameter mode. The
    /// typechecker has already settled that the two agree: a marker is
    /// required exactly at a `mut ref T` / `mut Slice[T]` slot fed a FRESH
    /// binding, and rejected everywhere else (`check_call_site_marker`). The
    /// case the marker does not cover — a forwarded `mut ref` argument, which
    /// needs no marker — is one the rule must not fire on anyway: its root is
    /// a reference handle, which `report_write_to_immutable_binding` exempts
    /// because `let` froze the handle, not the referent.
    ///
    /// Shares the `shared`-handle exemption with the assignment arm for the
    /// same reason it does: a path crossing a `shared` hop writes the
    /// reference-counted pointee, not the binding.
    pub(crate) fn report_mut_marked_arg_write(&mut self, arg: &crate::ast::CallArg) {
        if arg.mut_marker {
            if let Some(root) = Self::root_identifier(&arg.value) {
                let whole = matches!(arg.value.kind, ExprKind::Identifier(_));
                self.mark_mut_let_written_through(&root, whole);
            }
        }
        if !arg.mut_marker {
            return;
        }
        // The bare binding marked `mut` is lent itself, not its referent: a
        // `shared` value (or any handle that is not a `mut ref` or `mut
        // Slice`, which forward their borrow) can be rebound by the callee
        // (`*t = n`), which is what `let mut` licenses (design.md § Call-site `mut`
        // markers; B-2026-11-10-22).
        if let ExprKind::Identifier(name) = &arg.value.kind {
            let forwards = matches!(
                self.binding_types.get(name),
                Some(Type::MutRef(_) | Type::Slice { mutable: true, .. })
            );
            if !forwards && self.binding_is_reference_handle(name) {
                self.report_immutable_binding_error(
                    name,
                    &arg.value.span,
                    OwnershipErrorKind::MutateImmutableBinding,
                    format!("cannot pass `{name}` as `mut`"),
                );
                return;
            }
        }
        if self.place_writes_through_shared(&arg.value) {
            return;
        }
        // A marked argument that is itself a `mut ref` / `mut Slice` (`h.1`
        // of a `split_at_mut` pair) forwards that borrow: v1 marks it too
        // (B-2026-10-14-25), and the write lands in its referent, not in the
        // binding that holds the handle. A sub-range `v[a..b]` is a slice
        // too, but one made here, of `v`: it writes `v`.
        let sub_range = matches!(&arg.value.kind,
            ExprKind::Index { index, .. } if matches!(index.kind, ExprKind::Range { .. }));
        if self.expr_is_shared_handle(&arg.value)
            || !sub_range
                && self
                    .typecheck_result
                    .expr_types
                    .get(&SpanKey::from_span(&arg.value.span))
                    .is_some_and(|t| matches!(t, Type::Slice { mutable: true, .. }))
        {
            return;
        }
        let Some(root) = Self::root_identifier(&arg.value) else {
            return;
        };
        self.report_write_to_immutable_binding(
            &root,
            &arg.value.span,
            OwnershipErrorKind::MutateImmutableBinding,
            format!("cannot pass `{}` as `mut`", root),
        );
    }

    /// A `mut ref name` pattern binding (`docs/core-semantics.md` §4.6)
    /// borrows a part of its scrutinee mutably, which is a write to the
    /// scrutinee's root binding: it needs `let mut`, like `bump(mut x)`.
    pub(crate) fn report_mut_ref_pattern_write(
        &mut self,
        pattern: &crate::ast::Pattern,
        scrutinee: &Expr,
    ) {
        if self.program.mut_ref_binding_spans.is_empty()
            || self.place_writes_through_shared(scrutinee)
        {
            return;
        }
        let Some(root) = Self::root_identifier(scrutinee) else {
            return;
        };
        for (name, span) in pattern.binding_name_spans() {
            if self
                .program
                .mut_ref_binding_spans
                .contains(&crate::resolver::SpanKey::from_span(&span))
            {
                self.report_write_to_immutable_binding(
                    &root,
                    &span,
                    OwnershipErrorKind::MutateImmutableBinding,
                    format!("cannot bind `mut ref {name}` into `{root}`"),
                );
                return;
            }
        }
    }

    /// Record (or clear) the non-`mut` status of every binding a `let`
    /// pattern introduces. A `let mut` **removes** the names, so shadowing an
    /// immutable binding with a mutable one (`let x = 1; let mut x = x;` —
    /// the idiom design.md § Variable Binding Rules prescribes for making one
    /// field of a destructure mutable) correctly unlocks writes.
    pub(crate) fn record_let_mutability(&mut self, pattern: &Pattern, is_mut: bool, span: &Span) {
        if is_mut {
            let names = pattern.binding_names();
            if !names.is_empty() {
                self.fn_mut_lets.entry(span.offset).or_insert(MutLet {
                    let_span: *span,
                    names,
                    written: false,
                });
            }
        }
        for (name, at) in pattern.binding_name_spans() {
            // A `mut ref name` binding is a mutable borrow whatever the `let`
            // says; the write it allows lands in the scrutinee, whose own
            // `let mut` [`Self::report_mut_ref_pattern_write`] checks.
            let mut_ref = self
                .program
                .mut_ref_binding_spans
                .contains(&crate::resolver::SpanKey::from_span(&at));
            if is_mut || mut_ref {
                self.clear_immutable_let(&name);
            } else {
                let prev = self.immutable_lets.insert(name.clone(), *span);
                self.immutable_lets_undo.push((name, prev));
            }
        }
    }

    pub fn new(program: &'a Program, typecheck_result: &'a TypeCheckResult) -> Self {
        let method_param_modes = collect_method_param_modes(program);
        let method_keys_by_name = method_keys_by_name(&method_param_modes);
        OwnershipChecker {
            program,
            typecheck_result,
            param_modes: HashMap::new(),
            declared_param_modes: HashMap::new(),
            param_mode_derivation: HashMap::new(),
            usage_sites: Vec::new(),
            all_uam_consume_sites: std::collections::HashSet::new(),
            uam_bindings: std::collections::HashSet::new(),
            closure_param_modes: FxHashMap::default(),
            closure_captures: FxHashMap::default(),
            closure_capture_paths: FxHashMap::default(),
            closure_capture_path_modes: FxHashMap::default(),
            par_capture_modes: FxHashMap::default(),
            whole_root_capture_reasons: FxHashMap::default(),
            closure_function: FxHashMap::default(),
            closure_spans: FxHashMap::default(),
            errors: Vec::new(),
            notes: Vec::new(),
            rc_values: HashMap::new(),
            arc_values: HashMap::new(),
            current_function: String::new(),
            copy_bounded_type_params: HashSet::new(),
            suppress_rc_notes: false,
            suppressed_rc_fn_keys: HashSet::new(),
            core_non_move_sources: HashSet::new(),
            fn_non_move_sources: HashSet::new(),
            core_copy_non_moves: HashMap::new(),
            core_copy_index_moves: Vec::new(),
            core_read_only_index_lets: HashSet::new(),
            core_written_index_lets: HashMap::new(),
            core_only_read_index_lets: HashMap::new(),
            core_read_only_index_elements: HashSet::new(),
            map_assign_keys: HashMap::new(),
            core_index_moves: Vec::new(),
            core_borrow_moves: Vec::new(),
            core_escaping_borrow_captures: Vec::new(),
            core_bare_ref_returns: Vec::new(),
            core_projection_consumes: FxHashMap::default(),
            core_pattern_part_roots: Default::default(),
            core_witness_parts: FxHashMap::default(),
            core_live_closure_moves: FxHashMap::default(),
            panic_on_alloc_failure: true,
            elided_bindings: HashMap::new(),
            elision_blocked: HashMap::new(),
            elided_clusters: HashMap::new(),
            headerless_types: HashMap::new(),
            headerless_reshaper_dummies: HashMap::new(),
            error_fix_diffs: FxHashMap::default(),
            atomic_promoted_types: std::collections::HashSet::new(),
            frozen_alias_bindings: FxHashSet::default(),
            frozen_element_containers: FxHashSet::default(),
            binding_type_names: FxHashMap::default(),
            binding_types: FxHashMap::default(),
            immutable_lets: FxHashMap::default(),
            immutable_lets_undo: Vec::new(),
            fn_mut_lets: FxHashMap::default(),
            fn_unused_mut_level: None,
            fn_allows_deprecated: false,
            unused_muts: Vec::new(),
            unmarked_method_mut_args: Vec::new(),
            marked_method_non_mut_args: Vec::new(),
            method_self_modes: collect_method_self_modes(program),
            callee_param_modes: collect_callee_param_modes(program),
            trait_static_methods: collect_trait_static_methods(program),
            imported_names: crate::use_classifier::collect_imported_names_pub(program)
                .into_iter()
                .collect(),
            method_param_modes,
            method_keys_by_name,
            callee_param_slice_kind: collect_callee_param_slice_kind(program),
            callee_existential_capture_indices: collect_callee_existential_capture_indices(
                program,
                typecheck_result,
            ),
            slice_borrow_sources: FxHashMap::default(),
            slice_binding_sources: HashMap::new(),
            active_borrows: HashMap::new(),
            returned_borrow_holders: HashMap::new(),
            moving_place: None,
            loop_da_stack: Vec::new(),
            closure_capture_borrows: HashMap::new(),
            current_scope_depth: 0,
            binding_scope_depth: HashMap::new(),
            slice_binding_scope_depth: HashMap::new(),
            slice_binding_keys: HashMap::new(),
            current_classification: None,
            d5: None,
            own_trial: false,
            own_trial_position: None,
        }
    }

    /// Attach the manifest's `[profile]`-table knob carrier
    /// (phase-8-stdlib-floor item 6). Builder method, defaulted to "panicking
    /// allocation allowed" in [`Self::new`]. Accepts a bare
    /// [`crate::manifest::CompileProfile`] (via `From`) or the full
    /// [`crate::manifest::ProfileConfig`], mirroring the effect-checker /
    /// typechecker legs; only the `panic_on_alloc_failure` bit is retained.
    pub fn with_profile_config(
        mut self,
        config: impl Into<crate::manifest::ProfileConfig>,
    ) -> Self {
        self.panic_on_alloc_failure = config.into().panics_on_alloc_failure();
        self
    }

    /// Check whether a type is Copy — primitives, named types with
    /// #[derive(Copy)], or a generic parameter the function under check
    /// declares `Copy` (B-2026-09-02-19).
    fn is_copy_type(&self, ty: &Type) -> bool {
        // D5 migration: core semantics §1.1 makes no `Result` `Copy`, so a
        // bare `Result` parameter used by value keeps `own`.
        if self.d5.is_some() && mentions_result(ty) {
            return false;
        }
        is_copy_type_in_scope(ty, self.typecheck_result, &self.copy_bounded_type_params)
    }

    pub fn check(mut self) -> OwnershipCheckResult {
        self.check_cycles();
        self.check_items();
        self.promote_rc_to_arc();
        // B-2026-09-27-15 — before the notes, so a rejected binding is reported
        // once, as the error, and not also as an RC it will never get.
        self.emit_rc_fallback_drop_type_errors();
        self.emit_rc_fallback_notes();
        // Fallible-allocation: under `panic_on_alloc_failure = false`, every
        // RC-fallback site becomes a hard error (phase-8-stdlib-floor item 6).
        // Runs after `emit_rc_fallback_notes` (and Rc→Arc promotion) so the
        // `arc_values` flavor is settled; a no-op in the default mode.
        self.emit_rc_fallback_fallible_profile_errors();
        self.enforce_no_rc_attrs();
        self.check_concurrent_shared_struct();
        self.classify_par_capture_modes();
        self.compute_elision();

        // Build representations: parameter modes first, then overlay RC/Arc
        // for any binding (parameter or local) flagged by Phase 1/2. A
        // parameter's is its declared mode, how it is passed, not what its
        // body does with it (B-2026-10-30-35).
        let mut representations = HashMap::new();
        for (func_name, modes) in &self.declared_param_modes {
            for (param_name, mode) in modes {
                let key = format!("{}.{}", func_name, param_name);
                let repr = if Self::contains_in(&self.arc_values, func_name, param_name) {
                    "shared (Arc)"
                } else if Self::contains_in_map(&self.rc_values, func_name, param_name)
                    || self
                        .param_type_head(func_name, param_name)
                        .as_deref()
                        .is_some_and(|n| self.is_shared_type(n))
                {
                    "shared (Rc)"
                } else {
                    match mode {
                        OwnershipMode::Own => "owned (stack)",
                        OwnershipMode::Ref | OwnershipMode::MutRef => "ref (borrow)",
                    }
                };
                representations.insert(key, repr.to_string());
            }
        }
        for (func_name, rc_map) in &self.rc_values {
            for binding in rc_map.keys() {
                let key = format!("{}.{}", func_name, binding);
                let repr = if Self::contains_in(&self.arc_values, func_name, binding) {
                    "shared (Arc)"
                } else {
                    "shared (Rc)"
                };
                representations
                    .entry(key)
                    .or_insert_with(|| repr.to_string());
            }
        }

        // RC-elision safety set. **Default ON** (B-2026-07-15-21): eliding the
        // balanced retain/release pair on a provably read-only, non-escaping
        // `ref`-classified `shared`/`Option[shared]` param is a 17–32% win on
        // read-only tree walks (#100/#104/#111/#112) with byte-identical output,
        // sound by construction (`rc_elide.rs`'s four conditions + the condition-4
        // payload-escape guard). Validated flag-on == flag-off on the full
        // `memory_sanitizer` LSan gate and the codegen E2E suite. Opt OUT with
        // `KARAC_RC_ELIDE_REF_PARAMS=0` (also `off`/`false`) — the escape hatch if
        // the whole-program analysis ever misfires.
        let elide_off = std::env::var("KARAC_RC_ELIDE_REF_PARAMS")
            .map(|v| {
                let v = v.trim();
                v == "0" || v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("false")
            })
            .unwrap_or(false);
        let elidable_ref_params = if elide_off {
            HashMap::new()
        } else {
            crate::rc_elide::safe_elidable_ref_params(self.program, &self.param_modes)
        };

        // B-2026-08-10-21 — harvest the consume site of every `UseAfterMove`
        // for codegen's defensive copy. Derived from the diagnostics rather
        // than recomputed, so the set and the warning can never disagree about
        // which moves are reused: if the user was told, codegen copies.
        let mut use_after_move_consume_sites: std::collections::HashSet<(usize, usize)> = self
            .errors
            .iter()
            .filter(|e| e.kind == OwnershipErrorKind::UseAfterMove)
            .filter_map(|e| e.consume_span.as_ref())
            .map(|sp| (sp.offset, sp.length))
            .collect();
        // B-2026-08-16-7 — union in every OTHER reused consume of an
        // already-diagnosed binding. The diagnostic dedups to one witness
        // per binding, so deriving the copy set from the diagnostics alone
        // missed a binding's second and later moves; each ran its
        // source-zeroing suppression with no copy and the reuse after it
        // read a zeroed value ("length intact, contents empty"). The
        // documented invariant survives in the direction that matters: if
        // the user was told, codegen still copies — this only adds sites,
        // for moves whose reuse the user was ALSO told about (same binding,
        // same warning).
        use_after_move_consume_sites.extend(self.all_uam_consume_sites.iter().copied());

        // B-2026-10-05-77 — lowering renamed every `let` that rebinds a
        // by-value param's name; a diagnostic names the binding as written.
        for e in self.errors.iter_mut().chain(self.notes.iter_mut()) {
            e.message = crate::binding_rename::display_names(&e.message);
            if let Some(s) = e.suggestion.as_mut() {
                *s = crate::binding_rename::display_names(s);
            }
            if let Some(r) = e.replacement.as_mut() {
                r.replacement = crate::binding_rename::display_names(&r.replacement);
            }
        }

        // A field or tuple part stored into a `ref` slot is lent, not moved
        // (`v.push(user.name)` into a `Vec[ref String]`; B-2026-11-22-49):
        // the type check recorded the part, and the use after it is no
        // use after a move.
        if core_rules() {
            let lent = &self.typecheck_result.core_ref_copy_spans;
            let parts = &self.core_projection_consumes;
            self.errors.retain(|e| {
                e.kind != OwnershipErrorKind::UseAfterMove
                    || !e.consume_span.is_some_and(|c| {
                        parts
                            .get(&SpanKey::from_span(&c))
                            .is_some_and(|(moved, _)| lent.contains(&SpanKey::from_span(moved)))
                    })
            });
        }

        // v2 core: a use after a field projection moved (`h.o`) names the
        // projection and clones it, not its root. The projections are known
        // only once each body is classified, after its witnesses were built.
        for e in self.errors.iter_mut() {
            if e.kind != OwnershipErrorKind::UseAfterMove {
                continue;
            }
            let Some(consume) = e.consume_span else {
                continue;
            };
            let Some((moved, text)) = self
                .core_projection_consumes
                .get(&SpanKey::from_span(&consume))
                .cloned()
            else {
                continue;
            };
            // §3.6: a destructuring pattern moved parts of its root; the use
            // overlaps one of them, which the message names, and the clone
            // that repairs it is of the root the pattern takes them from
            // (B-2026-11-25-45).
            let pattern = self
                .core_pattern_part_roots
                .contains(&SpanKey::from_span(&consume));
            let (text, root) = if pattern {
                let root = text.split('.').next().unwrap_or(&text).to_string();
                let part = self
                    .core_witness_parts
                    .get(&(SpanKey::from_span(&consume), SpanKey::from_span(&e.span)))
                    .and_then(|path| {
                        path.iter()
                            .map(|seg| match seg {
                                crate::cfg::PlaceSeg::Field(f) => Some(format!(".{f}")),
                                crate::cfg::PlaceSeg::TupleIndex(i) => Some(format!(".{i}")),
                                crate::cfg::PlaceSeg::Index => None,
                            })
                            .collect::<Option<String>>()
                    })
                    .map(|p| format!("{root}{p}"))
                    .unwrap_or(text);
                (part, root)
            } else {
                (text.clone(), text)
            };
            // §9.6: the move was the call of an `OnceFn` field
            // (`(job.run)()`), worded as a binding's (B-2026-11-07-37).
            let once = &self.typecheck_result.core_once_calls;
            if once.contains(&SpanKey::from_span(&moved))
                || once.contains(&SpanKey::from_span(&consume))
            {
                e.message = format!(
                    "{text} moved by the first call at line {}:{} (an OnceFn is called once, \
                     §9.6)",
                    consume.line, consume.column
                );
                e.suggestion = Some(format!(
                    "call `{text}` once, or have its body clone what it moves out so it is an \
                     `Fn` (design.md §7 Function types and kinds)"
                ));
                e.replacement = None;
                continue;
            }
            let supports_clone = self
                .typecheck_result
                .clonable_expr_spans
                .contains(&SpanKey::from_span(&moved));
            e.message = format!(
                "value '{text}' moved here, used again here (moved at line {}:{})",
                consume.line, consume.column
            );
            if pattern {
                e.message += PATTERN_PART_MOVE;
            }
            let text = root;
            // Inline rather than `derive_copy_fix`: `self.errors` is borrowed.
            let derive_copy = if supports_clone || !core_rules() {
                None
            } else {
                self.typecheck_result
                    .copy_derivable_expr_spans
                    .get(&SpanKey::from_span(&moved))
                    .cloned()
            };
            e.suggestion = Some(if supports_clone {
                format!(
                    "clone '{text}' at the move site (`{text}.clone()`), or restructure to \
                     avoid reuse"
                )
            } else if let Some((ty, edit)) = &derive_copy {
                let first = self
                    .typecheck_result
                    .copy_derive_first_steps
                    .contains(&SpanKey::from_span(&moved));
                let advice = crate::ownership::derive_advice(ty, edit, &text, first);
                format!("{advice}, or restructure to avoid reuse")
            } else {
                format!("restructure to avoid reuse ('{text}' has no `.clone()`)")
            });
            e.replacement = if supports_clone {
                Some(Box::new(crate::resolver::TextEdit {
                    offset: moved.offset + moved.length,
                    length: 0,
                    replacement: ".clone()".to_string(),
                }))
            } else {
                derive_copy.map(|(_, edit)| Box::new(edit))
            };
        }
        // A move of a string-literal binding that check offers `: Str` for
        // is gone once it is a `Str`, which is `Copy`: reporting it would
        // offer a `.clone()` that turns the `Str` back into a `String`
        // (B-2026-10-25-19).
        let retyped = &self.typecheck_result.str_retyped_uses;
        if !retyped.is_empty() {
            self.errors.retain(|e| {
                e.kind != OwnershipErrorKind::UseAfterMove
                    || !(retyped.contains(&SpanKey::from_span(&e.span))
                        || e.consume_span
                            .is_some_and(|c| retyped.contains(&SpanKey::from_span(&c))))
            });
        }
        let mut core_errors = self.core_move_errors();
        // The same for a function result read out of a list of string
        // literals that check offers `: Vec[Str]` for: its element is a
        // `Str` once the fix lands, and `.clone()` would not be wanted
        // (kata 2525).
        if !retyped.is_empty() {
            core_errors.retain(|e| {
                e.kind != OwnershipErrorKind::MoveOutOfPlace
                    || !retyped.contains(&SpanKey::from_span(&e.span))
            });
        }
        OwnershipCheckResult {
            param_modes: self.param_modes,
            declared_param_modes: self.declared_param_modes,
            param_mode_derivation: self.param_mode_derivation,
            use_after_move_consume_sites,
            unused_muts: std::mem::take(&mut self.unused_muts),
            unmarked_method_mut_args: std::mem::take(&mut self.unmarked_method_mut_args),
            marked_method_non_mut_args: std::mem::take(&mut self.marked_method_non_mut_args),
            elidable_ref_params,
            closure_param_modes: self.closure_param_modes,
            closure_captures: self.closure_captures,
            closure_capture_paths: self.closure_capture_paths,
            closure_capture_path_modes: self.closure_capture_path_modes,
            par_capture_modes: self.par_capture_modes,
            whole_root_capture_reasons: self.whole_root_capture_reasons,
            closure_function: self.closure_function,
            closure_spans: self.closure_spans,
            errors: self.errors,
            notes: self.notes,
            core_errors,
            core_non_move_sources: self.core_non_move_sources,
            core_read_only_index_lets: self.core_read_only_index_lets,
            core_written_index_lets: self.core_written_index_lets,
            core_only_read_index_lets: self.core_only_read_index_lets,
            core_read_only_index_elements: self.core_read_only_index_elements,
            representations,
            rc_values: self.rc_values,
            arc_values: self.arc_values,
            slice_borrow_sources: self.slice_borrow_sources,
            queries: Vec::new(),
            suppressed_rc_fn_keys: self.suppressed_rc_fn_keys,
            elided_bindings: self.elided_bindings,
            elision_blocked: self.elision_blocked,
            elided_clusters: self.elided_clusters,
            headerless_types: self.headerless_types,
            headerless_reshaper_dummies: self.headerless_reshaper_dummies,
            error_fix_diffs: self.error_fix_diffs,
            atomic_promoted_types: self.atomic_promoted_types,
            frozen_alias_bindings: self.frozen_alias_bindings,
            frozen_element_containers: self.frozen_element_containers,
        }
    }

    fn contains_in(map: &HashMap<String, HashSet<String>>, fk: &str, bk: &str) -> bool {
        map.get(fk).is_some_and(|s| s.contains(bk))
    }

    fn contains_in_map(
        map: &HashMap<String, HashMap<String, RcEntry>>,
        fk: &str,
        bk: &str,
    ) -> bool {
        map.get(fk).is_some_and(|m| m.contains_key(bk))
    }

    // ── Cycle Detection ─────────────────────────────────────────

    fn check_cycles(&mut self) {
        // Build ownership graph: type name → owned field type names, each
        // tagged with whether every realizing occurrence reached it through a
        // TUPLE (see `owned_edge_targets` for why the tuple is the one
        // container this walk descends into, and why the tag is load-bearing
        // for the diagnostic).
        let mut graph: HashMap<String, Vec<(String, bool)>> = HashMap::new();

        // Dedup a node's outgoing edges by target type NAME, preserving
        // first-occurrence order. A cycle through type `X` is one cycle
        // regardless of how many fields realize the `self → X` edge
        // (`Add(Expr, Expr)` has two `Expr` fields but one back-edge), so
        // without this the DFS below detects — and reports — the same cycle
        // once per realizing field, emitting byte-identical duplicate
        // `ownership cycle detected` diagnostics (same span, same message).
        // Distinct neighbor names (genuinely distinct cycles) are preserved.
        //
        // The merged edge is tuple-mediated only when EVERY occurrence was: a
        // type that reaches `X` both directly and through a tuple has a direct
        // back-edge, and the direct advice (`weak`) is the one that applies.
        let dedup_edges = |edges: Vec<(String, bool)>| -> Vec<(String, bool)> {
            let mut order: Vec<String> = Vec::new();
            let mut via_tuple: HashMap<String, bool> = HashMap::new();
            for (name, tupled) in edges {
                match via_tuple.get_mut(&name) {
                    Some(seen) => *seen = *seen && tupled,
                    None => {
                        order.push(name.clone());
                        via_tuple.insert(name, tupled);
                    }
                }
            }
            order
                .into_iter()
                .map(|n| {
                    let tupled = via_tuple[&n];
                    (n, tupled)
                })
                .collect()
        };

        for (name, info) in &self.typecheck_result.struct_info {
            let mut edges = Vec::new();
            for (_, field_ty, _) in &info.fields {
                owned_edge_targets(field_ty, false, &mut edges);
            }
            graph.insert(name.clone(), dedup_edges(edges));
        }

        for (name, info) in &self.typecheck_result.enum_info {
            let mut edges = Vec::new();
            for (_, variant) in &info.variants {
                match variant {
                    crate::typechecker::VariantTypeInfo::Tuple(types) => {
                        for ty in types {
                            owned_edge_targets(ty, false, &mut edges);
                        }
                    }
                    crate::typechecker::VariantTypeInfo::Struct(fields) => {
                        for (_, ty) in fields {
                            owned_edge_targets(ty, false, &mut edges);
                        }
                    }
                    crate::typechecker::VariantTypeInfo::Unit => {}
                }
            }
            graph.insert(name.clone(), dedup_edges(edges));
        }

        // DFS for cycles
        let mut visited = HashSet::new();
        let mut in_stack = HashSet::new();

        // In source order, not the map's (randomly keyed) order: the type
        // declared first starts the cycle, so the message names the cycle
        // the same way on every run (B-2026-11-17-96).
        let mut all_types: Vec<String> = graph.keys().cloned().collect();
        all_types.sort_by_cached_key(|n| (self.find_type_span(n).offset, n.clone()));
        for type_name in &all_types {
            if !visited.contains(type_name) {
                self.dfs_cycle(
                    type_name,
                    &graph,
                    &mut visited,
                    &mut in_stack,
                    &mut Vec::new(),
                );
            }
        }
    }

    fn dfs_cycle(
        &mut self,
        node: &str,
        graph: &HashMap<String, Vec<(String, bool)>>,
        visited: &mut HashSet<String>,
        in_stack: &mut HashSet<String>,
        path: &mut Vec<String>,
    ) {
        visited.insert(node.to_string());
        in_stack.insert(node.to_string());
        path.push(node.to_string());

        if let Some(neighbors) = graph.get(node) {
            for (neighbor, via_tuple) in neighbors {
                if !visited.contains(neighbor) {
                    self.dfs_cycle(neighbor, graph, visited, in_stack, path);
                } else if in_stack.contains(neighbor) {
                    // Found a cycle
                    let cycle_start = path.iter().position(|n| n == neighbor).unwrap_or(0);
                    let cycle: Vec<&str> = path[cycle_start..].iter().map(|s| s.as_str()).collect();

                    // Find span for the type that starts the cycle
                    let span = self.find_type_span(node);
                    let all_shared = cycle.iter().all(|n| self.is_counted_type(n));
                    // A shared-type cycle whose participants include an enum with a
                    // *base* variant — one that introduces no edge back into the
                    // cycle (`Num(i64)` in `shared enum Expr { Num(i64), Add(Expr,
                    // Expr) }`) — is *breakable*: it builds finite, acyclic trees,
                    // each `shared` child being an RC handle (fixed size). It does
                    // NOT leak, and it is now fully supported end-to-end: codegen
                    // lays it out as an RC heap handle and pattern binding extracts
                    // the recursive field as a pointer (`pattern_payload_*` shared
                    // arms). So a breakable shared cycle is accepted with no
                    // diagnostic — it is the designed mechanism for recursive
                    // shared types. A pure `shared struct` cycle (`A { b: B }`,
                    // `B { a: A }`) has no base escape — every instance is forced
                    // to form a runtime reference cycle that leaks — so it keeps
                    // the `weak` advice. (Recursion through `Option`/`Vec`/`Map`/
                    // `Set` produces no graph edge here and is accepted by
                    // design — see `owned_edge_targets` for why, and for why the
                    // tuple is the one container that DOES produce one.)
                    // A cycle is *breakable* (builds finite, acyclic trees with
                    // no forced runtime reference cycle) when it has BOTH:
                    //   (a) a base escape — some enum variant in the cycle that
                    //       doesn't recurse back in (`Num(i64)`), so finite trees
                    //       can terminate; and
                    //   (b) at least one `shared` participant, whose RC handle is
                    //       a fixed-size indirection that breaks the size
                    //       recursion (the child is a pointer, not inlined).
                    // This covers the direct `shared enum Expr { Num, Add(Expr,
                    // Expr) }` shape AND the AST-port wrapping convention where the
                    // recursive edge passes through a plain `struct` operand
                    // wrapper: `shared enum Expr { Num(i64), Add(BinOp) }` +
                    // `struct BinOp { left: Expr, right: Expr }`. The `BinOp` node
                    // is non-shared, but every `Expr` field it holds is an RC
                    // handle, so `BinOp` is still fixed-size and the tree is
                    // finite — requiring *all* participants to be shared wrongly
                    // rejected this (the structs are the tagged-union operands the
                    // AST port mandates, since v1 forbids a direct nested-enum
                    // payload). A cycle with NO base escape (`shared struct A { b:
                    // B }` / `struct B { a: A }`) stays an error: it has no
                    // termination and forces an infinite/leaking structure.
                    let any_shared = cycle.iter().any(|n| self.is_counted_type(n));
                    let breakable = any_shared && self.cycle_has_base_escape(&cycle);
                    if breakable {
                        continue;
                    }
                    let mut replacement = None;
                    let (message, suggestion) = if *via_tuple {
                        // A tuple-mediated cycle is UNINHABITABLE, not merely
                        // leak-prone, so it gets its own message: every value
                        // of the type would need a complete value of the type
                        // inside it. Reporting it as "will leak" and advising
                        // `weak` would be doubly wrong — nothing leaks because
                        // nothing can be built, and the `weak` downgrade
                        // coercion reaches a field store and a container
                        // element store, not a tuple position.
                        (
                            format!(
                                "type cycle detected: {} → {}, recursing through a tuple. A tuple has no empty case, so no value of this type can ever be constructed.",
                                cycle.join(" → "),
                                neighbor,
                            ),
                            Some(
                                "wrap the recursive position in a type that can terminate the recursion, such as 'Option[T]' or 'Vec[T]'"
                                    .to_string(),
                            ),
                        )
                    } else if all_shared {
                        // design.md § Cycles and `weak`: a shared type reaching
                        // itself through plain fields, with no base case to
                        // end on, is a type no value can inhabit, so nothing
                        // is ever built to leak; `weak` is a running program's
                        // back-edge, not this (B-2026-11-04-72).
                        (
                            format!(
                                "type cycle detected: {} → {}. Every value of this type would need a complete value of the type inside it, so no value of it can ever be constructed.",
                                cycle.join(" → "),
                                neighbor,
                            ),
                            Some(
                                "wrap the recursive position in a type that can terminate the recursion, such as 'Option[T]' or 'Vec[T]'"
                                    .to_string(),
                            ),
                        )
                    } else {
                        // design.md § Recursive enums: the remedy is a
                        // `shared enum`, whose recursive fields are counted
                        // handles, or a `Vec` for spine-only recursion. Kāra
                        // has no `Box`, so the help never offers one (B-2026-11-14-2).
                        let program = self.program;
                        let enum_def = if self.cycle_has_base_escape(&cycle) {
                            std::iter::once(node)
                                .chain(cycle.iter().copied())
                                .find_map(|n| {
                                    program.items.iter().find_map(|it| match it {
                                        Item::EnumDef(e)
                                            if e.name == n && !e.is_shared && !e.is_par =>
                                        {
                                            Some(e)
                                        }
                                        _ => None,
                                    })
                                })
                        } else {
                            None
                        };
                        let help = match enum_def {
                            Some(e) => {
                                replacement = Some(Box::new(crate::resolver::TextEdit {
                                    offset: e.span.offset,
                                    length: 0,
                                    replacement: "shared ".to_string(),
                                }));
                                format!(
                                    "declare it `shared enum {}`, whose recursive fields are counted handles (design.md § Recursive enums require `shared enum`), or wrap the recursive field in 'Vec[T]' for spine-only recursion",
                                    e.name
                                )
                            }
                            None => "wrap the recursive field in a type that can end the recursion, such as 'Option[T]' or 'Vec[T]', or make it a `shared` type with a case that does not recurse"
                                .to_string(),
                        };
                        (
                            format!(
                                "ownership cycle detected: {} → {}. A non-shared type cannot transitively contain itself.",
                                cycle.join(" → "),
                                neighbor,
                            ),
                            Some(help),
                        )
                    };
                    self.errors.push(OwnershipError {
                        message,
                        span,
                        kind: OwnershipErrorKind::OwnershipCycle,
                        suggestion,
                        replacement,
                        consume_span: None,
                    });
                }
            }
        }

        in_stack.remove(node);
        path.pop();
    }

    /// Whether an all-shared type cycle is *breakable*: some enum in the cycle
    /// has a base variant that introduces no direct edge back into the cycle
    /// (e.g. `Num(i64)` / a `Unit` variant in
    /// `shared enum Expr { Num(i64), Add(Expr, Expr) }`). A breakable cycle can
    /// be constructed as a finite, acyclic tree, so the shared (RC) recursion is
    /// size-bounded and leak-free — and it is now fully supported end-to-end
    /// (codegen lays it out as an RC handle; pattern binding extracts the
    /// recursive field as a pointer). `dfs_cycle` accepts it with no diagnostic.
    /// A cycle with no base escape (a mutual `shared struct` cycle, or an enum
    /// whose every variant recurses) forces a runtime reference cycle that
    /// genuinely leaks and keeps the `weak` advice. `owned_edge_targets`
    /// captures direct and tuple-mediated edges but not `Option`/`Vec`/`Map`/
    /// `Set`-wrapped ones, matching exactly the edges `check_cycles` used to
    /// build the graph — using the same function is what keeps them in step.
    fn cycle_has_base_escape(&self, cycle: &[&str]) -> bool {
        let cycle_set: HashSet<&str> = cycle.iter().copied().collect();
        let leads_into_cycle = |ty: &Type| {
            let mut targets = Vec::new();
            owned_edge_targets(ty, false, &mut targets);
            targets.iter().any(|(t, _)| cycle_set.contains(t.as_str()))
        };
        for &name in cycle {
            let Some(info) = self.typecheck_result.enum_info.get(name) else {
                continue;
            };
            for (_, variant) in &info.variants {
                let recurses = match variant {
                    crate::typechecker::VariantTypeInfo::Tuple(types) => {
                        types.iter().any(&leads_into_cycle)
                    }
                    crate::typechecker::VariantTypeInfo::Struct(fields) => {
                        fields.iter().any(|(_, ty)| leads_into_cycle(ty))
                    }
                    crate::typechecker::VariantTypeInfo::Unit => false,
                };
                if !recurses {
                    return true;
                }
            }
        }
        false
    }

    /// Whether an assignment target reaches its final place **through** a
    /// `shared` handle — `cmd.cell.value = v` where `cell: Cell` and `Cell`
    /// is a `shared struct`.
    ///
    /// Such a write mutates the reference-counted object the handle points
    /// at, not the binding that holds the handle: the binding still names the
    /// same object afterwards, exactly as `let c = rc; c.borrow_mut().x = 1`
    /// does in Rust. So the binding-level `mut` rule (B-2026-07-27-9) does
    /// not apply, and the write is governed instead by design.md § shared
    /// struct's own rule — a `shared struct` field must be declared `mut` to
    /// be assignable, which is checked independently of the binding.
    ///
    /// Walks every proper prefix of the place expression (the chain of
    /// objects under the final field / index / tuple-index access), so a
    /// shared hop anywhere along the path exempts the write, not just the
    /// last one.
    ///
    /// A `mut ref` hop exempts it the same way: `*g.value = v` and
    /// `g.value.count += 1`, with `g` a `let` binding of a `MutexGuard[T]`
    /// whose `value` is a `mut ref T`, write the value the field borrows,
    /// and `g` names the same guard afterwards (B-2026-10-19-23).
    fn place_writes_through_shared(&self, target: &Expr) -> bool {
        let mut cursor = target;
        loop {
            let object = match &cursor.kind {
                ExprKind::FieldAccess { object, .. }
                | ExprKind::Index { object, .. }
                | ExprKind::TupleIndex { object, .. } => object,
                ExprKind::Unary {
                    op: UnaryOp::Deref,
                    operand,
                } if self.expr_is_mut_ref_field(operand) => return true,
                _ => return false,
            };
            // The type of this prefix — if it is a `shared` struct/enum, the
            // access that sits on top of it writes through the handle.
            if self.expr_is_shared_handle(object) || self.expr_is_mut_ref_field(object) {
                return true;
            }
            cursor = object;
        }
    }

    /// Whether `expr` is a field (or tuple field) whose type is a `mut ref`.
    fn expr_is_mut_ref_field(&self, expr: &Expr) -> bool {
        matches!(
            expr.kind,
            ExprKind::FieldAccess { .. } | ExprKind::TupleIndex { .. }
        ) && self
            .typecheck_result
            .expr_type(expr)
            .is_some_and(|t| matches!(t, Type::MutRef(_)))
    }

    /// Whether a method-call receiver is (or is reached through) a `shared`
    /// handle. Companion to [`Self::place_writes_through_shared`] for the
    /// `mut ref self` arm of the B-2026-07-27-9 rule: there the receiver
    /// itself — not just a proper prefix — may be the handle, as in
    /// `let c = cell; c.bump();`.
    pub(crate) fn receiver_is_shared_handle(&self, object: &Expr) -> bool {
        self.expr_is_shared_handle(object) || self.place_writes_through_shared(object)
    }

    /// Whether an expression's type is a reference handle whose *pointee* is
    /// what a write through it mutates.
    ///
    /// Resolves the type from the binding maps for a bare identifier (which
    /// are unaliased and therefore reliable) and from the typechecker's
    /// per-span `expr_types` for projections.
    fn expr_is_shared_handle(&self, expr: &Expr) -> bool {
        if let ExprKind::Identifier(name) = &expr.kind {
            if let Some(n) = self.binding_type_names.get(name) {
                if self.is_shared_type(n) {
                    return true;
                }
            }
            if let Some(t) = self.binding_types.get(name) {
                return self.type_is_shared_handle(t);
            }
        }
        self.typecheck_result
            .expr_type(expr)
            .is_some_and(|t| self.type_is_shared_handle(t))
    }

    /// Whether a `let` binding's own type is a reference handle. Gate for the
    /// B-2026-07-27-9 rule — see [`Self::report_write_to_immutable_binding`].
    fn binding_is_reference_handle(&self, name: &str) -> bool {
        if self
            .binding_type_names
            .get(name)
            .is_some_and(|n| self.is_shared_type(n))
        {
            return true;
        }
        // A `mut Slice[T]` binding (a `split_at_mut` half) is a view too, but
        // only as a binding: `v[0..2].reverse()` still writes `v`
        // (B-2026-10-21-29).
        self.binding_types.get(name).is_some_and(|t| {
            self.type_is_shared_handle(t) || matches!(t, Type::Slice { mutable: true, .. })
        })
    }

    /// The `Type`-level half of [`Self::expr_is_shared_handle`]. Every arm is
    /// a type whose values are references to storage owned elsewhere, so a
    /// write through one leaves the binding itself untouched: `Shared`/`Rc`/
    /// `Arc` are the reference-counted wrappers, `Ref`/`MutRef` the borrow
    /// forms (a `mut ref T` binding is a handle in its own right — do NOT
    /// recurse into the referent, or `let r: mut ref i64` would be judged by
    /// `i64` and lose the exemption), `Pointer` the raw `*mut T` / `*const T`
    /// from `as_mut_ptr()`, and `Weak` the non-owning RC edge. `Named` is
    /// also consulted: shared structs normally carry the dedicated
    /// `Type::Shared` variant, but a `Named` spelling of the same struct must
    /// not be allowed to defeat the exemption.
    ///
    /// The `Named` arm also covers the four **interior-mutability
    /// primitives** — `Atomic` / `Mutex` / `RwLock` / `Arc`, the same set
    /// `effectchecker::modbind_synth::type_is_concurrency_primitive`
    /// recognises, and for the same stated reason: design.md § No `static mut`
    /// names them as *the* supported paths for mutable shared state, so
    /// `let m = Mutex.new(0); lock m { m = m + 1; }` is the sanctioned idiom
    /// and a write to one must not be flagged. Requiring `let mut m` there
    /// would contradict the section that recommends the pattern.
    pub(crate) fn type_is_shared_handle(&self, ty: &Type) -> bool {
        matches!(
            ty,
            Type::Shared(_)
                | Type::Rc(_)
                | Type::Arc(_)
                | Type::Ref(_)
                | Type::MutRef(_)
                | Type::Weak(_)
                | Type::Pointer { .. }
        ) || matches!(
            ty,
            Type::Named { name, .. }
                if self.is_shared_type(name)
                    || matches!(name.as_str(), "Atomic" | "Mutex" | "RwLock" | "Arc")
        )
    }

    /// Look up whether a named struct/enum is declared as `shared`.
    /// Whether a named struct/enum is a counted handle, `shared` or `sync`:
    /// either is a fixed-size pointer, so either breaks a type's size
    /// recursion (a `sync enum Tree { Leaf(i64), Pair(Tree, Tree) }` is a
    /// finite tree, as its `shared` twin is, B-2026-10-25-43).
    fn is_counted_type(&self, name: &str) -> bool {
        let r = &self.typecheck_result;
        r.struct_info
            .get(name)
            .map(|i| i.is_shared || i.is_par)
            .or_else(|| r.enum_info.get(name).map(|i| i.is_shared || i.is_par))
            .unwrap_or(false)
    }

    fn is_shared_type(&self, name: &str) -> bool {
        if let Some(info) = self.typecheck_result.struct_info.get(name) {
            return info.is_shared;
        }
        if let Some(info) = self.typecheck_result.enum_info.get(name) {
            return info.is_shared;
        }
        false
    }

    /// Look up the head type name of a function parameter by walking the
    /// program. `func_name` is the fn_key used in `param_modes` — either a
    /// bare function name or `"TypeName.method"` for impl methods. Returns
    /// the outermost Named type, peeling `ref`/`mut ref`/`weak` wrappers.
    fn param_type_head(&self, func_name: &str, param_name: &str) -> Option<String> {
        let (target_type, fn_name) = match func_name.split_once('.') {
            Some((t, m)) => (Some(t), m),
            None => (None, func_name),
        };
        for item in &self.program.items {
            match item {
                Item::Function(f) if target_type.is_none() && f.name == fn_name => {
                    return f
                        .params
                        .iter()
                        .find(|p| p.name() == Some(param_name))
                        .and_then(|p| type_expr_head(&p.ty));
                }
                Item::ImplBlock(imp) if target_type.is_some() => {
                    let t = match &imp.target_type.kind {
                        TypeKind::Path(p) => p.segments.last().map(|s| s.as_str()),
                        _ => None,
                    };
                    if t != target_type {
                        continue;
                    }
                    for ii in &imp.items {
                        if let ImplItem::Method(m) = ii {
                            if m.name == fn_name {
                                return m
                                    .params
                                    .iter()
                                    .find(|p| p.name() == Some(param_name))
                                    .and_then(|p| type_expr_head(&p.ty));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn find_type_span(&self, type_name: &str) -> Span {
        for item in &self.program.items {
            match item {
                Item::StructDef(s) if s.name == type_name => return s.span,
                Item::EnumDef(e) if e.name == type_name => return e.span,
                _ => {}
            }
        }
        Span {
            line: 0,
            column: 0,
            offset: 0,
            length: 0,
        }
    }

    // ── Per-Item Analysis ───────────────────────────────────────

    fn check_items(&mut self) {
        // Build the use-classifier's whole-program tables once and share
        // them across every function. `check_function` classifies each
        // body twice (the RC-predicate pre-pass and the in-place
        // classification), so rebuilding these per function made the pass
        // O(functions × program) — the super-linear factor measured in the
        // G8 front-end benchmark. See `ClassifierPrelude`.
        let mut prelude = ClassifierPrelude::new(self.program, self.typecheck_result);
        if let Some((key, i, method)) = &self.own_trial_position {
            prelude.set_param_mode(key, *i, *method, OwnershipMode::Own);
        }
        let items: &[Item] = &self.program.items;
        for item in items {
            match item {
                // Skip `#[compiler_builtin]` bodies everywhere — they are
                // never-evaluated placeholders (the real behavior is a
                // codegen/interpreter intercept), so ownership-checking them
                // flags borrow forms the surface language deliberately doesn't
                // support (e.g. `Secret.expose`'s field-borrow placeholder,
                // spliced from the gated `std.secret` module into user code).
                Item::Function(f) if !is_compiler_builtin_fn(f) => {
                    self.check_function(f, None, None, &prelude)
                }
                Item::ImplBlock(imp) => {
                    let type_name = match &imp.target_type.kind {
                        TypeKind::Path(p) => p.segments.last().cloned().unwrap_or_default(),
                        _ => continue,
                    };
                    for item in &imp.items {
                        if let ImplItem::Method(method) = item {
                            if is_compiler_builtin_fn(method) {
                                continue;
                            }
                            self.check_function(method, Some(&type_name), Some(imp), &prelude);
                        }
                    }
                }
                _ => {}
            }
        }
        self.flush_unused_muts();
        self.check_moved_field_refills();
    }

    /// Move the finished function's unwritten `let mut`s into the result,
    /// in source order.
    fn flush_unused_muts(&mut self) {
        let mut done: Vec<MutLet> = self
            .fn_mut_lets
            .drain()
            .map(|(_, m)| m)
            .filter(|m| !m.written)
            .collect();
        done.sort_by_key(|m| m.let_span.offset);
        for m in done {
            self.unused_muts.push(UnusedMut {
                let_span: m.let_span,
                names: m.names,
                source_level: self.fn_unused_mut_level,
            });
        }
    }

    /// B-2026-09-08-3 — run after the whole-program walk, because the
    /// dominance gate it reads (`uam_bindings`) is only complete once every
    /// function's predicate outputs have been populated.
    fn check_moved_field_refills(&mut self) {
        for r in
            crate::moved_field_refill::find_moved_field_refills(self.program, &self.uam_bindings)
        {
            self.errors.push(OwnershipError {
                message: format!(
                    "'{}.{}' was moved out at line {}:{}, and '{}' refills it through \
                     this call — the compiler cannot place the `Drop` bodies correctly",
                    r.binding, r.field, r.move_span.line, r.move_span.column, r.callee
                ),
                span: r.call_span,
                kind: OwnershipErrorKind::MovedFieldRefilledAcrossCall,
                // The three repairs, cheapest first. Reordering the two
                // statements is the one that keeps the program's shape.
                suggestion: Some(format!(
                    "call '{}' BEFORE moving '{}' out, or take a copy instead of moving \
                     (bind through a `ref` so the read is a projection copy), or assign \
                     the field directly (`{}.{} = ...`) rather than through a call",
                    r.callee, r.field, r.binding, r.field
                )),
                replacement: None,
                // The move site, so the diagnostic can point at both ends of
                // the shape the way `UseAfterMove` does.
                consume_span: Some(r.move_span),
            });
        }
    }

    fn check_function(
        &mut self,
        f: &Function,
        impl_type: Option<&str>,
        impl_block: Option<&ImplBlock>,
        prelude: &ClassifierPrelude,
    ) {
        // B-2026-09-02-19 — the `Copy`-bounded generic parameters visible in
        // this body: the enclosing `impl[T: Copy]` block's, then the
        // function's own (an inner `[T]` shadows the outer name, but a
        // shadowing param that drops the bound is rejected upstream, so a
        // plain union is exact here). Function-local, like every other map
        // reset just below.
        self.copy_bounded_type_params.clear();
        if let Some(imp) = impl_block {
            collect_copy_bounded_type_params(
                &imp.generic_params,
                &imp.where_clause,
                &mut self.copy_bounded_type_params,
            );
        }
        collect_copy_bounded_type_params(
            &f.generic_params,
            &f.where_clause,
            &mut self.copy_bounded_type_params,
        );
        let fn_key = if let Some(t) = impl_type {
            format!("{}.{}", t, f.name)
        } else {
            f.name.clone()
        };

        self.current_function = fn_key.clone();
        self.flush_unused_muts();
        self.fn_unused_mut_level =
            crate::lints::attr_level(&f.attributes, "unused_mut").or_else(|| {
                impl_block.and_then(|i| crate::lints::attr_level(&i.attributes, "unused_mut"))
            });
        self.fn_allows_deprecated = matches!(
            crate::lints::attr_level(&f.attributes, "deprecated").or_else(|| {
                impl_block.and_then(|i| crate::lints::attr_level(&i.attributes, "deprecated"))
            }),
            Some(crate::lints::LintLevel::Allow | crate::lints::LintLevel::Expect)
        );
        self.suppress_rc_notes = f.attributes.iter().any(|a| {
            a.is_bare("allow")
                && a.args.iter().any(|arg| {
                    // `#[allow(rc_fallback)]` — positional arg whose value
                    // is the bare identifier `rc_fallback`.
                    if let Some(Expr {
                        kind: ExprKind::Identifier(name),
                        ..
                    }) = &arg.value
                    {
                        name == "rc_fallback"
                    } else {
                        false
                    }
                })
        });
        if self.suppress_rc_notes {
            self.suppressed_rc_fn_keys.insert(fn_key.clone());
        }
        self.binding_type_names.clear();
        self.binding_types.clear();
        // B-2026-07-27-9 — binding names are function-local, so an immutable
        // `let x` in one function must not make `x` unwritable in the next.
        self.immutable_lets.clear();
        self.immutable_lets_undo.clear();
        // Slice 2 — reset per-function active borrow tracking. The
        // result-surfaced `slice_borrow_sources` is NOT cleared (it
        // accumulates across the program); the other maps are function-
        // local because binding names are.
        self.slice_binding_sources.clear();
        self.active_borrows.clear();
        self.binding_scope_depth.clear();
        self.slice_binding_scope_depth.clear();
        self.slice_binding_keys.clear();
        self.loop_da_stack.clear();
        self.current_scope_depth = 0;

        // Initialize value states for parameters
        let mut states: HashMap<String, ValueState> = HashMap::new();
        let mut param_types: HashMap<String, Type> = HashMap::new();

        // Slice 2 — params are scoped to the body block (depth 1, after
        // `check_block` bumps). Register at depth 1 so the
        // drop-of-borrowed trigger lines up correctly when slices into
        // params are bound inside the body.
        let body_depth = self.current_scope_depth + 1;

        for param in &f.params {
            let ty = self.lower_type_for_ownership(&param.ty);
            for name in param.pattern.binding_names() {
                states.insert(name.clone(), ValueState::Live);
                if let Some(tn) = type_name(&ty) {
                    self.binding_type_names.insert(name.clone(), tn);
                }
                self.binding_types.insert(name.clone(), ty.clone());
                param_types.insert(name.clone(), ty.clone());
                self.binding_scope_depth.insert(name, body_depth);
            }
        }

        if f.self_param.is_some() {
            states.insert("self".to_string(), ValueState::Live);
            if let Some(t) = impl_type {
                self.binding_type_names
                    .insert("self".to_string(), t.to_string());
            }
        }

        // Track parameter usage for mode inference
        let outer_usage_sites = std::mem::take(&mut self.usage_sites);
        let mut param_usage: HashMap<String, ParamUsage> = HashMap::new();
        for param in &f.params {
            for name in param.pattern.binding_names() {
                param_usage.insert(name, ParamUsage::Unused);
            }
        }
        // D5 migration: a bare `self` is tracked like a parameter, so a body
        // that moves it is seen.
        if self.d5.is_some() && matches!(f.self_param, Some(SelfParam::Owned)) && !f.self_is_own {
            param_usage.insert("self".to_string(), ParamUsage::Unused);
        }

        // Round 12.16 + 12.21: predicate pre-pass populates
        // `rc_values` AND emits `UseAfterMove` errors for this
        // function before the linear forward state machine walks
        // the body. The flavor labeling (12.14) maps each RC
        // witness's `consume_origin` onto an `RcTrigger`; UAM
        // witnesses (12.15) drive direct error emission. With both
        // wirings, the legacy `handle_moved_use` short-circuits in
        // every kind variant — RC arms via `already_rc=true`
        // (round 12.16/17) and the `Direct` arm via the predicate's
        // own emission (this round). The state machine still walks
        // the body for state tracking (parent-state propagation,
        // branch merging, K2 closure-capture retag); per round 12.38
        // once-callable detection migrated entirely into the predicate
        // pipeline (`UseClassifier`'s `once_callable_closures` set,
        // populated at let-RHS-is-closure sites with a captured-owned
        // signal — see round 12.20).
        let errors_before = self.errors.len();
        self.fn_non_move_sources.clear();
        let classification = self.populate_predicate_outputs(f, &fn_key, prelude);

        // Phase-7-codegen.md line 45 — compute the use-classifier's
        // `Classification` once per function and stash it on `self`
        // so `check_expr_consuming`'s `Closure` arm can decide each
        // capture's mode from the classifier's per-closure-body
        // consume map instead of the legacy state-machine's post-
        // walk `ValueState::Moved` table. The classification is
        // cleared at function-exit so it doesn't leak to peer
        // functions.
        // The classification comes from the predicate pre-pass
        // above, which classified this same body.
        self.core_non_move_sources
            .extend(classification.core_borrowed_spans.iter().copied());
        self.fn_non_move_sources
            .extend(classification.core_borrowed_spans.iter().copied());
        if core_rules() {
            let mut found = index_let::IndexLets::new(
                f,
                &mut self.core_read_only_index_lets,
                &mut self.core_written_index_lets,
                &mut self.core_only_read_index_lets,
                &mut self.core_read_only_index_elements,
            );
            index_let::index_lets(&f.body, &classification, &mut found);
        }
        // v2 core §5.4: a function that returns a reference returns a borrow
        // of the place its result names, so an element there is lent, not
        // moved out of its collection (B-2026-10-19-37).
        let mut lent = if core_rules() {
            ref_return::core_returned_places(f)
        } else {
            HashSet::new()
        };
        // design.md § returning a reference: "The `ref` is written". A
        // non-`Copy` place returned bare into a `ref` slot moves out of a
        // borrowed place; reported once, with the `ref` to write, and not
        // also as a move out of its collection (B-2026-10-22-28).
        if core_rules() {
            for bare in ref_return::core_bare_ref_returns(f) {
                let key = SpanKey::from_span(&bare.span);
                let copy = match self.typecheck_result.expr_types.get(&key) {
                    Some(Type::Ref(t) | Type::MutRef(t)) => self.is_copy_type(t),
                    Some(t) => self.is_copy_type(t),
                    None => true,
                };
                if !copy {
                    lent.insert(key);
                    self.core_bare_ref_returns.push(bare);
                }
            }
        }
        // An element move at a span copies of one default body share is kept
        // back until this copy's own non-moves are known (B-2026-10-28-12).
        let (copy_index_moves, index_moves): (Vec<Span>, Vec<Span>) = classification
            .core_index_moves
            .iter()
            .filter(|s| !lent.contains(&SpanKey::from_span(s)))
            .partition(|s| {
                self.typecheck_result
                    .default_copy_spans
                    .contains(&SpanKey::from_span(s))
            });
        self.core_index_moves.extend(index_moves);
        self.core_borrow_moves
            .extend(classification.core_borrow_moves.iter().copied());
        // A capture rooted at a parameter that borrows only because it is
        // bare is fixed by taking that parameter `own` (B-2026-11-16-188).
        let implied = if classification.core_escaping_borrow_captures.is_empty() {
            Default::default()
        } else {
            crate::d5_params::implied_borrows(f)
        };
        self.core_escaping_borrow_captures.extend(
            classification
                .core_escaping_borrow_captures
                .iter()
                .map(|(span, place)| {
                    let root = place.split('.').next().unwrap_or(place);
                    (*span, place.clone(), implied.get(root).copied())
                }),
        );
        self.core_projection_consumes.extend(
            classification
                .core_projection_consumes
                .iter()
                .map(|(k, v)| (*k, v.clone())),
        );
        self.core_pattern_part_roots
            .extend(classification.core_pattern_part_roots.iter().copied());
        self.current_classification = Some(classification);

        // Walk the body
        self.check_block(&f.body, &mut states, &param_types, &mut param_usage);

        self.current_classification = None;

        // Round 12.35–12.39 — Closure ownership Step 7: detect ref-
        // captured values that escape their borrow's lifetime. A
        // closure with `ref` / `mut ref` capture of a binding owned by
        // the current function (parameter or local let, type not
        // itself a borrow) is rejected when the closure value escapes
        // via (a) return — direct, let-bound rebind, or implicit
        // tail-expression form (round 12.35); (b) embedded in a
        // composite literal that's returned (round 12.36); (c)
        // let-bound carrier then returned (round 12.37); or (d)
        // passed as a fn-arg to an Own-mode parameter slot (round
        // 12.39, conservative-fire — the slot may or may not actually
        // store the closure beyond the call, but without inter-
        // procedural analysis we cannot tell). Sub-case (d) is
        // suppressed by `#[allow(ref_capture_escape)]` on the
        // enclosing function. Per design.md § Closures Rule 2 sub-
        // case (iv). Emits E0508 at the closure expression with a
        // three-fix message.
        let escaping_own_params = self.check_closure_ref_capture_escapes(f);
        // After the escape check, which tells the D5 migration what the
        // function's escaping closures take.
        self.d5_record(f, &fn_key, &param_types, &param_usage);

        // Source-pinning for borrow returns (`-> ref T`): every returned
        // borrow must trace to a `ref` parameter, or it would dangle.
        // design.md § Feature 4 Part 3; B-2026-06-07-5. Emits E0509.
        self.check_ref_return_source_pinning(f);
        // §5.4's receiver rule over every view-typed result and argument.
        self.check_receiver_rule_views(f);

        // `frozen` parameter escape (B-2026-08-01-33 mechanism 3, stage 1):
        // a non-counting handle must not outlive the call. Runs before the
        // mode does anything — admission and RC suppression are wired only
        // once this holds. Emits E0511. Early-outs on any function without a
        // `frozen` parameter, which is every function in every program today.
        self.check_frozen_param_escape(f, impl_type);

        // Freeze-site validity (same entry, stage 1): may this type be frozen
        // at all? Runs alongside the escape check because the two answer
        // different halves of one rule — "can the handle get out" and "was
        // there anything to freeze". Emits E0512.
        self.check_frozen_freeze_site(f, impl_type);

        // Infer parameter modes
        let mut modes: Vec<(String, OwnershipMode)> = Vec::new();
        let mut declared: Vec<(String, OwnershipMode)> = Vec::new();
        for param in &f.params {
            let declared_mode = match &param.ty.kind {
                _ if param.is_own => OwnershipMode::Own,
                TypeKind::MutRef(_) | TypeKind::MutSlice(_) => OwnershipMode::MutRef,
                TypeKind::Ref(_) => OwnershipMode::Ref,
                _ if crate::d5_params::on() => OwnershipMode::Ref,
                _ => OwnershipMode::Own,
            };
            for name in param.pattern.binding_names() {
                declared.push((name.clone(), declared_mode.clone()));
                // Slice 2 (B-2026-06-22-2): a param whose read-only heap capture
                // was PROMOTED to an `Own` move-into-a-returned-closure's-env is
                // forced `Own` here, OVERRIDING the `param_usage`-driven inference
                // (which saw only a `Read` and would pick `Ref`). Must run AFTER
                // the normal inference because `check_closure_ref_capture_escapes`
                // runs before `param_modes` is built, so an in-place patch there
                // would be overwritten by this insert. `Own` makes the caller
                // pass by-move and relinquish, so it does not double-free the
                // buffer the env now owns.
                let mode = if escaping_own_params.contains(&name) {
                    OwnershipMode::Own
                } else {
                    let usage = param_usage
                        .get(&name)
                        .cloned()
                        .unwrap_or(ParamUsage::Unused);
                    match usage {
                        ParamUsage::Unused | ParamUsage::Read => OwnershipMode::Ref,
                        ParamUsage::Mutated => OwnershipMode::MutRef,
                        ParamUsage::Consumed => OwnershipMode::Own,
                    }
                };
                modes.push((name, mode));
            }
        }
        let sites = std::mem::replace(&mut self.usage_sites, outer_usage_sites);
        let derivation = modes
            .iter()
            .map(|(name, mode)| {
                let site = |want: ParamUsage| {
                    sites
                        .iter()
                        .find(|(n, u, _)| n == name && *u == want)
                        .map(|(_, _, span)| span.line)
                };
                // `karac query ownership` reports the DECLARED mode
                // (B-2026-10-30-35), so where the body alone would infer
                // another, the reason says both (B-2026-11-25-58).
                let declared_mode = declared
                    .iter()
                    .find(|(n, _)| n == name)
                    .map(|(_, m)| m)
                    .filter(|d| *d != mode);
                if let (Some(d), false) = (declared_mode, escaping_own_params.contains(name)) {
                    let (line, body) = match mode {
                        OwnershipMode::Own => (
                            site(ParamUsage::Consumed).unwrap_or(f.span.line),
                            format!(
                                "the body moves `{name}` here, which alone would make it `own`"
                            ),
                        ),
                        OwnershipMode::MutRef => (
                            site(ParamUsage::Mutated).unwrap_or(f.span.line),
                            format!(
                                "the body writes `{name}` here, which alone would need `mut ref`"
                            ),
                        ),
                        OwnershipMode::Ref => (
                            f.span.line,
                            format!(
                                "the body never moves or writes `{name}`, so a borrow would do"
                            ),
                        ),
                    };
                    return (
                        name.clone(),
                        line,
                        format!("{body}; it is declared `{d}`, which is how a caller passes it"),
                    );
                }
                let (line, reason) = if escaping_own_params.contains(name) {
                    (
                        f.span.line,
                        format!("`{name}` is captured by a closure that escapes, which takes it"),
                    )
                } else {
                    match mode {
                        OwnershipMode::Own => (
                            site(ParamUsage::Consumed).unwrap_or(f.span.line),
                            format!("`{name}` is moved here, so the body takes it"),
                        ),
                        OwnershipMode::MutRef => (
                            site(ParamUsage::Mutated).unwrap_or(f.span.line),
                            format!("`{name}` is written here, so the body needs `mut ref`"),
                        ),
                        _ => match param_usage.get(name) {
                            Some(ParamUsage::Unused) | None => {
                                (f.span.line, format!("`{name}` is not used"))
                            }
                            _ => (
                                f.span.line,
                                format!("the body never moves `{name}`, so a borrow will do"),
                            ),
                        },
                    }
                };
                (name.clone(), line, reason)
            })
            .collect();
        self.param_mode_derivation
            .insert(fn_key.clone(), derivation);
        self.drop_copy_non_move_errors(f, &fn_key, errors_before, copy_index_moves);
        self.declared_param_modes.insert(fn_key.clone(), declared);
        self.param_modes.insert(fn_key, modes);
    }

    /// v2 core: in a copy of a trait default body, a use after a move whose
    /// consume site is not a move in THIS copy is dropped here, against the
    /// copy's own entries. The strict pipeline's program-wide filter skips
    /// those spans, since another copy may borrow where this one moves
    /// (B-2026-10-28-11).
    ///
    /// Its element moves at such spans (`copy_index_moves`) are kept the same
    /// way: one copy's `String` `+` borrows `v[1]` where another's `Add`
    /// moves it (B-2026-10-28-12).
    fn drop_copy_non_move_errors(
        &mut self,
        f: &Function,
        fn_key: &str,
        errors_before: usize,
        copy_index_moves: Vec<Span>,
    ) {
        let copies = &self.typecheck_result.default_copy_spans;
        if copies.is_empty() {
            return;
        }
        let mut own: HashSet<SpanKey> = self
            .fn_non_move_sources
            .iter()
            .filter(|k| copies.contains(k))
            .copied()
            .collect();
        let ref_copies = &self.typecheck_result.core_ref_copy_nodes;
        crate::span_visitor::for_each_expr_in_block(&f.body, &mut |e| {
            let key = SpanKey::from_span(&e.span);
            if copies.contains(&key) && ref_copies.contains(&e.id) {
                own.insert(key);
            }
        });
        self.core_copy_index_moves.extend(
            copy_index_moves
                .into_iter()
                .filter(|s| !own.contains(&SpanKey::from_span(s))),
        );
        if !core_rules() {
            return;
        }
        let mut i = errors_before;
        while i < self.errors.len() {
            let e = &self.errors[i];
            let drop = e.kind == OwnershipErrorKind::UseAfterMove
                && e.consume_span
                    .is_some_and(|c| own.contains(&SpanKey::from_span(&c)));
            if drop {
                self.errors.remove(i);
            } else {
                i += 1;
            }
        }
        if !own.is_empty() {
            self.core_copy_non_moves.insert(fn_key.to_string(), own);
        }
    }

    /// Run both predicate passes over the function body in a single
    /// CFG/dominator construction. Round 12.16 populates `rc_values`
    /// from the formal RC predicate (`rc_candidates`); round 12.21
    /// emits `UseAfterMove` errors from `direct_uam_candidates`. With
    /// both passes wired, the legacy `handle_moved_use` short-
    /// circuits in every kind variant — RC arms via `already_rc=true`
    /// and the `Direct` arm via the predicate's own emission — so the
    /// linear forward state machine no longer drives diagnostic
    /// output for these shapes.
    fn populate_predicate_outputs(
        &mut self,
        f: &Function,
        fn_key: &str,
        prelude: &ClassifierPrelude,
    ) -> crate::cfg::Classification {
        let (cfg, dom, rc_witnesses, classification) =
            run_predicate_classified(prelude, self.typecheck_result, f);
        self.map_assign_keys
            .extend(cfg.index_assigns.iter().map(|(k, (value, stmt, hoisted))| {
                (
                    *k,
                    MapAssignKey {
                        value: *value,
                        stmt: *stmt,
                        hoisted: hoisted.clone(),
                    },
                )
            }));
        for (binding, w) in rc_witnesses {
            let trigger = match w.consume_origin {
                ConsumeOrigin::Direct => RcTrigger::DirectReuseAfterConsume,
                ConsumeOrigin::ClosureCapture => RcTrigger::ClosureCaptureWithOuterUse,
                ConsumeOrigin::ContainerStore => RcTrigger::ContainerStoreWithSubsequentUse,
            };
            // Strip the CFG builder's internal rename suffix (`@armN` / `@cuN`)
            // before the name reaches `rc_values` — codegen looks up RC-boxing
            // decisions by the *original* binding name, and `binding_type_names`
            // is keyed by it too, so this is correctness, not just display.
            // GPU-SLIP-4b: a `GpuBuffer[S]` is a non-shareable device handle
            // (move-only; codegen frees it explicitly on drop / reassignment) —
            // it cannot be Rc-wrapped, so an RC fallback on it is a false
            // positive. The resident sim loop `grid = gpu.dispatch(step, grid)`
            // reassigns a `GpuBuffer` each iteration, which is correct linear
            // ownership handled by `compile_gpu_buffer_assign`; skip it so the
            // (misleading) `perf[rc-fallback]` note never enters `rc_values`.
            // `binding_type_names` is params-only and locals are not recorded
            // until the body walk (which runs *after* this pass), so classify by
            // the typechecker's per-span types at the RC witness's use sites.
            let is_gpu_buffer = [&w.other_use_span, &w.consume_span].iter().any(|sp| {
                matches!(
                    self.typecheck_result
                        .expr_types
                        .get(&SpanKey::from_span(sp)),
                    Some(Type::Named { name, .. }) if name == "GpuBuffer"
                )
            });
            if is_gpu_buffer {
                continue;
            }
            if trigger == RcTrigger::DirectReuseAfterConsume {
                if let Some(f) = crate::rc_predicate::live_closure_over_consume(&cfg, &dom, &w) {
                    self.core_live_closure_moves.insert(
                        SpanKey::from_span(&w.consume_span),
                        demangle_binding(&f).to_string(),
                    );
                } else if crate::rc_predicate::unnamed_closure_over_consume(&cfg, &w) {
                    // No `let` names it: an empty name (B-2026-11-20-7).
                    self.core_live_closure_moves
                        .insert(SpanKey::from_span(&w.consume_span), String::new());
                }
            }
            let binding = demangle_binding(&binding).to_string();
            let type_name = self.binding_type_names.get(&binding).cloned();
            let entry = RcEntry {
                binding: binding.clone(),
                trigger,
                consume_span: w.consume_span,
                other_use_span: w.other_use_span,
                type_name,
            };
            // B-2026-08-24-22 — DETERMINISTIC witness selection on a name
            // collision. `rc_witnesses` is a `HashMap` keyed by the CFG
            // builder's *mangled* name, so two distinct bindings in one
            // function that demangle to the same spelling (`ename@arm1` /
            // `ename@arm2` — different scopes, same name) land on the same key
            // here. An unconditional `.insert` is last-write-wins over a
            // per-process hash order, so WHICH witness survived flipped run to
            // run: measured 11/9 over 20 runs of ONE binary on
            // runtime/stdlib/protobuf.kara, where the `perf[rc-fallback]` note
            // cited `consume at 1630:59` in some runs and `1750:57` in others.
            // Keep the earliest witness in source order instead — the same
            // one-witness-per-binding rule the UAM arm below already applies,
            // and the same ordering key `emit_rc_fallback_notes` sorts on.
            //
            // Codegen is NOT affected either way, so this is a diagnostics fix
            // rather than a miscompile one: `load_rc_fallback` consumes only
            // `rc_map.keys()` (the binding NAMES) and the key set is identical
            // whichever entry wins. Verified, not assumed — 20 builds of a
            // program exhibiting the flip produced one byte-identical binary
            // while the note variant moved 12/8 across the same runs.
            let slot = self.rc_values.entry(fn_key.to_string()).or_default();
            let order = |e: &RcEntry| (e.other_use_span.offset, e.consume_span.offset);
            let replace = match slot.get(&binding) {
                Some(prev) => order(&entry) < order(prev),
                None => true,
            };
            if replace {
                slot.insert(binding, entry);
            }
        }
        // Round 12.21: emit UseAfterMove errors directly from the
        // predicate's UAM witnesses. One error per binding (the
        // first witness in source order). Bindings already routed
        // through `rc_values` are mutually exclusive with UAM
        // witnesses by predicate construction (RC fires only for
        // dominance-incomparable C, U; UAM fires only for
        // dominance-comparable C, U), so no de-duplication needed.
        // B-2026-08-16-7 — collect EVERY reused consume for the defensive
        // copy, before the per-binding dedup below narrows to the first
        // witness for the diagnostic. The two serve different masters: a
        // human wants one warning per binding; codegen must copy at every
        // move whose source is read again, or the moves after the first run
        // their source-zeroing suppression uncopied.
        let sites = crate::rc_predicate::collect_use_sites(&cfg);
        for sp in crate::rc_predicate::direct_uam_all_consume_sites_from_sites(&sites, &cfg, &dom) {
            self.all_uam_consume_sites.insert((sp.offset, sp.length));
        }
        // B-2026-08-24-22 (second half) — SORT before emitting. The witnesses
        // come back in a `HashMap`, and pushing them into `self.errors` in
        // iteration order put the `warning[ownership]` block in per-process
        // hash order: the SET was stable but the SEQUENCE differed on every
        // run (measured 15 distinct orderings over 15 runs of one binary on
        // runtime/stdlib/protobuf.kara, and 204 differing lines across two
        // sweeps of a 1232-file corpus by one binary against itself). That
        // reaches `karac check --output=json`, which the Mend loop diffs, so
        // any expected-output test over an affected program is latently flaky.
        //
        // Same key as the RC arm above and as `emit_rc_fallback_notes`: the
        // reported span first (`other_use_span` is what the warning points
        // at), then the consume site, then the binding name as a total-order
        // tie-break. This is the ordering the "first witness in source order"
        // sentence above always intended; nothing was sorting it.
        // The strict commands report every reused move, not just the first
        // per binding, so one `karac fix` pass clones them all.
        let mut uam_witnesses: Vec<_> = if core_rules() {
            crate::rc_predicate::direct_uam_all_witnesses_from_sites(&sites, &cfg, &dom)
        } else {
            crate::rc_predicate::direct_uam_candidates_from_sites(&sites, &cfg, &dom)
                .into_iter()
                .collect()
        };
        uam_witnesses.sort_by(|(ab, aw), (bb, bw)| {
            aw.other_use_span
                .offset
                .cmp(&bw.other_use_span.offset)
                .then_with(|| aw.consume_span.offset.cmp(&bw.consume_span.offset))
                .then_with(|| ab.cmp(bb))
        });
        // Every move site, for naming a `par` branch's access (B-2026-11-15-128).
        let moves: Vec<(usize, usize)> = sites
            .values()
            .flatten()
            .filter(|(_, _, u)| matches!(u.kind, crate::cfg::UseKind::Consume))
            .map(|(_, _, u)| (u.span.offset, u.span.length))
            .collect();
        drop(sites);
        for (binding, w) in uam_witnesses {
            if let Some(place) =
                crate::cfg::witness_consume_place(&cfg, &binding, w.consume_span, w.other_use_span)
                    .filter(|p| !p.is_empty())
            {
                self.core_witness_parts.insert(
                    (
                        SpanKey::from_span(&w.consume_span),
                        SpanKey::from_span(&w.other_use_span),
                    ),
                    place,
                );
            }
            // Strip the internal rename suffix for the user-facing message
            // (a within-arm sequential consume+use is dominance-comparable and
            // surfaces here; the arm rename must not leak into the diagnostic).
            let binding = demangle_binding(&binding);
            // B-2026-09-08-3 — the dominance half of the moved-field-refill
            // predicate. Recorded for EVERY witness, before the advisory
            // diagnostic below, because that check runs after the whole program
            // walk and needs the set complete.
            self.uam_bindings
                .insert((fn_key.to_string(), binding.to_string()));
            // Machine-applicable fix (B-2026-07-19-3): when the moved value has a
            // `.clone()` method, insert it at the CONSUME site so the moved-away
            // value is a fresh copy and the original stays live for the later use
            // — `f(a); f(a)` becomes `f(a.clone()); f(a)`. This is exactly what
            // codegen already does implicitly (the reuse is defensive-copied,
            // which is why `karac build`/`run` treat this diagnostic as advisory
            // and compile it), so the edit makes the source say what the compiler
            // does and lets `karac fix` repair it in the Mend loop. Only emit the
            // auto-fix for a type that DEFINITELY has `.clone()` — the built-in
            // heap collections (`String`/`Vec`/`Map`/`Set`) and RC types
            // (`shared struct`/`enum`, `Rc`/`Arc`). A plain move-only `struct`
            // has NO `.clone()`, so a blind insertion there produces `no method
            // 'clone'` (the migration-test regression that first caught this);
            // for those the suggestion still steers toward `ref`/clone/restructure
            // but there is no auto-fix. Multi-use chains (`f(a); g(a); h(a)`)
            // surface one witness at a time, so an iterated `fix` resolves each
            // pair.
            if let Some(e) = self.map_assign_key_error(binding, w.consume_span, w.other_use_span) {
                self.errors.push(e);
                continue;
            }
            // A move in one `par` branch and a use in another is no use
            // after a move: the branches may run at once (core semantics
            // §11.2), so it is the branch conflict MIR's effect pass names
            // when the use comes first, said the same way in either order
            // (B-2026-11-15-128).
            if let Some((at, (i, first), (j, second))) =
                par_branches_of(&f.body, &w.consume_span, &w.other_use_span)
            {
                let use_moves = moves.contains(&(w.other_use_span.offset, w.other_use_span.length));
                let access = |consume: bool| {
                    let verb = if consume || use_moves {
                        "moves"
                    } else {
                        "reads"
                    };
                    crate::mir::effects::Said::Place(verb, binding.to_string())
                };
                let count = par_branch_count(&f.body, &at);
                self.errors.push(OwnershipError {
                    message: format!(
                        "{} (core semantics §11.2: branches may run at once, so none may write, \
                         move, mutably borrow or drop a place another uses, or write a resource \
                         another uses)",
                        crate::mir::effects::par_conflict_sentence(
                            i,
                            j,
                            count,
                            &access(first),
                            &access(second)
                        )
                    ),
                    span: at,
                    kind: OwnershipErrorKind::ParBranchConflict,
                    suggestion: None,
                    replacement: None,
                    consume_span: Some(w.consume_span),
                });
                continue;
            }
            let supports_clone = self.moved_type_supports_clone(&w.consume_span);
            // v2 core: a local type that could be `Copy` is fixed by saying so.
            let derive_copy = if supports_clone {
                None
            } else {
                self.derive_copy_fix(&w.consume_span)
            };
            let hoist = hoist_later_read(
                &f.body,
                binding,
                &w.consume_span,
                &w.other_use_span,
                self.typecheck_result,
            );
            let hoisted = hoist.is_some();
            // A list literal that never changes length copies as Rust's
            // array does once it is one (B-2026-11-20-86).
            let fixed_array = if hoisted || !supports_clone {
                None
            } else {
                fixed_array_fix::fixed_array_annotation(&f.body, binding, self.typecheck_result)
            };
            let replacement = if let Some(edit) = hoist {
                Some(Box::new(edit))
            } else if let Some((edit, _)) = &fixed_array {
                Some(Box::new(edit.clone()))
            } else if supports_clone {
                Some(Box::new(crate::resolver::TextEdit {
                    offset: w.consume_span.offset + w.consume_span.length,
                    length: 0,
                    replacement: ".clone()".to_string(),
                }))
            } else {
                derive_copy.map(|(_, edit)| Box::new(edit.clone()))
            };
            // v2 core §9.6: calling an `OnceFn` moves it.
            let once_call = self
                .typecheck_result
                .core_once_calls
                .contains(&SpanKey::from_span(&w.consume_span));
            // design.md §7 Diagnostics: name the capture that makes the
            // closure `OnceFn` (B-2026-11-04-67).
            let once_why = if once_call {
                once_closure_of(&f.body, binding, &w.consume_span)
                    .and_then(|k| self.typecheck_result.once_closure_reasons.get(&k))
                    .map(|(cap, at)| {
                        format!(
                            "; it is an OnceFn because its body moves captured `{cap}` out at \
                             line {}:{}",
                            at.line, at.column
                        )
                    })
                    .unwrap_or_default()
            } else {
                String::new()
            };
            // `eat(p); p.a = v`: nothing reads `p`, so a copy of it is
            // off target (B-2026-11-13-23).
            let part_assign = !once_call && assigns_into_part(&f.body, &w.other_use_span);
            let replacement = if part_assign { None } else { replacement };
            let fn_value = !once_call
                && matches!(
                    self.typecheck_result
                        .expr_types
                        .get(&SpanKey::from_span(&w.consume_span)),
                    Some(Type::Function { .. })
                );
            self.errors.push(OwnershipError {
                message: if once_call {
                    format!(
                        "{binding} moved by the first call at line {}:{} (an OnceFn is \
                         called once, §9.6){once_why}",
                        w.consume_span.line, w.consume_span.column
                    )
                } else {
                    format!(
                        "value '{}' moved here, used again here (moved at line {}:{})",
                        binding, w.consume_span.line, w.consume_span.column
                    )
                },
                span: w.other_use_span,
                kind: OwnershipErrorKind::UseAfterMove,
                // Only advise `.clone()` for a type that HAS one. This sentence
                // used to recommend it unconditionally while `supports_clone`
                // gated just the machine-applicable `replacement`, so for an
                // `Option`/`Result` or any user type — none of which have a
                // callable `clone` (B-2026-07-29-31) — the advice produced code
                // that does not typecheck. That matters more than a cosmetic
                // wording nit: the Mend loop is an LLM reading this sentence and
                // acting on it, so a confident wrong steer is worse than no
                // suggestion. Both gaps filed off this fix's own session were
                // walked into exactly this way.
                suggestion: Some(if once_call {
                    format!(
                        "call `{binding}` once, or have its body clone what it moves out so \
                         it is an `Fn` (design.md §7 Function types and kinds)"
                    )
                } else if hoisted {
                    format!(
                        "the arguments are evaluated left to right, so read '{binding}' in a \
                         `let` before the call and move it after, with no copy"
                    )
                } else if part_assign {
                    format!(
                        "'{binding}' was moved as a whole, and a wholly moved value is \
                         initialized again only as a whole (core semantics §3.4): assign all of \
                         it (`{binding} = ...`), or move out only the fields the callee needs"
                    )
                } else if fn_value {
                    format!(
                        "a function value is move-only (design.md § Escaping function \
                         values): borrow it (`ref {binding}`) instead of moving it, or wrap it \
                         in a `shared` type to give it many holders"
                    )
                } else if self
                    .typecheck_result
                    .distinct_raw_receivers
                    .contains(&SpanKey::from_span(&w.consume_span))
                {
                    raw_move_advice(binding, supports_clone)
                } else if let Some((_, shown)) = &fixed_array {
                    format!(
                        "'{binding}' is a list literal that never changes length, so declare \
                         it a fixed array, `{binding}: {shown}`, which copies whole as Rust's \
                         array does with no allocation; or clone it at the move site \
                         (`{binding}.clone()`)"
                    )
                } else if supports_clone {
                    format!(
                        "clone '{}' at the move site (`{}.clone()`), drop `own` from the \
                         callee parameter if it only reads, or restructure to avoid reuse",
                        binding, binding
                    )
                } else if let Some((ty, edit)) = derive_copy {
                    let first = self
                        .typecheck_result
                        .copy_derive_first_steps
                        .contains(&SpanKey::from_span(&w.consume_span));
                    let advice = crate::ownership::derive_advice(ty, edit, binding, first);
                    format!(
                        "{advice}, drop `own` from the callee parameter if it only reads, or \
                         restructure to avoid reuse"
                    )
                } else {
                    format!(
                        "drop `own` from the callee parameter if it only reads, or \
                         restructure to avoid reuse ('{}' has no `.clone()`: its type, \
                         or a part of it, does not implement `Clone`)",
                        binding
                    )
                }),
                replacement,
                consume_span: Some(w.consume_span),
            });
        }
        classification
    }

    /// Whether the value at `span` has a `.clone()` method — the gate for BOTH
    /// halves of the UAM diagnostic: the machine-applicable auto-fix
    /// (B-2026-07-19-3) and the hint sentence that names `.clone()` as a repair
    /// (B-2026-07-29-36 bound the two together).
    ///
    /// The answer is `typecheck_result.clonable_expr_spans`, precomputed by the
    /// typechecker from `clone_receiver_self_type` — the same predicate method
    /// RESOLUTION consults — so the hint and the compiler cannot disagree.
    ///
    /// B-2026-09-03-26: this used to keep its own `CLONE_COLLECTIONS` list, and
    /// that list was a fossil. It denied `.clone()` on `Option`, `Result`,
    /// `SortedSet`, `SortedMap`, every `#[derive(Clone)]` type and every
    /// `T: Clone`-bounded generic — all of which have a working, deep-copying
    /// `.clone()` — so the hint named the one repair that works and asserted it
    /// did not exist, while `karac fix` withheld a valid edit. Its own doc
    /// comment cited B-2026-07-29-31 as authority for `Option` having no clone;
    /// that row's FIX is what gave `Option` one. A local list cannot help
    /// drifting from a predicate that keeps growing arms, so there is no longer
    /// a local list — the "one list means the two can no longer drift apart"
    /// rule `impl_head_keeps_type_args` states.
    ///
    /// A span with no entry answers `false`: no auto-fix, never a wrong one.
    /// The group whose task took `binding` by move at `span`, because the
    /// place drops before the group (v2 core §9.1, §9.5), and whether that
    /// group is a parameter.
    fn task_moved_group(&self, span: &Span, binding: &str) -> Option<(String, bool, bool)> {
        self.typecheck_result
            .core_task_moved_captures
            .iter()
            .filter(|(k, _)| k.0 <= span.offset && span.offset < k.0 + k.1)
            .find_map(|(_, v)| {
                v.iter()
                    .find(|(n, ..)| n == binding)
                    .map(|(_, g, p, h)| (g.clone(), *p, *h))
            })
    }

    /// Whether `span` lies inside an escaping closure (v2 core §9.3).
    fn in_escaping_closure(&self, span: &Span) -> bool {
        self.typecheck_result
            .core_escaping_closures
            .iter()
            .any(|k| k.0 <= span.offset && span.offset < k.0 + k.1)
    }

    /// v2 core (strict commands): the `#[derive(Copy)]` edit, with the type's
    /// name, for a moved value at `span` whose local type could be `Copy`
    /// (see `TypeCheckResult::copy_derivable_expr_spans`).
    fn derive_copy_fix(&self, span: &Span) -> Option<&(String, crate::resolver::TextEdit)> {
        if !core_rules() {
            return None;
        }
        self.typecheck_result
            .copy_derivable_expr_spans
            .get(&SpanKey::from_span(span))
    }

    fn moved_type_supports_clone(&self, span: &Span) -> bool {
        self.typecheck_result
            .clonable_expr_spans
            .contains(&SpanKey::from_span(span))
    }

    fn lower_type_for_ownership(&self, ty: &TypeExpr) -> Type {
        // Simple type lowering for ownership — just need to know if it's copy
        match &ty.kind {
            TypeKind::Path(path) if path.segments.len() == 1 => {
                let name = &path.segments[0];
                match name.as_str() {
                    "i8" => Type::Int(IntSize::I8),
                    "i16" => Type::Int(IntSize::I16),
                    "i32" => Type::Int(IntSize::I32),
                    "i64" => Type::Int(IntSize::I64),
                    "u8" => Type::UInt(UIntSize::U8),
                    "u16" => Type::UInt(UIntSize::U16),
                    "u32" => Type::UInt(UIntSize::U32),
                    "u64" => Type::UInt(UIntSize::U64),
                    "usize" => Type::UInt(UIntSize::Usize),
                    "isize" => Type::Int(IntSize::Isize),
                    "f16" => Type::Float(FloatSize::F16),
                    "bf16" => Type::Float(FloatSize::BF16),
                    "f32" => Type::Float(FloatSize::F32),
                    "f64" => Type::Float(FloatSize::F64),
                    "bool" => Type::Bool,
                    "char" => Type::Char,
                    // The D5 migration keeps the arguments: `Option[R]` is
                    // `Copy` only when `R` is, and with none written it read
                    // as `Copy`, so a returned `Option[R]` parameter was never
                    // a move. The legacy checker keeps its reading.
                    // A `shared` struct is a counted handle, `Copy` like the
                    // checker's own `Type::Shared` (core semantics §6.1).
                    _ if self.d5.is_some()
                        && self
                            .typecheck_result
                            .struct_info
                            .get(name.as_str())
                            .is_some_and(|i| i.is_shared) =>
                    {
                        Type::Shared(name.clone())
                    }
                    _ if self.d5.is_some() => Type::Named {
                        name: name.clone(),
                        args: path
                            .generic_args
                            .iter()
                            .flatten()
                            .filter_map(|a| match a {
                                crate::ast::GenericArg::Type(t) => {
                                    Some(self.lower_type_for_ownership(t))
                                }
                                _ => None,
                            })
                            .collect(),
                    },
                    _ => Type::Named {
                        name: name.clone(),
                        args: Vec::new(),
                    },
                }
            }
            TypeKind::Tuple(elems) if self.d5.is_some() => Type::Tuple(
                elems
                    .iter()
                    .map(|t| self.lower_type_for_ownership(t))
                    .collect(),
            ),
            TypeKind::Unit => Type::Unit,
            TypeKind::Ref(inner) => Type::Ref(Box::new(self.lower_type_for_ownership(inner))),
            TypeKind::MutRef(inner) => Type::MutRef(Box::new(self.lower_type_for_ownership(inner))),
            TypeKind::Weak(inner) => Type::Weak(Box::new(self.lower_type_for_ownership(inner))),
            _ => Type::Named {
                name: "unknown".to_string(),
                args: Vec::new(),
            },
        }
    }

    fn clear_immutable_let(&mut self, name: &str) {
        if let Some(prev) = self.immutable_lets.remove(name) {
            self.immutable_lets_undo
                .push((name.to_string(), Some(prev)));
        }
    }

    /// Undo `immutable_lets` changes back to `mark` (a block's entry).
    pub(crate) fn restore_immutable_lets(&mut self, mark: usize) {
        for (name, prev) in self.immutable_lets_undo.drain(mark..).rev() {
            match prev {
                Some(span) => {
                    self.immutable_lets.insert(name, span);
                }
                None => {
                    self.immutable_lets.remove(&name);
                }
            }
        }
    }

    pub(crate) fn immutable_lets_mark(&self) -> usize {
        self.immutable_lets_undo.len()
    }

    /// Define every binding a pattern introduces as `Live`.
    ///
    /// Takes `&mut self` so it can also **clear** each name from
    /// `immutable_lets` (B-2026-07-27-9). This is the single choke point
    /// through which every binding form flows — `let`, `let-else`, `if let`,
    /// `while let`, `for`, and match arms — so clearing here guarantees that
    /// a non-`let` binding shadowing an earlier immutable `let` of the same
    /// name is never mistaken for it. Without this, `let cmd = …` in one
    /// function made a `Some(cmd)` match-arm binding elsewhere unwritable
    /// (caught on `examples/tangle/src/undo_redo.kara`). The `Let` arm
    /// re-inserts immediately afterwards when the binding is non-`mut`, so
    /// ordering (`define_pattern_states` → `record_let_mutability`) matters.
    fn define_pattern_states(
        &mut self,
        pattern: &Pattern,
        states: &mut HashMap<String, ValueState>,
    ) {
        for name in pattern.binding_names() {
            self.clear_immutable_let(&name);
        }
        match &pattern.kind {
            PatternKind::Binding(name) => {
                states.insert(name.clone(), ValueState::Live);
            }
            PatternKind::Tuple(patterns) => {
                for p in patterns {
                    self.define_pattern_states(p, states);
                }
            }
            PatternKind::Struct { fields, .. } => {
                for field in fields {
                    if let Some(ref sub) = field.pattern {
                        self.define_pattern_states(sub, states);
                    } else {
                        states.insert(field.name.clone(), ValueState::Live);
                    }
                }
            }
            PatternKind::TupleVariant { patterns, .. } => {
                for p in patterns {
                    self.define_pattern_states(p, states);
                }
            }
            PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::RangePattern { .. } => {}
            PatternKind::AtBinding { name, pattern, .. } => {
                states.insert(name.clone(), ValueState::Live);
                self.define_pattern_states(pattern, states);
            }
            PatternKind::Or(alternatives) => {
                if let Some(first) = alternatives.first() {
                    self.define_pattern_states(first, states);
                }
            }
            PatternKind::Slice {
                prefix,
                rest,
                suffix,
            } => {
                for p in prefix.iter().chain(suffix.iter()) {
                    self.define_pattern_states(p, states);
                }
                if let Some(RestPattern::Bound(name, _)) = rest {
                    states.insert(name.clone(), ValueState::Live);
                }
            }
        }
    }
}

// ── Closure Capture Body Usage ──────────────────────────────────

/// Per-capture body-usage classification produced by
/// `classify_capture_body_uses`. `referenced` is true if the closure body
/// reads the bare identifier or a place expression rooted at it;
/// `mutated` is true if the body mutates it (assignment-target root,
/// `mut`-marker arg root, or `mut ref self` method-call receiver root).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct CaptureBodyUsage {
    referenced: bool,
    mutated: bool,
}

// ── Parameter Usage Tracking ────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ParamUsage {
    Unused,
    Read,
    #[allow(dead_code)]
    Mutated,
    Consumed,
}

// ── State Merging ───────────────────────────────────────────────

/// Merge two branch states. A binding moved in either branch ends up
/// Walk every `impl` block and `trait` declaration in `program` and
/// record `Type.method → SelfParam` for each method that carries a
/// `self` parameter. Keys match `typecheck_result.method_callee_types`
/// values (e.g. `"Container.compute"`, `"Iterator.next"`). Used by
/// MethodCall handling to drive consume-vs-read classification per
/// design.md § Consume Predicate step 1.
pub(crate) fn collect_method_self_modes(program: &Program) -> FxHashMap<String, SelfParam> {
    let mut map = FxHashMap::default();
    let mut inherent = FxHashSet::default();
    let mut ordinals = TraitImplOrdinals::default();
    for item in &program.items {
        match item {
            Item::ImplBlock(impl_block) => {
                let Some(target_name) = impl_target_name(&impl_block.target_type) else {
                    continue;
                };
                for impl_item in &impl_block.items {
                    if let ImplItem::Method(method) = impl_item {
                        if let Some(self_param) = &method.self_param {
                            insert_self_mode(
                                &mut map,
                                &mut inherent,
                                impl_block,
                                format!("{target_name}.{}", method.name),
                                self_param,
                            );
                            if let Some(k) = ordinals.next(impl_block, &target_name, &method.name) {
                                map.insert(
                                    format!("{target_name}.{}#{k}", method.name),
                                    self_param.clone(),
                                );
                            }
                        }
                    }
                }
            }
            Item::TraitDef(trait_def) => {
                for trait_item in &trait_def.items {
                    if let TraitItem::Method(tm) = trait_item {
                        if let Some(self_param) = &tm.self_param {
                            map.insert(
                                format!("{}.{}", trait_def.name, tm.name),
                                self_param.clone(),
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
    map
}

/// Record the receiver mode under a `Type.method` key. An inherent method
/// always wins over a trait's method of the same name (design.md §9 Method
/// resolution), so `s.m()` resolves to the inherent `m` and must be charged
/// its mode, whichever impl comes first in the source: a trait impl never
/// overwrites an inherent entry (B-2026-11-04-12, where the trait's
/// `own self` moved `s` on an inherent `m(self)` call).
pub(crate) fn insert_self_mode(
    map: &mut FxHashMap<String, SelfParam>,
    inherent: &mut FxHashSet<String>,
    impl_block: &ImplBlock,
    key: String,
    self_param: &SelfParam,
) {
    if impl_block.trait_name.is_none() {
        inherent.insert(key.clone());
        map.insert(key, self_param.clone());
    } else if !inherent.contains(&key) {
        map.insert(key, self_param.clone());
    }
}

/// The place of a trait impl's method among the impls of that trait with
/// that method for one type, in source order: `k` of the typechecker's
/// `Type.method#k` key for a user operator (`TypeCheckResult::
/// user_operator_impls`), so two impls of `Add` for one type keep their own
/// parameter modes (B-2026-10-29-46).
#[derive(Default)]
struct TraitImplOrdinals(FxHashMap<(String, String, String), usize>);

impl TraitImplOrdinals {
    fn next(&mut self, imp: &ImplBlock, target: &str, method: &str) -> Option<usize> {
        let tr = imp.trait_name.as_ref()?.segments.last()?;
        let k = self
            .0
            .entry((target.to_string(), tr.clone(), method.to_string()))
            .or_default();
        *k += 1;
        Some(*k - 1)
    }
}

/// Extract the canonical type-name component from an impl-block's target.
/// Mirrors typechecker's `method_callee_type_name` for `Type::Named { name }`:
/// uses the *last* segment of a path (`impl path::Foo` → `"Foo"`). Returns
/// `None` for non-Path target types — those don't currently surface a
/// `Type.method` callee key from the typechecker either.
fn impl_target_name(target_type: &TypeExpr) -> Option<String> {
    match &target_type.kind {
        TypeKind::Path(path) => path.segments.last().cloned(),
        // A tuple impl's methods, keyed as the typechecker records their
        // calls: `(i64, i64).bump` (B-2026-11-21-30).
        TypeKind::Tuple(_) => Some(crate::formatter::render_type_expr(target_type)),
        // A raw pointer's, `*mut i64.show` (B-2026-11-21-81).
        TypeKind::Pointer { .. } => Some(crate::formatter::render_type_expr(target_type)),
        _ => None,
    }
}

/// Resolve the `callee_param_modes` lookup key for a call's callee
/// expression, INCLUDING the `with_provider[R](provider, closure)` special
/// form (B-2026-07-02-26). That form parses as
/// `Call(Index(Ident|Path("with_provider"), R), [provider, closure])`, so
/// its callee is an `Index`, not a bare `Identifier`/`Path` — the ordinary
/// key derivation returns `None`. This helper routes the generic-callee
/// shape to the intrinsic `with_provider → [Own, Own]` entry in
/// `collect_callee_param_modes` (the provider moves into the call, core
/// semantics §14.4), which also keeps the closure slot out of the escape
/// scan's unknown-callee path.
pub(crate) fn callee_param_modes_key(callee: &Expr) -> Option<String> {
    match &callee.kind {
        ExprKind::Identifier(name) => Some(name.clone()),
        ExprKind::Path { segments, .. } => Some(segments.join(".")),
        // `with_provider[R]` — the generic special-form callee.
        ExprKind::Index { object, .. } => {
            let is_with_provider = match &object.kind {
                ExprKind::Identifier(n) => n == "with_provider",
                ExprKind::Path { segments, .. } => segments.as_slice() == ["with_provider"],
                _ => false,
            };
            is_with_provider.then(|| "with_provider".to_string())
        }
        _ => None,
    }
}

/// Collect per-position parameter ownership modes for every free function
/// and every static (no-`self`) impl method. Used by Call-handling to
/// decide whether each argument is consumed (Owned) or read (Ref / MutRef)
/// per design.md § Consume Predicate step 2. Keys: free fn name, or
/// `"Type.method"` for static methods.
pub(crate) fn collect_callee_param_modes(
    program: &Program,
) -> FxHashMap<String, Vec<OwnershipMode>> {
    let mut map = FxHashMap::default();
    // Compiler-intrinsic free functions FIRST (B-2026-07-02-21): the print
    // family and `with_provider` have no declared signature anywhere (not
    // in the user program, not in the baked stdlib — they are typechecker/
    // codegen intrinsics), so their call args fell through to the
    // conservative consume-everything default and `println(s); s.len()`
    // was rejected by `karac check` — contradicting design.md § Display
    // ("borrows the receiver — the same value can appear in multiple `{}`
    // slots without being consumed"; printing is a read, never a consume,
    // on both execution surfaces). `with_provider(value, body)` is the
    // other intrinsic: its value slot MOVES (core semantics §14.4,
    // B-2026-11-01-33, which overruled the legacy mutation-visible-after-pop
    // borrow), and its body Fn slot is a once-invoked closure, so both are
    // `Own`. Inserted first so stdlib/user
    // definitions of the same key win below.
    // `dbg` joins them (B-2026-08-23-18) for a reason the print family shares
    // and then some: `dbg` is STRIPPED from release builds (design.md §
    // `dbg()`), so if it consumed its argument, adding or removing a `dbg`
    // — or switching between a debug and a release build — could change
    // whether the program COMPILES. A construct documented as transparent
    // instrumentation cannot move what it inspects. Classified `Ref`: dbg
    // reads the value and hands it straight back.
    for name in ["print", "println", "eprint", "eprintln", "dbg"] {
        map.insert(name.to_string(), vec![OwnershipMode::Ref]);
    }
    // The assertions compare their operands and render them on failure; they
    // borrow both, so neither moves (design.md §14 Assertions: "after
    // assert_eq(v, expected), v is still usable", B-2026-11-05-8). The
    // optional message is read too.
    for name in ["assert", "assert_eq", "assert_ne"] {
        map.insert(name.to_string(), vec![OwnershipMode::Ref; 3]);
    }
    // `String.from_utf8(bytes: Slice[u8])` (strings.md) reads its bytes and
    // copies them into a fresh String; its signature is the typechecker's
    // (`env_build.rs`), with no declaration here to read a mode from, so it
    // fell to the consume default and a second call on one `Vec[u8]` was
    // refused (B-2026-11-03-13). Parameters borrow by default.
    map.insert("String.from_utf8".to_string(), vec![OwnershipMode::Ref]);
    map.insert(
        "String.from_utf8_lossy".to_string(),
        vec![OwnershipMode::Ref],
    );
    // `String.from(s: Str)` (design.md §9 Conversion traits lists only
    // `impl From[Str] for String`): a `String` argument is lent at the
    // `Str` slot and copied, as at any other call, so the caller keeps it
    // (B-2026-11-26-5).
    map.insert("String.from".to_string(), vec![OwnershipMode::Ref]);
    // `CString.from_bytes` likewise (B-2026-11-06-32).
    map.insert("CString.from_bytes".to_string(), vec![OwnershipMode::Ref]);
    // `with_provider[R](p, f)` moves `p` into the call, which owns it
    // (core semantics §14.4, B-2026-11-01-33).
    map.insert(
        "with_provider".to_string(),
        vec![OwnershipMode::Own, OwnershipMode::Own],
    );
    // Baked-stdlib static methods next (B-2026-07-01-10): the ownership
    // pass previously saw only the USER program's items, so a baked
    // signature's declared `ref` mode never reached call-arg
    // classification — every `Stats.sum(v)`-style call consumed its
    // argument and two statistics over one dataset was rejected by
    // `karac check` (while the runtime semantics never consumed it).
    // Stdlib entries are inserted before the user walk so a user
    // redefinition of the same key wins below.
    for (_, sp) in crate::prelude::STDLIB_PROGRAMS.iter() {
        collect_callee_param_modes_into(sp, &mut map);
    }
    collect_callee_param_modes_into(program, &mut map);
    map
}

fn collect_callee_param_modes_into(
    program: &Program,
    map: &mut FxHashMap<String, Vec<OwnershipMode>>,
) {
    for item in &program.items {
        match item {
            Item::Function(f) => {
                map.insert(f.name.clone(), call_param_modes(f, program));
            }
            Item::ImplBlock(impl_block) => {
                let Some(target_name) = impl_target_name(&impl_block.target_type) else {
                    continue;
                };
                for impl_item in &impl_block.items {
                    if let ImplItem::Method(method) = impl_item {
                        // Static methods only — instance methods are
                        // dispatched as `MethodCall`, handled in step 1.
                        if method.self_param.is_none() {
                            map.insert(
                                format!("{target_name}.{}", method.name),
                                call_param_modes(method, program),
                            );
                        }
                    }
                }
            }
            // A trait's static method, for a call through a type parameter
            // (`T.make(s)`, B-2026-10-27-32): see `lookup_callee_param_modes`.
            Item::TraitDef(t) => {
                for it in &t.items {
                    if let TraitItem::Method(m) = it {
                        if m.self_param.is_none() {
                            map.insert(
                                format!("{}.{}", t.name, m.name),
                                param_modes_from_signature(&m.params),
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// The traits that declare each static method name, for
/// [`lookup_callee_param_modes`].
pub(crate) fn collect_trait_static_methods(program: &Program) -> FxHashMap<String, Vec<String>> {
    let mut map: FxHashMap<String, Vec<String>> = FxHashMap::default();
    let programs = crate::prelude::STDLIB_PROGRAMS
        .iter()
        .map(|(_, sp)| sp)
        .chain(std::iter::once(program));
    for p in programs {
        for item in &p.items {
            let Item::TraitDef(t) = item else { continue };
            for it in &t.items {
                if let TraitItem::Method(m) = it {
                    if m.self_param.is_none() {
                        map.entry(m.name.clone()).or_default().push(t.name.clone());
                    }
                }
            }
        }
    }
    map
}

/// A call's parameter modes ([`callee_param_modes_key`]). A static method
/// called through a type parameter (`T.make(s)`, B-2026-10-27-32) names no
/// impl, so it takes the modes of the trait that declares the method, when
/// every such trait agrees. Before, it had none, and a `mut ref S` passed
/// on was read as a move.
pub(crate) fn lookup_callee_param_modes<'m>(
    modes: &'m FxHashMap<String, Vec<OwnershipMode>>,
    trait_statics: &FxHashMap<String, Vec<String>>,
    callee: &Expr,
) -> Option<&'m Vec<OwnershipMode>> {
    let key = callee_param_modes_key(callee)?;
    if let Some(m) = modes.get(&key) {
        return Some(m);
    }
    let ExprKind::Path { segments, .. } = &callee.kind else {
        return None;
    };
    let [_, method] = segments.as_slice() else {
        return None;
    };
    let mut declared = trait_statics
        .get(method)?
        .iter()
        .filter_map(|t| modes.get(&format!("{t}.{method}")));
    let first = declared.next()?;
    declared.all(|m| m == first).then_some(first)
}

/// Collect per-position parameter ownership modes for every *instance*
/// (`self`-taking) impl method and trait method, keyed by `"Type.method"`.
/// Covers only the method's NON-self positional params — the receiver is
/// tracked separately via `method_self_modes` — so position `i` here maps
/// 1:1 to call-arg `i` at a `MethodCall` site. Instance methods are
/// deliberately EXCLUDED from `collect_callee_param_modes` (static-only,
/// since instance calls dispatch as `MethodCall`), so this is their
/// companion: it lets `MethodCall`-arg classification treat `ref T` /
/// `mut ref T` / `mut Slice[T]` slots as borrow positions (read, not
/// consumed) — the same rule `collect_callee_param_modes` gives the `Call`
/// path. Without it, every non-`mut`-marked method arg was classified as a
/// consume, spuriously RC-promoting a borrowed struct arg (B-2026-06-12-8).
pub(crate) fn collect_method_param_modes(
    program: &Program,
) -> FxHashMap<String, Vec<OwnershipMode>> {
    let mut map = FxHashMap::default();
    // B-2026-07-16-12: builtin collection LOOKUP methods have no syntactic
    // signature — their type is an empty builtin `struct Map[=K, =V] {}` etc.
    // registered via `register_builtin_types`, so the stdlib/user walk below
    // finds no method to read param modes from and the key/value argument fell
    // to the consume default. That broke the fundamental get-then-insert idiom
    // with a heap key: `let c = m.get(k); m.insert(k, c + 1)` was rejected as a
    // use-after-move of `k` (only for a heap key like `String` — a Copy key like
    // `i64` never observes the spurious move). design.md's collection tables
    // spec these lookups as borrowing their key/value: `get`/`remove`/
    // `contains_key` take `key: ref K`, `contains`/`remove` (Set) take
    // `val: ref T`, `Vec.contains` / `String.contains` take `ref T` / `ref String`.
    // Each has exactly ONE non-self param, so the mode vector is `[Ref]`.
    // Inserted before the stdlib/user walk so any real signature still wins.
    // NOT included: `insert` / `entry` (key & value are `K`/`V` — consumed,
    // stored into the container) and `get_or` (arity unverified here).
    for key in [
        "Map.get",
        "Map.remove",
        "Map.contains_key",
        "SortedMap.get",
        "SortedMap.remove",
        "SortedMap.contains_key",
        "Set.contains",
        "Set.remove",
        "SortedSet.contains",
        "SortedSet.remove",
        "Vec.contains",
        "VecDeque.contains",
        "String.contains",
        // `binary_search(val: T)` only compares `val` with the elements
        // (collections.md), so a `String` asked of two sorted lists in turn
        // stays usable (kata 2512, B-2026-11-23-65).
        "Vec.binary_search",
        "Slice.binary_search",
        "Array.binary_search",
        // The ordered lookups compare `key: K` with the keys, bare in
        // collections.md and so a borrow (D5); `fill(val: T)` clones `val`
        // into each slot under its `T: Clone` bound, so the caller keeps
        // it (review ruling 2026-11-26, B-2026-11-26-70).
        "SortedMap.floor",
        "SortedMap.ceiling",
        "SortedMap.lower",
        "SortedMap.higher",
        "SortedSet.floor",
        "SortedSet.ceiling",
        "SortedSet.lower",
        "SortedSet.higher",
        "Vec.fill",
        "Slice.fill",
        "Array.fill",
        "VecDeque.fill",
    ] {
        map.insert(key.to_string(), vec![OwnershipMode::Ref]);
    }
    // Set algebra reads `other` (collections.md: `other: Set[T, H]`, bare, so a
    // borrow under D5) and builds a fresh result; `a.union(b)` then
    // `a.intersection(b)` reuses `b` (B-2026-10-21-29).
    for key in [
        "Set.union",
        "Set.intersection",
        "Set.difference",
        "SortedSet.union",
        "SortedSet.intersection",
        "SortedSet.difference",
        // The comparisons only read it (kata 1733, B-2026-11-20-50).
        "Set.is_disjoint",
        "Set.is_subset",
        "Set.is_superset",
        "SortedSet.is_disjoint",
        "SortedSet.is_subset",
        "SortedSet.is_superset",
    ] {
        map.insert(key.to_string(), vec![OwnershipMode::Ref]);
    }
    // `get_or(key: ref K, default: V) -> V` — the key BORROWS (lookup) but the
    // default is CONSUMED (it becomes the return value when the key is absent),
    // so the mode vector is `[Ref, Own]`, not the single-arg `[Ref]` above.
    for key in ["Map.get_or", "SortedMap.get_or"] {
        map.insert(
            key.to_string(),
            vec![OwnershipMode::Ref, OwnershipMode::Own],
        );
    }
    // B-2026-08-13-1 — the rest of the READ-ONLY String surface. `String.contains`
    // was already in the lookup list above, and the omission of its siblings was
    // an inconsistency rather than a decision: the typechecker had ALREADY been
    // widened to accept a borrow in exactly these positions, and says so —
    // `is_str_like`'s doc (src/typechecker/stdlib_seq.rs) names `push_str`,
    // `contains` and `starts_with` together as methods where "the callee only
    // copies/scans the bytes, so there is no ownership reason to demand a move".
    // The ownership phase still classified two of those three as a consume, so
    // `a.push_str(s)` twice on one owned `s` drew `value 's' moved here, used
    // again here` while the identical `contains` shape was silent.
    //
    // THE CRITERION IS BYTES-NOT-HEADER: every method here copies or scans the
    // argument's UTF-8 bytes and never stores its `{ptr,len,cap}` header, so the
    // caller keeps the buffer and the callee frees nothing. Verified at runtime
    // rather than assumed — a probe reusing one owned `String` as the argument of
    // all six, then reading it again, is valgrind-clean at -O0 and agrees with
    // the interpreter. `Vec.push` / `Map.insert` are the contrast and stay OWN:
    // they store the argument itself.
    //
    // `insert_str` is deliberately absent. It appears in the RECEIVER-mode table
    // below, but there is no such method on `String` — the typechecker rejects
    // `b.insert_str(0, t)` with "no method 'insert_str' on type 'String'" — so
    // giving it an argument mode would be inventing a signature for a method that
    // does not exist.
    for key in [
        "String.push_str",
        "String.starts_with",
        "String.ends_with",
        "String.find",
        "String.split",
    ] {
        map.insert(key.to_string(), vec![OwnershipMode::Ref]);
    }
    // `replace(from: ref String, to: ref String) -> String` — BOTH arguments are
    // scanned/copied into a freshly built result, neither is stored.
    map.insert(
        "String.replace".to_string(),
        vec![OwnershipMode::Ref, OwnershipMode::Ref],
    );
    // Baked-stdlib instance methods next — the `MethodCall` twin of the
    // stdlib walk in `collect_callee_param_modes` (B-2026-07-01-10); user
    // entries override below.
    for (_, sp) in crate::prelude::STDLIB_PROGRAMS.iter() {
        collect_method_param_modes_into(sp, &mut map);
    }
    collect_method_param_modes_into(program, &mut map);
    map
}

fn collect_method_param_modes_into(
    program: &Program,
    map: &mut FxHashMap<String, Vec<OwnershipMode>>,
) {
    let mut ordinals = TraitImplOrdinals::default();
    for item in &program.items {
        match item {
            Item::ImplBlock(impl_block) => {
                let Some(target_name) = impl_target_name(&impl_block.target_type) else {
                    continue;
                };
                // An ambient resource's methods take no `self` and are called
                // through its lowercase alias, `fs.write(p, c)`
                // (B-2026-10-14-53); see `ambient_resource_for_alias`.
                let ambient = AMBIENT_ALIASES.iter().any(|(_, r)| *r == target_name);
                for impl_item in &impl_block.items {
                    if let ImplItem::Method(method) = impl_item {
                        if method.self_param.is_some() || ambient {
                            let modes = call_param_modes(method, program);
                            if let Some(k) = ordinals.next(impl_block, &target_name, &method.name) {
                                map.insert(
                                    format!("{target_name}.{}#{k}", method.name),
                                    modes.clone(),
                                );
                            }
                            map.insert(format!("{target_name}.{}", method.name), modes);
                        }
                    }
                }
            }
            Item::TraitDef(trait_def) => {
                for trait_item in &trait_def.items {
                    if let TraitItem::Method(tm) = trait_item {
                        if tm.self_param.is_some() {
                            map.insert(
                                format!("{}.{}", trait_def.name, tm.name),
                                param_modes_from_signature(&tm.params),
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// `impl Trait` slice 4 — for each callee that returns a `-> impl Trait`,
/// return the positional indices of input parameters whose borrow regions
/// are captured by the returned existential. The callee key matches the
/// convention used by `collect_callee_param_modes` (bare fn name for free
/// functions; `"Type.method"` for static methods). Instance methods are
/// dispatched as `MethodCall` and are not in scope here today; if RPITIT
/// support extends to `MethodCall` borrow tracking it lands as a separate
/// follow-up.
///
/// Per design.md § "Capture set — what the existential carries", the
/// captured input names are looked up in `typecheck_result.impl_trait_captures`
/// (keyed by the impl-trait AST node's `SpanKey`). Each captured name is
/// resolved to a positional index by matching against the callee's `params`.
/// Unmatched names (e.g., captured `"self"` on a static fn — shouldn't
/// happen but is harmless) are silently dropped.
pub(crate) fn collect_callee_existential_capture_indices(
    program: &Program,
    typecheck_result: &TypeCheckResult,
) -> FxHashMap<String, Vec<usize>> {
    let mut map: FxHashMap<String, Vec<usize>> = FxHashMap::default();
    for item in &program.items {
        match item {
            Item::Function(f) => {
                let indices = existential_capture_indices_for_function(f, typecheck_result);
                if !indices.is_empty() {
                    map.insert(f.name.clone(), indices);
                }
            }
            Item::ImplBlock(impl_block) => {
                let Some(target_name) = impl_target_name(&impl_block.target_type) else {
                    continue;
                };
                for impl_item in &impl_block.items {
                    if let ImplItem::Method(method) = impl_item {
                        if method.self_param.is_none() {
                            let indices =
                                existential_capture_indices_for_function(method, typecheck_result);
                            if !indices.is_empty() {
                                map.insert(format!("{target_name}.{}", method.name), indices);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    map
}

fn existential_capture_indices_for_function(
    f: &Function,
    typecheck_result: &TypeCheckResult,
) -> Vec<usize> {
    let Some(ref ret_ty) = f.return_type else {
        return Vec::new();
    };
    // Collect every `TypeKind::ImplTrait` span in the return type so
    // their capture entries can be merged. v1 typically has at most
    // one return-position existential, but a nested existential
    // inside a tuple / generic-arg position would surface here too.
    let mut spans: Vec<&Span> = Vec::new();
    collect_impl_trait_spans(ret_ty, &mut spans);
    let mut captured_names: Vec<String> = Vec::new();
    for span in spans {
        if let Some(c) = typecheck_result
            .impl_trait_captures
            .get(&SpanKey::from_span(span))
        {
            captured_names.extend(c.input_borrows.iter().cloned());
        }
    }
    if captured_names.is_empty() {
        return Vec::new();
    }
    let mut indices: Vec<usize> = Vec::new();
    for (i, param) in f.params.iter().enumerate() {
        if let Some(name) = param.name() {
            if captured_names.iter().any(|n| n == name) {
                indices.push(i);
            }
        }
    }
    indices
}

fn collect_impl_trait_spans<'t>(ty: &'t TypeExpr, out: &mut Vec<&'t Span>) {
    match &ty.kind {
        TypeKind::ImplTrait {
            span,
            args,
            assoc_bindings,
            ..
        } => {
            out.push(span);
            for arg in args {
                if let GenericArg::Type(t) = arg {
                    collect_impl_trait_spans(t, out);
                }
            }
            for b in assoc_bindings {
                collect_impl_trait_spans(&b.ty, out);
            }
        }
        TypeKind::Tuple(types) => {
            for t in types {
                collect_impl_trait_spans(t, out);
            }
        }
        TypeKind::Array { element, .. } => collect_impl_trait_spans(element, out),
        TypeKind::Pointer { inner, .. } => collect_impl_trait_spans(inner, out),
        TypeKind::Ref(inner)
        | TypeKind::MutRef(inner)
        | TypeKind::Weak(inner)
        | TypeKind::Frozen(inner) => collect_impl_trait_spans(inner, out),
        TypeKind::MutSlice(element) => collect_impl_trait_spans(element, out),
        TypeKind::FnType {
            params,
            return_type,
            ..
        } => {
            for p in params {
                collect_impl_trait_spans(p, out);
            }
            if let Some(ret) = return_type {
                collect_impl_trait_spans(ret, out);
            }
        }
        TypeKind::Path(p) => {
            if let Some(ref args) = p.generic_args {
                for arg in args {
                    if let GenericArg::Type(t) = arg {
                        collect_impl_trait_spans(t, out);
                    }
                }
            }
        }
        // `dyn Trait` slice 5 — `dyn` is the dual of `impl` and never
        // wraps an existential's capture set; walk generic args for
        // any nested impl-trait spans (defensive — current slice 5
        // surface forbids nested impl Trait under dyn, but the walk
        // stays uniform with the Path arm above).
        TypeKind::Dyn { args, .. } => {
            for arg in args {
                if let GenericArg::Type(t) = arg {
                    collect_impl_trait_spans(t, out);
                }
            }
        }
        TypeKind::Unit | TypeKind::Error => {}
    }
}

/// Map each parameter's syntactic type to its declared ownership mode.
/// `ref T` / `Slice[T]` → `Ref`; `mut ref T` / `mut Slice[T]` → `MutRef`;
/// everything else (bare `T`, including `T` that's a type-param, owned
/// struct, etc.) → `Own`.
///
/// B-2026-08-14-37 — the read-only `Slice[T]` spelling used to fall in the
/// `_` arm and classify as OWNED, so `fn take(xs: Slice[u8])` called as
/// `take(v)` consumed `v`. It is a BORROWED VIEW by construction: the header
/// is `{ptr, len}` with no `cap`, so the callee cannot free the buffer even
/// in principle, and `types_compatible` accepts an owned `Vec[T]` / `Array[T,
/// N]` into the slot precisely because the coercion creates a view rather
/// than transferring anything (design.md § Slices). Codegen has always agreed
/// — the caller keeps its own scope-exit drop — so this was the one pass that
/// thought a move happened.
///
/// The mutable spelling was already right because it has its OWN syntax node
/// (`TypeKind::MutSlice`); the read-only one parses as a plain path, which is
/// how it ended up in the catch-all. `slice_kind_from_type` is the shared
/// answer to "is this formal a slice", already used by
/// `arg_formal_slice_kind`, so the two cannot drift.
/// A call's parameter modes: the declared ones, except that a user
/// function's bare, non-`escaping` `Fn` or `MutFn` parameter borrows under
/// D5 (core-semantics §4.1, §9.3: the callee may only call it or pass it
/// on), so the argument moves nothing, an element `v[0]` included
/// (B-2026-10-27-12). The MIR builder lends the same set. An `OnceFn`
/// parameter stays owned, since calling it consumes it, and so does a
/// standard-library function's, whose bodies store their closures.
fn call_param_modes(f: &Function, program: &Program) -> Vec<OwnershipMode> {
    let mut modes = param_modes_from_signature(&f.params);
    if f.stdlib_origin || !crate::d5_params::on() {
        return modes;
    }
    for (m, p) in modes.iter_mut().zip(&f.params) {
        if !p.is_own
            && matches!(p.ty.kind, TypeKind::FnType { is_once: false, .. })
            && !program
                .escaping_fn_types
                .contains(&crate::resolver::SpanKey::from_span(&p.ty.span))
        {
            *m = OwnershipMode::Ref;
        }
    }
    modes
}

fn param_modes_from_signature(params: &[Param]) -> Vec<OwnershipMode> {
    params
        .iter()
        .map(|p| match &p.ty.kind {
            TypeKind::Ref(_) => OwnershipMode::Ref,
            TypeKind::MutRef(_) | TypeKind::MutSlice(_) => OwnershipMode::MutRef,
            // A `Str` parameter is a view: a `String` argument passes
            // borrowed, as a `Vec[T]` does to `Slice[T]` (design.md § Strings).
            TypeKind::Path(path)
                if matches!(
                    path.segments.last().map(|s| s.as_str()),
                    Some("Str" | "StringSlice")
                ) =>
            {
                OwnershipMode::Ref
            }
            _ => match slice_kind_from_type(&p.ty) {
                Some(false) => OwnershipMode::Ref,
                // `Some(true)` is unreachable — `mut Slice[T]` is
                // `TypeKind::MutSlice`, matched above — but spell the
                // mode out rather than falling to `Own` if that changes.
                Some(true) => OwnershipMode::MutRef,
                None => OwnershipMode::Own,
            },
        })
        .collect()
}

/// Return `Some(mutable)` if the formal-param type is a slice — `Slice[T]`
/// (mutable=false) or `mut Slice[T]` (mutable=true). `None` for any
/// non-slice formal. Drives Slice 1's call-arg coercion site detection:
/// when an arg expression of type `Vec[T]` / `Array[T, N]` / `Slice[T]`
/// flows into one of these slots, the implicit coercion creates a slice
/// view whose source attribution must be recorded.
fn slice_kind_from_type(ty: &TypeExpr) -> Option<bool> {
    match &ty.kind {
        TypeKind::MutSlice(_) => Some(true),
        TypeKind::Path(path) => {
            if path.segments.last().map(|s| s.as_str()) == Some("Slice") {
                Some(false)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Result of comparing a new borrow against an existing one against the
/// same source. `None` for compatible pairs (two immutable views, etc.).
pub(crate) enum BorrowConflict {
    None,
    SliceShape(SliceConflictShape),
    CrossForm,
}

/// Slice 2 polish (b) — receiver-mode lookup for stdlib methods. The
/// user-impl `method_self_modes` map only covers methods declared in
/// user source; built-in `Vec` / `Map` / `Set` / `String` / `Slice`
/// methods are resolved by the typechecker but have no `impl` block to
/// scan. This table returns the receiver `BorrowKind` for stdlib
/// method keys (`"Vec.push"`, etc.) so cross-borrow detection still
/// fires when calling stdlib methods on a binding with a live slice.
/// Returns `None` for owned (consume) receivers and any key not in the
/// table — keeping unrecognized methods read-only-equivalent (no push)
/// is the conservative default.
pub(crate) fn stdlib_method_self_borrow_kind(key: &str) -> Option<BorrowKind> {
    use BorrowKind::*;
    let kind = match key {
        // Vec[T] mutating methods — `mut ref self` / write borrow.
        "Vec.push"
        | "Vec.pop"
        | "Vec.insert"
        | "Vec.remove"
        | "Vec.swap_remove"
        | "Vec.clear"
        | "Vec.truncate"
        | "Vec.reserve"
        | "Vec.reserve_exact"
        | "Vec.resize"
        | "Vec.append"
        | "Vec.retain"
        | "Vec.extend"
        | "Vec.extend_from_slice"
        | "Vec.sort"
        | "Vec.sort_desc"
        | "Vec.sort_by"
        | "Vec.reverse"
        | "Vec.fill"
        | "Vec.swap"
        | "Vec.as_slice_mut"
        // The two halves write through the binding, so it needs `let mut`
        // and its `mut` is used (B-2026-11-19-23), as `Array.split_at_mut`.
        | "Vec.split_at_mut" => MutRef,
        // Vec[T] read methods — `ref self` / read borrow.
        "Vec.len" | "Vec.is_empty" | "Vec.first" | "Vec.last" | "Vec.get" | "Vec.get_unchecked"
        | "Vec.contains" | "Vec.iter" | "Vec.binary_search" | "Vec.split_at" | "Vec.chunks"
        | "Vec.windows" | "Vec.as_slice" | "Vec.sorted" | "Vec.sorted_by" | "Vec.clone" => ImmRef,
        // Map[K, V] mutating methods.
        "Map.insert" | "Map.remove" | "Map.clear" | "Map.merge" => MutRef,
        // Map[K, V] read methods.
        "Map.len" | "Map.is_empty" | "Map.contains_key" | "Map.get" | "Map.get_or" | "Map.iter"
        | "Map.keys" | "Map.values" | "Map.entries" | "Map.clone" => ImmRef,
        // SortedMap[K, V] mutating methods.
        "SortedMap.insert" | "SortedMap.remove" | "SortedMap.clear" | "SortedMap.merge" => MutRef,
        // SortedMap[K, V] read methods (incl. the ordered queries).
        "SortedMap.len"
        | "SortedMap.is_empty"
        | "SortedMap.contains_key"
        | "SortedMap.get"
        | "SortedMap.get_or"
        | "SortedMap.iter"
        | "SortedMap.keys"
        | "SortedMap.values"
        | "SortedMap.entries"
        | "SortedMap.clone"
        | "SortedMap.min"
        | "SortedMap.max"
        | "SortedMap.range"
        | "SortedMap.floor"
        | "SortedMap.ceiling" => ImmRef,
        // Set[T] / SortedSet[T] mutating methods.
        "Set.insert" | "Set.remove" | "Set.clear" | "SortedSet.insert" | "SortedSet.remove"
        | "SortedSet.clear" => MutRef,
        // Set[T] / SortedSet[T] read methods.
        "Set.len" | "Set.is_empty" | "Set.contains" | "Set.iter" | "Set.clone"
        | "SortedSet.len" | "SortedSet.is_empty" | "SortedSet.contains" | "SortedSet.iter"
        | "SortedSet.clone" => ImmRef,
        // String mutating methods.
        "String.push"
        | "String.push_str"
        | "String.clear"
        | "String.insert_str"
        // B-2026-10-19-2.
        | "String.pop"
        | "String.truncate"
        // B-2026-08-26-22 — `reserve` may reallocate the byte buffer, so it is
        // a write borrow of the receiver even though it changes no content.
        | "String.reserve"
        // B-2026-08-26-22 — `Map.reserve` rehashes the whole table, so it is a
        // write borrow even though no entry changes.
        | "Map.reserve"
        | "Set.reserve" => MutRef,
        // String read methods.
        "String.len" | "String.is_empty" | "String.contains" | "String.starts_with"
        | "String.ends_with" | "String.bytes" | "String.chars" | "String.clone"
        | "String.to_string" => ImmRef,
        // Array[T, N] / Slice[T] read methods (the snapshot fence in the
        // interpreter materializes Slice → Array, so the same method
        // names appear under both type prefixes).
        "Array.len"
        | "Array.is_empty"
        | "Array.first"
        | "Array.last"
        | "Array.get"
        | "Array.iter"
        | "Slice.len"
        | "Slice.is_empty"
        | "Slice.first"
        | "Slice.last"
        | "Slice.get"
        | "Slice.get_unchecked"
        | "Slice.iter" => ImmRef,
        // Mutating methods on Slice / Array — only `mut Slice[T]` carries
        // these in v1; the receiver-side push fires regardless because
        // mut Slice has its own slice-form borrow tracking.
        "Slice.swap" => MutRef,
        // core-types.md: `take`, `replace`, `get_or_insert` and
        // `get_or_insert_with` take `mut ref self`. `take` and `replace` are
        // compiler builtins with no Kāra body to read the mode from, so a
        // non-`mut` local was rewritten in place (B-2026-11-07-16).
        "Option.take"
        | "Option.replace"
        | "Option.get_or_insert"
        | "Option.get_or_insert_with" => MutRef,
        // An array's in-place `Slice[T]` methods write it, so they need
        // `let mut` as `Vec.sort` does (B-2026-10-21-30).
        "Array.sort"
        | "Array.sort_desc"
        | "Slice.sort_desc"
        | "Array.sort_by"
        | "Array.sort_by_key"
        | "Array.reverse"
        | "Array.fill"
        | "Array.swap"
        | "Array.split_at_mut" => MutRef,
        _ => return None,
    };
    Some(kind)
}

/// Render a `BorrowKind` for diagnostic messages.
pub(crate) fn borrow_kind_display(kind: &BorrowKind) -> &'static str {
    match kind {
        BorrowKind::ImmRef => "ref T",
        BorrowKind::MutRef => "mut ref T",
        BorrowKind::ImmSlice => "Slice[T]",
        BorrowKind::MutSlice => "mut Slice[T]",
    }
}

/// Render the leading message for a slice-vs-slice / source-state-change
/// conflict. The caller appends the secondary borrow's span.
pub(crate) fn slice_conflict_message(shape: &SliceConflictShape, root: &str) -> String {
    match shape {
        SliceConflictShape::ImmSliceVsMutSlice => format!(
            "cannot create this slice of `{}` while another slice borrow is live (a \
             `mut Slice[T]` excludes every other slice of its source)",
            root
        ),
        SliceConflictShape::MutSliceVsMutSlice => format!(
            "cannot create a second `mut Slice[T]` of `{}` while one is already live",
            root
        ),
        SliceConflictShape::MoveOfBorrowed => format!(
            "cannot move `{}` while a slice borrow into it is live",
            root
        ),
        SliceConflictShape::DropOfBorrowed => format!(
            "slice into `{}` outlives its source: source dropped while borrow is still live",
            root
        ),
    }
}

/// Per-callee, per-position "is the formal a slice?" map. Same key
/// convention as `collect_callee_param_modes`. Free fns keyed by name;
/// static methods keyed by `"Type.method"`.
pub(crate) fn collect_callee_param_slice_kind(
    program: &Program,
) -> FxHashMap<String, Vec<Option<bool>>> {
    let mut map = FxHashMap::default();
    for item in &program.items {
        match item {
            Item::Function(f) => {
                map.insert(
                    f.name.clone(),
                    f.params
                        .iter()
                        .map(|p| slice_kind_from_type(&p.ty))
                        .collect(),
                );
            }
            Item::ImplBlock(impl_block) => {
                let Some(target_name) = impl_target_name(&impl_block.target_type) else {
                    continue;
                };
                for impl_item in &impl_block.items {
                    if let ImplItem::Method(method) = impl_item {
                        if method.self_param.is_none() {
                            map.insert(
                                format!("{target_name}.{}", method.name),
                                method
                                    .params
                                    .iter()
                                    .map(|p| slice_kind_from_type(&p.ty))
                                    .collect(),
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
    map
}

/// Merge two branch states into the parent (`target`). For move
/// tracking the merge is "any branch Moved → parent Moved" — round
/// 12.42 collapsed the former `MoveKind` distinction (Direct /
/// BranchMerged / ContainerStore) into a single state because the
/// predicate pipeline now drives every diagnostic and rc_values
/// flavor. If `target` already records a Moved (a sequential consume
/// before the branch), keep it so the consume-site span doesn't drift
/// to the branch's later span — `handle_moved_use`'s short-circuit and
/// closure-capture-mode classification both only inspect Moved
/// presence, but the `at` span is still surfaced through
/// `OwnershipError::span` indirectly via legacy paths and reported
/// span stability is desirable.
pub(crate) fn merge_states(
    target: &mut HashMap<String, ValueState>,
    branch_a: &HashMap<String, ValueState>,
    branch_b: &HashMap<String, ValueState>,
) {
    for (name, state_a) in branch_a {
        let state_b = branch_b.get(name);
        let moved_at = match (state_a, state_b) {
            (ValueState::Moved { at }, _) | (_, Some(ValueState::Moved { at })) => Some(*at),
            _ => None,
        };
        let Some(at) = moved_at else { continue };
        if matches!(target.get(name), Some(ValueState::Moved { .. })) {
            continue;
        }
        target.insert(name.clone(), ValueState::Moved { at });
    }
    // DA promotion: a binding that was Uninit pre-branch becomes initialized
    // iff *both* branches assigned to it. If even one branch left it Uninit,
    // the merged state stays Uninit (next read errors).
    let to_check: Vec<String> = target
        .iter()
        .filter(|(_, s)| matches!(s, ValueState::Uninit { .. }))
        .map(|(n, _)| n.clone())
        .collect();
    for name in to_check {
        if let Some(merged) = merge_init_states(branch_a.get(&name), branch_b.get(&name)) {
            target.insert(name, merged);
        }
    }
}

/// Decide the post-branch init state for a binding that was Uninit before
/// the branch. Returns `Some(state)` only if every branch path initialized
/// it; otherwise `None` (caller should leave Uninit untouched).
///
/// Each input slot corresponds to one branch: `Live` / `InitOnce` mean that
/// branch initialized; anything else (including `Uninit`) means it didn't.
/// `Live` wins over `InitOnce` because `let mut` can only be mut on one
/// declaration, so a `Live` here would imply the binding was declared
/// `let mut`, in which case the InitOnce path can't actually arise.
fn merge_init_states(a: Option<&ValueState>, b: Option<&ValueState>) -> Option<ValueState> {
    let init_or = |s: Option<&ValueState>| -> Option<ValueState> {
        match s {
            Some(v @ ValueState::Live) | Some(v @ ValueState::InitOnce { .. }) => Some(v.clone()),
            _ => None,
        }
    };
    let (Some(a_state), Some(b_state)) = (init_or(a), init_or(b)) else {
        return None;
    };
    Some(match (&a_state, &b_state) {
        (ValueState::Live, _) | (_, ValueState::Live) => ValueState::Live,
        _ => a_state,
    })
}

/// Extract the head (outermost Named) type name from a TypeExpr, peeling
/// `ref`/`mut ref`/`weak` wrappers. Returns None if the head isn't a named type.
fn type_expr_head(te: &TypeExpr) -> Option<String> {
    match &te.kind {
        TypeKind::Path(p) => p.segments.last().cloned(),
        TypeKind::Ref(inner) | TypeKind::MutRef(inner) | TypeKind::Weak(inner) => {
            type_expr_head(inner)
        }
        _ => None,
    }
}

/// Strip the CFG builder's internal rename-frame suffix (`@cuN` for cleanup
/// bodies, `@armN` for match arms) from a binding name before it reaches any
/// user-facing diagnostic or the public `rc_values` map. Those suffixes keep
/// per-site bindings distinct during the dominance dataflow (so duplicate
/// Consume sites don't spuriously pair); they are an internal device and must
/// never surface. Kāra identifiers cannot contain `@`, so splitting on the
/// first `@` recovers the original name exactly.
fn demangle_binding(name: &str) -> &str {
    name.split('@').next().unwrap_or(name)
}

/// Extract the owned type name from a Type (returns None for ref/weak/primitive).
/// Collect the ownership-graph edge targets a field / variant-payload type
/// contributes, tagging each with whether it was reached through a TUPLE.
///
/// A type contributes at most one edge of its own (`owned_type_name`). The one
/// container this walk descends INTO is the tuple, and the asymmetry is the
/// deliberate answer to B-2026-08-08-4 gap A rather than an oversight:
///
///   * `Option[N]`, `Vec[N]`, `Map[K, N]`, `Set[N]` each have an EMPTY
///     inhabitant — `None`, the empty container — so a self-reference through
///     one can always terminate. `shared struct Node { mut kids: Vec[Node] }`
///     is the ordinary tree/AST shape and is measured valgrind-clean; rejecting
///     it would break every such program, and the `weak` escape hatch a
///     rejection would point at is the WRONG tool for downward ownership
///     (`Vec[weak Node]` compiles, and the children are dead by the time the
///     builder returns). A rejection with no correct alternative is worse than
///     the leak it prevents. These stay accepted, and design.md § Cycles is
///     corrected to say so.
///   * A TUPLE has no empty inhabitant. `mut kid: (N, i64)` needs a complete
///     `N` inside every `N`, so the type is uninhabitable — the same class as
///     the bare `mut kid: N` this checker has always rejected, just one level
///     down. Descending into it rejects no constructible program.
///
/// The same rule keeps `cycle_has_base_escape` honest: it must see exactly the
/// edges the graph was built from, so it uses this function too.
fn owned_edge_targets(ty: &Type, via_tuple: bool, out: &mut Vec<(String, bool)>) {
    match ty {
        Type::Tuple(elems) => {
            for elem in elems {
                owned_edge_targets(elem, true, out);
            }
        }
        _ => {
            if let Some(target) = owned_type_name(ty) {
                out.push((target, via_tuple));
            }
        }
    }
}

fn owned_type_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Named { name, .. } => Some(name.clone()),
        // Shared structs participate in the cycle graph the same way Named
        // does — `shared struct A { b: B }` still creates an A → B edge.
        // The shared-vs-mixed cycle classification happens downstream in
        // `dfs_cycle` via `is_shared_type`.
        Type::Shared(name) => Some(name.clone()),
        // ref, mut ref, weak fields don't create ownership edges
        Type::Ref(_) | Type::MutRef(_) | Type::Weak(_) => None,
        // Rc/Arc wrappers behave like the legacy `Type::Named { name: "Rc", … }`
        // form did — the wrapper name has no entry in the user-type graph,
        // so the edge is effectively absent. (Cycle detection via the inner
        // type is out of scope for sub-item 2's behavior-preserving refactor.)
        Type::Rc(_) | Type::Arc(_) => None,
        // Primitives, tuples, arrays, etc. don't create type graph edges
        _ => None,
    }
}

/// Top-level type name (peeling refs/weak), used for `@no_rc` lookup.
fn type_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Named { name, .. } => Some(name.clone()),
        Type::Shared(name) => Some(name.clone()),
        Type::Ref(inner) | Type::MutRef(inner) | Type::Weak(inner) => type_name(inner),
        _ => None,
    }
}

/// One entry in the checker's loop/break-target stack, driving the
/// break-dominance definite-assignment rule for bare `loop`
/// (B-2026-08-17-17). Frames are pushed for every `while` / `while let` /
/// `for` / `loop` (so an UNLABELED `break` resolves to the innermost
/// loop — including a `while` nested inside the `loop` under analysis,
/// which must not count as that `loop`'s exit). Only bare-`loop` frames
/// collect: its body runs at least once, so a binding is initialized
/// after the loop iff EVERY `break` that targets it sees the binding
/// assigned. Labeled-block break targets need no frame — a `break 'blk`
/// never lands in the code immediately after a `loop`, so a label lookup
/// that misses this stack is exactly the "not an exit of any tracked
/// loop" answer.
pub(crate) struct LoopDaFrame {
    pub(crate) label: Option<String>,
    /// `true` for all four loop forms; an unlabeled `break` targets the
    /// innermost frame with this set.
    pub(crate) is_loop: bool,
    /// `true` only for bare `loop` — the one form whose body cannot run
    /// zero times, where break-site states (not a blanket restore)
    /// decide post-loop definite assignment.
    pub(crate) collects: bool,
    /// The bindings that were `Uninit` at loop entry — the only ones the
    /// dominance verdict may promote.
    pub(crate) pre_uninit_keys: Vec<String>,
    /// States of `pre_uninit_keys` captured at each `break` that targets
    /// this frame.
    pub(crate) break_snapshots: Vec<HashMap<String, ValueState>>,
}

impl LoopDaFrame {
    pub(crate) fn non_collecting(label: Option<String>) -> Self {
        LoopDaFrame {
            label,
            is_loop: true,
            collects: false,
            pre_uninit_keys: Vec::new(),
            break_snapshots: Vec::new(),
        }
    }
}

/// B-2026-08-17-17 — post-`loop` definite assignment by break dominance.
/// design.md's DA table accepts `let x: i64; loop { x = 1; break; }
/// println(x);`: an infinite `loop` runs its body at least once, so an
/// assignment that dominates every `break` initializes. The blanket
/// `restore_uninit_after_loop` (kept for `while` / `for`, whose bodies CAN
/// run zero times) over-fired on exactly this shape. The sound rule
/// implemented here: post-loop code is reachable only through `break`s
/// targeting this loop, so each pre-loop-`Uninit` binding takes the JOIN
/// of the break-site states — initialized iff every break saw it
/// assigned, restored to `Uninit` otherwise (`loop { if c { break; }
/// x = 1; break; }` stays rejected). With NO self-targeting break the
/// post-loop code is unreachable and the body-end states stand — a
/// restore there would reject unreachable reads the spec accepts.
/// Only DA is decided here; a body-end `Moved` is the move analysis's
/// business and stands untouched, mirroring `restore_uninit_after_loop`.
pub(crate) fn apply_loop_break_dominance(
    frame: LoopDaFrame,
    pre_uninit: HashMap<String, ValueState>,
    states: &mut HashMap<String, ValueState>,
) {
    if frame.break_snapshots.is_empty() {
        return;
    }
    for (name, original) in pre_uninit {
        // A body-end `Uninit` does not decide: the code after a `loop` is
        // reached only through its breaks, so `loop { if c { x = 1; break; } }`
        // assigns `x` though the body's fall-through path does not
        // (B-2026-11-05-22).
        if matches!(states.get(&name), Some(ValueState::Moved { .. })) {
            continue;
        }
        let mut merged: Option<ValueState> = None;
        let mut all_init = true;
        for snap in &frame.break_snapshots {
            match snap.get(&name) {
                Some(v @ ValueState::Live) | Some(v @ ValueState::InitOnce { .. }) => {
                    merged = Some(match (&merged, v) {
                        (Some(ValueState::Live), _) | (_, ValueState::Live) => ValueState::Live,
                        _ => v.clone(),
                    });
                }
                _ => {
                    all_init = false;
                    break;
                }
            }
        }
        match (all_init, merged) {
            (true, Some(state)) => {
                states.insert(name, state);
            }
            _ => {
                states.insert(name, original);
            }
        }
    }
}

/// Snapshot every binding currently in the Uninit state. Returned map is
/// used by `restore_uninit_after_loop` to revert any same-iteration
/// promotions back to Uninit, preserving the "loop body might run zero
/// times" invariant for definite-assignment.
pub(crate) fn snapshot_uninit(states: &HashMap<String, ValueState>) -> HashMap<String, ValueState> {
    states
        .iter()
        .filter(|(_, s)| matches!(s, ValueState::Uninit { .. }))
        .map(|(n, s)| (n.clone(), s.clone()))
        .collect()
}

/// For each binding that was Uninit before the loop, reset it back to
/// Uninit if the loop body promoted it. Bindings that the loop body
/// transitioned to Moved are left alone — the move side of the existing
/// analysis is preserved, only DA is rolled back.
pub(crate) fn restore_uninit_after_loop(
    pre_uninit: HashMap<String, ValueState>,
    states: &mut HashMap<String, ValueState>,
) {
    for (name, original) in pre_uninit {
        match states.get(&name) {
            Some(ValueState::Uninit { .. }) | Some(ValueState::Moved { .. }) => {}
            _ => {
                states.insert(name, original);
            }
        }
    }
}

/// Apply `branch_states` to `target` for the side-of-an-if / one-arm-of-match
/// case where only one path conditionally consumed values. Round 12.42
/// collapsed the former `MoveKind::BranchMerged` retag — see `merge_states`
/// for the rationale. Any Moved in the branch propagates to the parent
/// unless the parent is already Moved (sequential consume preservation).
pub(crate) fn merge_branch_into(
    target: &mut HashMap<String, ValueState>,
    branch_states: &HashMap<String, ValueState>,
) {
    for (name, state) in branch_states {
        let ValueState::Moved { at } = state else {
            continue;
        };
        if matches!(target.get(name), Some(ValueState::Moved { .. })) {
            continue;
        }
        if !target.contains_key(name) {
            continue;
        }
        target.insert(name.clone(), ValueState::Moved { at: *at });
    }
}

impl OwnershipCheckResult {
    /// B-2026-09-08-10 — the CONSUME SITES that triggered an RC-fallback
    /// promotion, as `(offset, length)` span keys.
    ///
    /// The one signal the interpreter needs and had no path to. It masks a
    /// field out of its base's `Drop` walk whenever it sees `let x = b.f`,
    /// which is right for a MOVE and wrong for a promoted base: there the base
    /// RETAINS the field and the destination takes a COPY, so the base must go
    /// on running that field's body. `Interpreter::new` takes only the program
    /// and the typecheck result, and nothing in `src/interpreter*` referenced
    /// `rc_values` at all, so the interpreter could not tell the two apart.
    ///
    /// Keyed by SPAN rather than by `(function, binding)` because the
    /// interpreter tracks no current-function name, and adding one would mean
    /// threading a key through every call path for a single consumer. The
    /// consume span is exact: `use_classifier` records a place consume against
    /// the ROOT identifier's span, and a `FieldAccess` copies its object's span
    /// verbatim, so `b.f`'s span key and the recorded consume's agree by
    /// construction — the same collision B-2026-08-18-31 documents, relied on
    /// here rather than worked around.
    ///
    /// DELIBERATELY THE CONSUME SITES ONLY, not every projection off a promoted
    /// binding. The interpreter's own comment at the mask site gives the
    /// asymmetry: skipping a mask that WAS needed doubles a `Drop` body, while
    /// keeping one that was not is inert for the shapes this touches. Suppressing
    /// exactly where the ownership pass recorded the promotion is the
    /// under-suppressing direction, which is the safe one.
    pub fn rc_promoted_consume_spans(&self) -> std::collections::HashSet<(usize, usize)> {
        self.rc_values
            .values()
            .flat_map(|per_fn| per_fn.values())
            .map(|e| (e.consume_span.offset, e.consume_span.length))
            .collect()
    }
}

impl OwnershipChecker<'_> {
    /// The use-after-move error for a map assignment's value that reads the
    /// key it moved (`m[key] = key.len()`): the key moves into the map before
    /// the value runs (core semantics §8.2), so the repair computes the value
    /// first (B-2026-11-01-46).
    pub(crate) fn map_assign_key_error(
        &self,
        binding: &str,
        consume: Span,
        other: Span,
    ) -> Option<OwnershipError> {
        let k = self.map_assign_keys.get(&SpanKey::from_span(&consume))?;
        if other.offset < k.value.offset || other.offset >= k.value.offset + k.value.length {
            return None;
        }
        Some(OwnershipError {
            message: format!(
                "value '{binding}' moved here, used again here (moved at line {}:{} as the \
                 key of a map assignment, which moves before the value runs)",
                consume.line, consume.column
            ),
            span: other,
            kind: OwnershipErrorKind::UseAfterMove,
            suggestion: Some(format!(
                "an index assignment evaluates its key before its value (core semantics \
                 §8.2): compute the value first (`{}`)",
                k.hoisted.replace('\n', " ")
            )),
            // The statement's own `;` follows the value, so the edit ends
            // without one; the second line keeps the statement's indent.
            replacement: Some(Box::new(crate::resolver::TextEdit {
                offset: k.stmt.offset,
                length: k.stmt.length,
                replacement: k.hoisted.trim_end_matches(';').replace(
                    '\n',
                    &format!("\n{}", " ".repeat(k.stmt.column.saturating_sub(1))),
                ),
            })),
            consume_span: Some(consume),
        })
    }
}

/// A map index assignment's key (`m[k] = v`), for the use-after-move
/// diagnostic when `v` reads the key it moved (B-2026-11-01-46).
#[derive(Debug, Clone)]
pub(crate) struct MapAssignKey {
    /// The assigned value.
    pub(crate) value: Span,
    /// From the place's start to the value's end.
    pub(crate) stmt: Span,
    /// The statement with its value hoisted into a binding first.
    pub(crate) hoisted: String,
}
