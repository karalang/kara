//! AST → use-kind classification for binding-use positions.
//!
//! Round 12.9 staging step for the formal RC-fallback predicate. The
//! CFG builder (`src/cfg.rs`) defaults every recorded `UseSite` to
//! `UseKind::Read`; the predicate (`src/rc_predicate.rs`) only fires when
//! at least one use of a binding is `UseKind::Consume`. This module walks
//! a function body and produces a `FxHashMap<SpanKey, UseKind>` keyed by
//! the spans of binding-use leaves — `build_cfg_with_classification`
//! consumes that map to tag each `UseSite` correctly.
//!
//! The classification logic mirrors `ownership::check_expr_consuming` /
//! `ownership::check_expr_reading` (design.md § Consume Predicate) without
//! the dataflow / state-tracking machinery: every identifier-leaf is
//! tagged based purely on its syntactic position and the relevant typing
//! context (Copy vs. non-Copy, callee param mode, method receiver mode,
//! whether any match arm binds).
//!
//! ## Out of scope
//!
//! - Once-callable closure call-site consume of the closure binding.
//!   The predicate is flavor-agnostic; flagging once-callable closures
//!   whose call-site is itself a move stays in the legacy pass.
//!
//! Rounds 12.11 / 12.12 closed the trigger-2 / trigger-3 gaps via
//! structural CFG fixes layered on this classifier:
//!
//! - **Trigger 2** (closure capture with outer use): the call walker
//!   propagates `Consuming` through to capture-position identifier
//!   leaves regardless of the surrounding closure-body walk mode, so
//!   the classifier records `Consume`. The CFG places the closure
//!   body in a sibling sink block of the creation point, so a capture
//!   consume and a subsequent outer use are dominance-incomparable.
//!
//! - **Trigger 3** (container store with subsequent use): the
//!   `MethodCall` walker marks each owned (no-`mut`-marker) arg of a
//!   `mut ref self` method call into `Classification.sink_arg_spans`.
//!   The CFG `MethodCall` arm forks those args into a sibling sink
//!   block of the call site, mirroring the closure-body lowering.

use crate::ast::{
    Block, Expr, ExprKind, Function, ImplBlock, ImplItem, Item, ParsedInterpolationPart, Pattern,
    PatternKind, Program, RestPattern, SelfParam, Stmt, StmtKind,
};
use crate::cfg::{Classification, ConsumeOrigin, PlacePath, PlaceSeg, UseKind};
use crate::ownership::{
    collect_callee_param_modes, collect_copy_bounded_type_params, collect_method_param_modes,
    collect_method_self_modes, collect_trait_static_methods, is_copy_type_in_scope,
    lookup_callee_param_modes, OwnershipMode,
};
use crate::resolver::SpanKey;
use crate::typechecker::{Type, TypeCheckResult, VariantTypeInfo};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::{HashMap, HashSet};

/// Whole-program inputs the use-classifier consults but never mutates:
/// method self-modes, free-fn / static-method parameter modes, and
/// unit-variant names. Each is O(program) to build. The ownership pass
/// and the RC predicate both classify *every* function's body, so
/// building these inside `classify_function_body` made the
/// classification step O(functions × program) — the dominant
/// super-linear factor in `ownershipcheck`. Hoist them into a prelude
/// built once per program (`ClassifierPrelude::new`) and borrowed by
/// every per-function `classify_function_body_with` call, restoring an
/// O(program) total over the whole module.
pub struct ClassifierPrelude {
    method_self_modes: FxHashMap<String, SelfParam>,
    callee_param_modes: FxHashMap<String, Vec<OwnershipMode>>,
    trait_static_methods: FxHashMap<String, Vec<String>>,
    method_param_modes: FxHashMap<String, Vec<OwnershipMode>>,
    /// `method_param_modes`' keys by method name.
    method_keys_by_name: FxHashMap<String, Vec<String>>,
    unit_variant_names: HashSet<String>,
    /// The program's constants: each use builds a fresh value, so a use
    /// moves nothing (design.md § Constants, B-2026-11-06-21).
    const_names: HashSet<String>,
    /// `ref name` / `mut ref name` pattern bindings, which move nothing
    /// under the v2 core (§4.6).
    ref_bindings: FxHashSet<SpanKey>,
    /// Bare names bound by this unit's `import` declarations
    /// (B-2026-07-29-16). See the call-arg gate in `walk_expr`.
    imported_names: HashSet<String>,
    /// Per-function `Copy`-bounded generic type-parameter names, keyed by the
    /// function BODY's span — the one thing `classify_function_body_with`
    /// receives that identifies which function it is about to walk.
    ///
    /// B-2026-09-02-19: the classifier decides `Consume` vs `Read` from
    /// `is_copy_type`, so without the enclosing signature's bounds a
    /// `T: Copy` parameter was classified move-only and every rebind of it
    /// produced a use-after-move witness. Keyed rather than global because a
    /// name like `T` is `Copy` only in the function that declares it so —
    /// a program-wide set would silently suppress the real diagnostic in an
    /// unbounded sibling that happens to reuse the letter.
    copy_bounded_type_params: FxHashMap<SpanKey, HashSet<String>>,
    /// Per function body, the parameters that hold an erased function value
    /// by value: `f: own Fn(..)` or `f: escaping Fn(..)` (B-2026-11-04-67).
    erased_fn_params: FxHashMap<SpanKey, HashSet<String>>,
}

impl ClassifierPrelude {
    /// Collect the three whole-program tables once. Reuse the returned
    /// value across every `classify_function_body_with` call for the
    /// same `(program, tc)`.
    pub fn new(program: &Program, tc: &TypeCheckResult) -> Self {
        let method_param_modes = collect_method_param_modes(program);
        let method_keys_by_name = crate::ownership::method_keys_by_name(&method_param_modes);
        ClassifierPrelude {
            method_self_modes: collect_method_self_modes(program),
            callee_param_modes: collect_callee_param_modes(program),
            trait_static_methods: collect_trait_static_methods(program),
            method_param_modes,
            method_keys_by_name,
            unit_variant_names: collect_unit_variant_names(tc),
            const_names: program
                .items
                .iter()
                .filter_map(|i| match i {
                    Item::ConstDecl(c) => Some(c.name.clone()),
                    _ => None,
                })
                .collect(),
            ref_bindings: program.ref_binding_spans.iter().copied().collect(),
            imported_names: collect_imported_names(program),
            copy_bounded_type_params: collect_copy_bounded_type_params_by_body(program),
            erased_fn_params: collect_erased_fn_params_by_body(program),
        }
    }
}

impl ClassifierPrelude {
    /// Give parameter `i` of function `key` the mode `mode`, for a trial run
    /// that asks what its callers would do were it written so
    /// ([`crate::ownership::OwnershipChecker::own_param_keeps_callers`]).
    pub(crate) fn set_param_mode(
        &mut self,
        key: &str,
        i: usize,
        method: bool,
        mode: OwnershipMode,
    ) {
        let table = if method {
            &mut self.method_param_modes
        } else {
            &mut self.callee_param_modes
        };
        if let Some(slot) = table.get_mut(key).and_then(|v| v.get_mut(i)) {
            *slot = mode;
        }
    }
}

/// Map each function body's span to the `Copy`-bounded generic type-parameter
/// names in scope for it, merging an enclosing `impl` block's parameters with
/// the method's own. Mirrors `OwnershipChecker::check_function`'s walk so the
/// two phases answer `is_copy_type` identically. B-2026-09-02-19.
/// A function type, or a tuple or fixed array with one among its parts: the
/// shapes whose value moves when a function value in it is erased
/// (design.md § Escaping function values). A tuple holding an erased function
/// value was judged by its parts, all `Copy` to the structural rule, so
/// `let s = a;` copied it and check passed a reuse the build's move check
/// refuses (B-2026-11-20-99).
pub(crate) fn holds_fn_value(ty: &Type) -> bool {
    match ty {
        Type::Function { .. } => true,
        Type::Tuple(parts) => parts.iter().any(holds_fn_value),
        Type::Array { element, .. } => holds_fn_value(element),
        _ => false,
    }
}

/// `ty` is a `shared` handle (`top`), or `Copy` (a part, `!top`), or an
/// `Option` / `Result` / tuple whose parts all are and one is a handle:
/// a value passed by counting rather than moved.
pub(crate) fn type_counts_or_copies(
    ty: &Type,
    tc: &crate::typechecker::TypeCheckResult,
    is_copy: &dyn Fn(&Type) -> bool,
    top: bool,
) -> bool {
    let shared = |name: &str| {
        tc.struct_info.get(name).is_some_and(|i| i.is_shared)
            || tc.enum_info.get(name).is_some_and(|i| i.is_shared)
    };
    let parts = |ps: &[Type]| {
        !ps.is_empty()
            && ps
                .iter()
                .all(|a| type_counts_or_copies(a, tc, is_copy, false))
            && ps
                .iter()
                .any(|a| type_counts_or_copies(a, tc, is_copy, true))
    };
    match ty {
        Type::Shared(_) | Type::Rc(_) | Type::Arc(_) => true,
        Type::Named { name, args } if args.is_empty() && shared(name) => true,
        Type::Named { name, args } if matches!(name.as_str(), "Option" | "Result") => parts(args),
        Type::Tuple(ps) => parts(ps),
        other => !top && is_copy(other),
    }
}

/// design.md § Escaping function values: a value of a function type is
/// move-only. A parameter holds one by value when it is `own` or `escaping`;
/// a bare function-typed parameter is a borrow (B-2026-11-04-67).
fn collect_erased_fn_params_by_body(program: &Program) -> FxHashMap<SpanKey, HashSet<String>> {
    let mut out: FxHashMap<SpanKey, HashSet<String>> = FxHashMap::default();
    let mut record = |f: &Function| {
        let names: HashSet<String> = f
            .params
            .iter()
            .filter(|p| {
                matches!(p.ty.kind, crate::ast::TypeKind::FnType { .. })
                    && (p.is_own
                        || program
                            .escaping_fn_types
                            .contains(&SpanKey::from_span(&p.ty.span)))
            })
            .filter_map(|p| p.name().map(str::to_string))
            .collect();
        if !names.is_empty() {
            out.insert(SpanKey::from_span(&f.body.span), names);
        }
    };
    for item in &program.items {
        match item {
            Item::Function(f) => record(f),
            Item::ImplBlock(imp) => {
                for it in &imp.items {
                    if let ImplItem::Method(method) = it {
                        record(method);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn collect_copy_bounded_type_params_by_body(
    program: &Program,
) -> FxHashMap<SpanKey, HashSet<String>> {
    let mut out: FxHashMap<SpanKey, HashSet<String>> = FxHashMap::default();
    let mut record = |f: &Function, outer: Option<&ImplBlock>| {
        let mut names = HashSet::new();
        if let Some(imp) = outer {
            collect_copy_bounded_type_params(&imp.generic_params, &imp.where_clause, &mut names);
        }
        collect_copy_bounded_type_params(&f.generic_params, &f.where_clause, &mut names);
        if !names.is_empty() {
            out.insert(SpanKey::from_span(&f.body.span), names);
        }
    };
    for item in &program.items {
        match item {
            Item::Function(f) => record(f, None),
            Item::ImplBlock(imp) => {
                for it in &imp.items {
                    if let ImplItem::Method(method) = it {
                        record(method, Some(imp));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Bare names this unit `import`s, aliases included (the ALIAS is what the
/// body writes, so that is the name to record). Used to tell an imported free
/// function — whose signature lives in another module and so has no
/// `callee_param_modes` entry under single-file `karac check` — from a
/// function-typed local whose absence from that table means something else
/// entirely. B-2026-07-29-16.
pub(crate) fn collect_imported_names_pub(program: &Program) -> HashSet<String> {
    collect_imported_names(program)
}

fn collect_imported_names(program: &Program) -> HashSet<String> {
    let mut out = HashSet::new();
    for item in &program.items {
        if let Item::Import(imp) = item {
            for ii in &imp.items {
                out.insert(ii.alias.clone().unwrap_or_else(|| ii.name.clone()));
            }
        }
    }
    out
}

/// Classify every binding-use leaf within `body` as `Read` or `Consume`,
/// and identify `mut ref self` method-call args whose value-expressions
/// must be lowered into sibling sink blocks (round 12.12 trigger-3).
///
/// Returns a `Classification` consumed by `build_cfg_with_classification`.
/// Spans not present in `kinds` default to `Read`; spans not present in
/// `sink_arg_spans` are lowered inline.
///
/// Convenience entry point that builds a fresh [`ClassifierPrelude`] for
/// the single call. Hot paths that classify many functions of the same
/// program should build the prelude once and call
/// [`classify_function_body_with`] to avoid rebuilding the whole-program
/// tables per function.
pub fn classify_function_body(
    program: &Program,
    tc: &TypeCheckResult,
    body: &Block,
    param_types: HashMap<String, Type>,
) -> Classification {
    let prelude = ClassifierPrelude::new(program, tc);
    classify_function_body_with(&prelude, tc, body, param_types)
}

/// Classify `body` against a pre-built [`ClassifierPrelude`]. Identical
/// to [`classify_function_body`] but reuses the caller's whole-program
/// tables instead of recollecting them.
pub fn classify_function_body_with(
    prelude: &ClassifierPrelude,
    tc: &TypeCheckResult,
    body: &Block,
    param_types: HashMap<String, Type>,
) -> Classification {
    // B-2026-08-15-32 — a parameter DECLARED `OnceFn(...)` is once-callable,
    // and calling it twice is the one thing that annotation exists to forbid.
    //
    // `once_callable_closures` was populated only at `let` bindings, by
    // INFERRING once-ness from a closure body the walker can see. A parameter
    // has no body here — its once-ness is declared, in the signature — so
    // `fn run(g: OnceFn()) { g(); g(); }` passed clean while the identical
    // local was reported. The two halves of once-callability (inferred for
    // locals, declared for params) had only the first wired up.
    //
    // Seeded from `param_types`, which carries `Type::OnceFunction` for such a
    // parameter since B-2026-08-15-29 taught `param_types_for_function` to
    // recover a function-typed param's annotation. `Type::Function` is
    // deliberately NOT seeded: a repeatable closure may be called any number
    // of times, which is the whole distinction between the two types.
    let once_callable_closures: HashSet<String> = param_types
        .iter()
        .filter(|(_, ty)| matches!(ty, Type::OnceFunction { .. }))
        .map(|(name, _)| name.clone())
        .collect();
    let mut classifier = UseClassifier {
        tc,
        method_self_modes: &prelude.method_self_modes,
        callee_param_modes: &prelude.callee_param_modes,
        trait_static_methods: &prelude.trait_static_methods,
        method_param_modes: &prelude.method_param_modes,
        method_keys_by_name: &prelude.method_keys_by_name,
        unit_variant_names: &prelude.unit_variant_names,
        const_names: &prelude.const_names,
        ref_bindings: &prelude.ref_bindings,
        imported_names: &prelude.imported_names,
        copy_bounded_type_params: prelude
            .copy_bounded_type_params
            .get(&SpanKey::from_span(&body.span))
            .cloned()
            .unwrap_or_default(),
        erased_fns: prelude
            .erased_fn_params
            .get(&SpanKey::from_span(&body.span))
            .cloned()
            .unwrap_or_default(),
        param_types,
        local_types: HashMap::new(),
        classification: Classification::default(),
        consume_origin_ctx: ConsumeOrigin::Direct,
        once_callable_closures,
        closure_span_stack: Vec::new(),
        closure_local_stack: Vec::new(),
        escaping_closure_depth: 0,
        borrow_escaping_depth: 0,
        escaping_closure_flags: Vec::new(),
        copy_field_read: false,
        task_moved_captures: Vec::new(),
        arm_consumed_names: Vec::new(),
    };
    classifier.walk_block(body, Mode::Reading);
    if let Some(tail) = &body.final_expr {
        classifier.walk_core_tail(tail);
    }
    classifier.classification
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum Mode {
    Reading,
    Consuming,
}

struct UseClassifier<'a> {
    tc: &'a TypeCheckResult,
    method_self_modes: &'a FxHashMap<String, SelfParam>,
    callee_param_modes: &'a FxHashMap<String, Vec<OwnershipMode>>,
    trait_static_methods: &'a FxHashMap<String, Vec<String>>,
    method_param_modes: &'a FxHashMap<String, Vec<OwnershipMode>>,
    method_keys_by_name: &'a FxHashMap<String, Vec<String>>,
    unit_variant_names: &'a HashSet<String>,
    const_names: &'a HashSet<String>,
    ref_bindings: &'a FxHashSet<SpanKey>,
    imported_names: &'a HashSet<String>,
    param_types: HashMap<String, Type>,
    /// The enclosing function's `Copy`-bounded generic type parameters — see
    /// `ClassifierPrelude::copy_bounded_type_params` (B-2026-09-02-19).
    copy_bounded_type_params: HashSet<String>,
    /// Bindings holding an erased function value, which is move-only
    /// (design.md § Escaping function values; B-2026-11-04-67): an `own` or
    /// `escaping` function parameter, or a local bound from anything but a
    /// closure literal, a function name or another copyable function value.
    /// `Type::Function` does not say which, so it is tracked by name.
    erased_fns: HashSet<String>,
    /// Round 12.18: name-keyed types for `let`-bound locals,
    /// populated as the walker enters each `let pat = value;` and
    /// consulted by `classify_identifier` before falling back to the
    /// span-keyed `tc.expr_types`. Sidesteps the parser's
    /// `MethodCall.span == receiver.span` aliasing for projection
    /// receivers like `c.inner.unwrap()` — the c identifier's span
    /// is then the SAME SpanKey the typechecker writes the method's
    /// return type to, so a span-only lookup returns the wrong
    /// type. The name-keyed map mirrors `OwnershipChecker::binding_types`.
    local_types: HashMap<String, Type>,
    classification: Classification,
    /// Origin tag stamped on each Consume identifier-leaf recorded
    /// while this context is active. Default `Direct`; the closure-body
    /// walker swaps in `ClosureCapture` and the `mut ref self` sink-arg
    /// walker swaps in `ContainerStore`, each with save/restore around
    /// the inner walk so nested scopes don't leak the tag outward.
    consume_origin_ctx: ConsumeOrigin,
    /// Round 12.20: name-keyed set of bindings that hold a closure
    /// value whose body consumes at least one captured outer binding
    /// (i.e. the closure is "once-callable" — invoking it consumes
    /// the closure value via the captured-by-ownership semantics).
    /// Populated when a `let p = closure_expr` produces at least one
    /// `ClosureCapture`-tagged consume during the body walk. Consumed
    /// by the `Call` arm to tag a once-callable closure binding's
    /// call-site as `UseKind::Consume` so the UAM predicate fires on
    /// `f(); f();` shapes — mirrors `OwnershipChecker::once_callable_closures`.
    once_callable_closures: HashSet<String>,
    /// Phase-7-codegen.md line 45 — stack of currently-active closure
    /// expression `SpanKey`s. Pushed on entry to a `Closure { body, .. }`
    /// arm and popped on exit. The innermost entry is the closure whose
    /// `closure_capture_consumes` row each Consume identifier-leaf
    /// inside the body contributes to.
    closure_span_stack: Vec<SpanKey>,
    /// B-2026-07-15-14 — stack of the binding names LOCAL to each currently-
    /// open closure body: its own params, plus any `let` declared inside it.
    /// Consuming one of these is a fresh-per-call move of a closure-local
    /// value, NOT a capture of an outer binding, so it must not be tagged
    /// `ClosureCapture` (which would falsely mark the closure once-callable —
    /// a `|s: String| buf.push_str(s)` whose non-Copy param `s` is consumed by
    /// the mutator's by-value arg was rejected on a second call, while the
    /// `|x: i64| acc.push(x)` twin passed only because `i64` is Copy and never
    /// consumed). Pushed on entry to a `Closure` arm, popped on exit.
    closure_local_stack: Vec<HashSet<String>>,
    /// v2 core §9.3: how many enclosing closure bodies being walked belong to
    /// an ESCAPING closure. Inside one, every outer binding the body names is
    /// captured by move, so its leaf is classified as a consume.
    escaping_closure_depth: u32,
    /// The closures counted in `escaping_closure_depth` that escape further
    /// than another closure's result.
    borrow_escaping_depth: u32,
    /// Whether each closure on `closure_span_stack` escapes.
    escaping_closure_flags: Vec<bool>,
    /// The place `walk_place` is walking is one `Copy` field of its root
    /// (`v.id`), read: a by-move capture copies it (B-2026-11-19-97).
    copy_field_read: bool,
    /// v2 core §9.1/§9.5: for each enclosing `TaskGroup.spawn` closure, the
    /// places it takes by move because they drop before the group.
    task_moved_captures: Vec<Vec<String>>,
    /// B-2026-08-30-10 — stack of the binding names CONSUMED inside each
    /// currently-open `match` arm body. One frame is pushed per arm; every
    /// `Consume` identifier-leaf recorded while frames are open adds its name
    /// to ALL of them, so a consume inside a nested arm still counts for the
    /// enclosing one. The `Match` walker pops each frame and asks whether the
    /// arm actually moved anything it BOUND — which is what decides whether the
    /// scrutinee was consumed. See the `Match` arm for why the question is
    /// asked that way.
    arm_consumed_names: Vec<HashSet<String>>,
}

impl<'a> UseClassifier<'a> {
    /// The key of the user operator impl the expression at `span` calls:
    /// the impl's own `Type.method#k` when its type has two impls of the
    /// trait (B-2026-10-29-46), else `Type.method`.
    fn operator_key(&self, span: &crate::token::Span) -> Option<&'a str> {
        let at = SpanKey::from_span(span);
        self.tc
            .user_operator_impls
            .get(&at)
            .or_else(|| self.tc.user_operator_calls.get(&at))
            .map(String::as_str)
    }

    /// Match-ergonomics gate: `true` iff `expr`'s static type is
    /// `ref T` / `mut ref T`. The match scrutinee classifier consults
    /// this to demote `Consuming` to `Reading` when the scrutinee is
    /// a borrow — under such scrutinees, arm bindings borrow (the
    /// typechecker wraps their types via
    /// `ScrutineeMode::wrap_binding_ty`), so the scrutinee itself is
    /// never moved (design.md § Match Arm Binding Modes). Falls back
    /// to `param_types` / `local_types` when the span lookup misses,
    /// matching the same lookup chain used in `classify_identifier`.
    /// v2 core §4.6: does a by-value binding in this scrutinee's pattern
    /// move a part out of it? The typechecker records it, under the strict
    /// commands only.
    fn core_pattern_moves(&self, scrutinee: &Expr) -> bool {
        crate::ownership::core_rules()
            && (self
                .tc
                .core_moving_scrutinees
                .contains_key(&SpanKey::from_span(&scrutinee.span))
                || builds_a_temporary(scrutinee))
    }

    fn is_borrow_typed_expr(&self, expr: &Expr) -> bool {
        let ty = self
            .tc
            .expr_type(expr)
            .cloned()
            .or_else(|| match &expr.kind {
                ExprKind::Identifier(name) => self
                    .param_types
                    .get(name)
                    .or_else(|| self.local_types.get(name))
                    .cloned(),
                _ => None,
            });
        matches!(ty, Some(Type::Ref(_)) | Some(Type::MutRef(_)))
    }

    /// Walk one element of an aggregate literal (a struct field, a tuple
    /// or collection element): a borrow-typed element is a lend of its
    /// place, not a move of it, as the ownership walker's copy gate on a
    /// `ref` type already has it. `H { log: l }` for `log: ref Vec[i64]`
    /// inside a closure captured `l` by move without this, though the
    /// same literal outside a closure borrows (B-2026-12-04-61).
    fn walk_aggregate_element(&mut self, expr: &Expr, mode: Mode, slot: Option<&Type>) {
        let lent = matches!(slot, Some(Type::Ref(_)) | Some(Type::MutRef(_)))
            || self.is_borrow_typed_expr(expr);
        let mode = if lent { Mode::Reading } else { mode };
        self.walk_expr(expr, mode);
    }

    /// The element type an aggregate literal's recorded type gives its
    /// elements (`Vec[ref T]`'s `ref T`), for [`Self::walk_aggregate_element`].
    fn aggregate_element_type(&self, expr: &Expr) -> Option<Type> {
        match self.tc.expr_type(expr)? {
            Type::Named { args, .. } if args.len() == 1 => Some(args[0].clone()),
            Type::Array { element, .. } => Some((**element).clone()),
            Type::Slice { element, .. } => Some((**element).clone()),
            _ => None,
        }
    }

    /// The local `value` a destructuring pattern takes `parts` out of
    /// ([`crate::ownership::core_pattern_parts`]): each moving part is a
    /// consume of its place and each `ref` part a read, so a later use of a
    /// part the pattern left is not a use after move (core §3.6,
    /// B-2026-11-25-45). The first moving part is walked as the projection
    /// it is; the rest ride on the root leaf as extra uses. `mode` is the
    /// whole value's mode, the fallback when no place can be spelled.
    fn walk_pattern_parts(&mut self, value: &Expr, mut parts: Vec<(PlacePath, bool)>, mode: Mode) {
        let first = parts.iter().position(|(_, moves)| *moves).unwrap_or(0);
        let (path, _) = parts.remove(first);
        let Some(place) = crate::ownership::place_expr(value, &path) else {
            return self.walk_expr(value, mode);
        };
        self.walk_expr(&place, Mode::Consuming);
        self.classification
            .core_pattern_part_roots
            .insert(SpanKey::from_span(&value.span));
        if parts.is_empty() {
            return;
        }
        let extra = parts
            .into_iter()
            .map(|(path, moves)| {
                let kind = if moves {
                    UseKind::Consume
                } else {
                    UseKind::Read
                };
                (kind, path)
            })
            .collect();
        self.classification
            .extra_uses
            .insert(SpanKey::from_span(&value.span), extra);
    }

    fn record(&mut self, span: &crate::token::Span, kind: UseKind) {
        self.record_named(span, kind, None);
    }

    /// [`record`] with the consumed identifier's NAME (when the leaf is a bare
    /// identifier), so a consume of a closure-LOCAL binding (the closure's own
    /// param / an inner `let`) is not stamped `ClosureCapture` — that origin
    /// drives the once-callable classification, and consuming a fresh local is
    /// not a capture of an outer binding (B-2026-07-15-14).
    fn record_named(&mut self, span: &crate::token::Span, kind: UseKind, name: Option<&str>) {
        let key = SpanKey::from_span(span);
        self.classification.kinds.insert(key, kind);
        // B-2026-08-30-10 — feed the open `match`-arm frames. Every identifier
        // leaf reaches here with its name, so this sees exactly the consumes
        // the rest of the pass sees; deriving the arm's escape answer from the
        // classifier's OWN notion of a consume is what keeps the two from
        // drifting as new consuming positions are added.
        if kind == UseKind::Consume && !self.arm_consumed_names.is_empty() {
            if let Some(n) = name {
                for frame in &mut self.arm_consumed_names {
                    frame.insert(n.to_string());
                }
            }
        }
        if kind == UseKind::Consume && self.consume_origin_ctx != ConsumeOrigin::Direct {
            if self.consume_origin_ctx == ConsumeOrigin::ClosureCapture
                && name.is_some_and(|n| self.is_own_closure_local(n))
            {
                return;
            }
            self.classification
                .consume_origins
                .insert(key, self.consume_origin_ctx);
        }
    }

    /// Whether `name` is a binding local to any currently-open closure body
    /// (its param or an inner `let`) — see `closure_local_stack`.
    /// v2 core §9.3: an escaping closure captures every place by move, so a
    /// place it uses from behind a borrow (a `ref` or bare parameter, a `ref`
    /// local) that is neither `Copy` nor a counted handle would move out of
    /// the borrow (§3.7). `|x| x + p.n` copies `p.n`; `size(p)` and
    /// `p.s.len()` capture `p` and `p.s` (B-2026-10-25-20).
    fn note_escaping_borrow_capture(&mut self, place: &Expr) {
        // A closure that escapes only as another closure's result copies a
        // reference whose borrow MIR keeps checking where that result lives
        // (B-2026-10-24-9); a closure escaping further cannot keep it.
        if self.borrow_escaping_depth == 0 || !crate::ownership::core_rules() {
            return;
        }
        let mut root = place;
        let mut text = Vec::new();
        loop {
            match &root.kind {
                ExprKind::FieldAccess { object, field } => {
                    text.push(field.clone());
                    root = object;
                }
                ExprKind::TupleIndex { object, index } => {
                    text.push(index.to_string());
                    root = object;
                }
                _ => break,
            }
        }
        let name = match &root.kind {
            ExprKind::Identifier(n) => n.as_str(),
            ExprKind::SelfValue => "self",
            _ => return,
        };
        if self.is_closure_local(name) {
            return;
        }
        let Some(Type::Ref(inner) | Type::MutRef(inner)) = self
            .param_types
            .get(name)
            .or_else(|| self.local_types.get(name))
            .or_else(|| self.tc.node_types.get(&root.id).map(|(t, _)| t))
        else {
            return;
        };
        let mut ty = if text.is_empty() {
            Some(&**inner)
        } else {
            self.tc
                .node_types
                .get(&place.id)
                .map(|(t, _)| t)
                .or_else(|| self.tc.expr_type(place))
        };
        while let Some(Type::Ref(t) | Type::MutRef(t)) = ty {
            ty = Some(t);
        }
        let Some(ty) = ty else { return };
        if matches!(ty, Type::Error | Type::TypeVar(_) | Type::Function { .. })
            || self.is_copy_type(ty)
            || type_counts_or_copies(ty, self.tc, &|t| self.is_copy_type(t), true)
        {
            return;
        }
        text.push(name.to_string());
        text.reverse();
        self.classification
            .core_escaping_borrow_captures
            .push((place.span, text.join(".")));
    }

    /// v2 core §9.1: a closure that captures by move and reads only a
    /// `Copy` field of a binding (`hs.push(|| v.id)`) copies that field, so
    /// the binding is not moved, whether or not its type has a `Drop` body;
    /// the MIR builder copies just the field into the environment
    /// (B-2026-11-19-97). Reading a `Copy` field moves nothing otherwise, so
    /// only a by-move capture's consume is turned back into a read, which
    /// the CFG places where the closure is made.
    fn copied_field_capture(&mut self, kind: UseKind, span: &crate::token::Span) -> UseKind {
        if kind != UseKind::Consume || !self.copy_field_read {
            return kind;
        }
        let key = SpanKey::from_span(span);
        if self.classification.core_capture_scopes.contains_key(&key) {
            self.classification.core_capture_copies.insert(key);
        }
        UseKind::Read
    }

    /// Whether the local or parameter `name`'s own type has a `Drop` body.
    fn has_own_drop_body(&self, name: &str) -> bool {
        matches!(
            self.param_types.get(name).or_else(|| self.local_types.get(name)),
            Some(Type::Named { name: ty, .. }) if self.tc.drop_method_keys.contains_key(ty)
        )
    }

    fn is_closure_local(&self, name: &str) -> bool {
        self.closure_local_stack.iter().any(|s| s.contains(name))
    }

    /// Whether `name` is a binding of the innermost open closure body. A
    /// local of an enclosing closure's body is a capture of this one: a
    /// consume of it moves it in, as a consume of a function's local does
    /// in a closure made in the function (B-2026-11-27-66).
    fn is_own_closure_local(&self, name: &str) -> bool {
        self.closure_local_stack
            .last()
            .is_some_and(|s| s.contains(name))
    }

    /// Phase-7-codegen.md line 45 — when an identifier-leaf is
    /// recorded as `Consume` while walking inside a closure body
    /// (`consume_origin_ctx == ClosureCapture`), record the
    /// `(closure_expr_span, binding_name → leaf_span)` mapping so the
    /// ownership pass's closure-capture-mode classifier can decide
    /// `Own` mode without consulting the legacy state machine's post-
    /// walk `ValueState::Moved` table. First-seen wins (`or_insert`)
    /// so the recorded span identifies the earliest consume site for
    /// each binding — same shape K2's error diagnostic wants.
    fn record_closure_capture_consume(
        &mut self,
        binding: &str,
        kind: UseKind,
        span: &crate::token::Span,
    ) {
        if kind != UseKind::Consume {
            return;
        }
        if self.consume_origin_ctx != ConsumeOrigin::ClosureCapture {
            return;
        }
        // A consume of the closure's OWN param / inner local is a fresh move,
        // not a capture — don't record it for the ownership-pass capture
        // classifier either (B-2026-07-15-14).
        if self.is_own_closure_local(binding) {
            return;
        }
        let closure_key = match self.closure_span_stack.last() {
            Some(k) => *k,
            None => return,
        };
        self.classification
            .closure_capture_consumes
            .entry(closure_key)
            .or_default()
            .entry(binding.to_string())
            .or_insert_with(|| *span);
    }

    fn mark_sink_arg(&mut self, span: &crate::token::Span) {
        self.classification
            .sink_arg_spans
            .insert(SpanKey::from_span(span));
    }

    fn walk_block(&mut self, block: &Block, terminal_mode: Mode) {
        // B-2026-10-18-7 — a block's `let`s go out of scope with it, so a
        // later binding of the same name does not read their types.
        let outer = (!block.stmts.is_empty()).then(|| self.local_types.clone());
        for stmt in &block.stmts {
            self.walk_stmt(stmt);
        }
        if let Some(final_expr) = &block.final_expr {
            // A tail `if`'s condition, like a statement `if`'s, runs before
            // either branch (B-2026-11-07-4).
            if let ExprKind::If { condition, .. } = &final_expr.kind {
                if self.closure_span_stack.is_empty() {
                    self.record_chain_closures(
                        condition,
                        (condition.span.offset, condition.span.length),
                    );
                }
            }
            self.walk_expr(final_expr, terminal_mode);
        }
        if let Some(outer) = outer {
            self.local_types = outer;
        }
    }

    /// B-2026-10-18-7 — pattern bindings (a `for`, `match` arm, `if let`,
    /// `while let`, closure parameter) shadow any local of the same name for
    /// their scope, so their uses read the type the checker gave them at the
    /// use rather than that local's. Returns what to put back.
    fn shadow_locals(&mut self, names: &[String]) -> Vec<(String, Option<Type>)> {
        names
            .iter()
            .map(|n| (n.clone(), self.local_types.remove(n)))
            .collect()
    }

    fn unshadow_locals(&mut self, shadowed: Vec<(String, Option<Type>)>) {
        for (n, prev) in shadowed {
            match prev {
                Some(t) => self.local_types.insert(n, t),
                None => self.local_types.remove(&n),
            };
        }
    }

    /// B-2026-10-29-43: record the closure literals handed to a method of a
    /// function-level statement's receiver chain
    /// (`let n = h.iter().filter(|u| ..).count();`), or as a non-escaping
    /// argument of the named function at its root (`run(|| ..)`,
    /// B-2026-10-31-13), when nothing the
    /// statement leaves behind can hold them: its value (a `let`'s; an
    /// expression statement's drops at the `;`) and the chain's root receiver
    /// have types that hold no closure. The methods take the closure as a
    /// non-escaping parameter or as a value of the adaptor they return, so it
    /// lives at most as long as the chain's temporaries.
    fn record_statement_closures(&mut self, stmt: &Stmt) {
        // A statement in a closure's body is recorded too: its chain's
        // closures run within it as a function's do, which is what the
        // predicate needs for a local of that body (B-2026-11-27-66). For a
        // binding the outer closure captures, the body's sites all act at
        // that closure's calls, and an inner closure is no site's owner.
        // The statement's extent the closures run within: a `let ... else`
        // evaluates its value first, so its `else` block, which may move
        // what they read, lies after them (kata 1053's
        // `let Some(i) = r.find(|k| v[k] > 2) else { return v; }`).
        let mut extent = (stmt.span.offset, stmt.span.length);
        let value = match &stmt.kind {
            StmtKind::Let { value, .. } => {
                if !self.statement_value_ends(value) {
                    return;
                }
                value
            }
            StmtKind::LetElse {
                value, else_block, ..
            } => {
                if !self.statement_value_ends(value) || else_block.span.offset <= stmt.span.offset {
                    return;
                }
                extent.1 = else_block.span.offset - stmt.span.offset;
                value
            }
            // An assignment's value is over by the statement's end as a
            // `let`'s is (`n = xs.iter().filter(|v| seen.contains(v))
            // .count();`, B-2026-11-19-36).
            StmtKind::Assign { value, .. } | StmtKind::CompoundAssign { value, .. } => {
                if !self.statement_value_ends(value) {
                    return;
                }
                value
            }
            // An `if`'s condition runs before either branch, so a branch
            // that moves what the condition's closures read lies after them
            // (`if ps.iter().any(|p| p.name == name) { .. } Ok(P { name })`,
            // B-2026-11-07-4).
            StmtKind::Expr(e) => match &e.kind {
                ExprKind::If { condition, .. } => {
                    extent = (condition.span.offset, condition.span.length);
                    condition
                }
                _ => e,
            },
            _ => return,
        };
        self.record_chain_closures(value, extent);
    }

    /// Whether a statement's value can hold none of its chain's closures
    /// past the statement. A value that failed to type is already reported,
    /// and nothing runs: reading its closures as outliving the statement
    /// only added a cascade, a "moved inside a loop" whose machine fix
    /// cloned what a filter closure borrowed (B-2026-11-19-88).
    fn statement_value_ends(&self, value: &Expr) -> bool {
        self.tc.expr_type(value).is_some_and(|t| {
            matches!(t, Type::Error) || holds_no_closure_in(t, Some(self.tc), &mut Vec::new(), &[])
        })
    }

    /// The closure literals of `value`'s receiver chain (or of the named
    /// function call at its root), which run within `extent`; see
    /// [`Self::record_statement_closures`].
    fn record_chain_closures(&mut self, value: &Expr, extent: (usize, usize)) {
        // An `if`'s value is one of its branches' tails, each evaluated
        // within the statement (`let a = if t == f { n } else {
        // xs.iter().map(|m| best[m]).min() };`, kata 818): their chains'
        // closures run within it too (B-2026-11-27-66).
        if let ExprKind::If {
            then_block,
            else_branch,
            ..
        } = &value.kind
        {
            if let Some(tail) = &then_block.final_expr {
                self.record_chain_closures(tail, extent);
            }
            match else_branch.as_deref() {
                Some(
                    e @ Expr {
                        kind: ExprKind::If { .. },
                        ..
                    },
                ) => self.record_chain_closures(e, extent),
                Some(Expr {
                    kind: ExprKind::Block(b),
                    ..
                }) => {
                    if let Some(tail) = &b.final_expr {
                        self.record_chain_closures(tail, extent);
                    }
                }
                _ => {}
            }
            return;
        }
        let mut found = Vec::new();
        if !self.chain_closures(value, &mut found) {
            return;
        }
        for k in found {
            self.classification.statement_closures.insert(k, extent);
        }
    }

    /// Collects into `found` the closure literals of `value`'s receiver
    /// chain and of the named function call at its root, and of the calls
    /// nested in that call's arguments (`show(twice(|| s.len()))`: the inner
    /// call runs its closure, if at all, before it returns, and hands on a
    /// result that holds none). False, collecting nothing, when what the
    /// chain leaves behind could hold one.
    fn chain_closures(&self, value: &Expr, found: &mut Vec<SpanKey>) -> bool {
        let mut local = Vec::new();
        let mut e = value;
        loop {
            match &e.kind {
                ExprKind::MethodCall { object, args, .. } => {
                    for a in args {
                        if matches!(a.value.kind, ExprKind::Closure { .. }) {
                            local.push(SpanKey::from_span(&a.value.span));
                        }
                    }
                    e = object;
                }
                // A `?` in the chain (`half(n).map_err(|_| bad.clone())?`)
                // returns early or passes the value on; either way the
                // closures before it have run (B-2026-11-06-36).
                ExprKind::Question(inner) => e = inner,
                _ => break,
            }
        }
        // A named function's call (`run(|| ..)`, `with_provider[R](p, || ..)`)
        // calls a closure literal it takes as a non-escaping parameter, if at
        // all, before it returns (core semantics §9.3, B-2026-10-31-13).
        if let ExprKind::Call { callee, args } = &e.kind {
            if crate::ownership::callee_param_modes_key(callee).is_some() {
                for a in args {
                    let k = SpanKey::from_span(&a.value.span);
                    if matches!(a.value.kind, ExprKind::Closure { .. }) {
                        if !self.tc.core_escaping_closures.contains(&k) {
                            local.push(k);
                        }
                    } else if matches!(
                        a.value.kind,
                        ExprKind::Call { .. } | ExprKind::MethodCall { .. } | ExprKind::Question(_)
                    ) && self.tc.expr_type(&a.value).is_some_and(|t| {
                        holds_no_closure_in(t, Some(self.tc), &mut Vec::new(), &[])
                    }) {
                        // An argument that is itself a call's result
                        // (B-2026-11-19-113).
                        self.chain_closures(&a.value, &mut local);
                    }
                }
            }
        }
        if local.is_empty()
            || matches!(e.kind, ExprKind::MethodCall { .. })
            || !self
                .tc
                .expr_type(e)
                .is_some_and(|t| holds_no_closure_in(t, Some(self.tc), &mut Vec::new(), &[]))
        {
            return false;
        }
        found.extend(local);
        true
    }

    fn walk_stmt(&mut self, stmt: &Stmt) {
        self.record_statement_closures(stmt);
        match &stmt.kind {
            StmtKind::MultiAssign { .. } => unreachable!(
                "StmtKind::MultiAssign is removed by the desugar pass before reaching this phase"
            ),
            StmtKind::Let {
                pattern, ty, value, ..
            } => {
                // Round 12.18: record the local's type by name BEFORE
                // walking the value, using the value-span (which is
                // unaliased — only `MethodCall.span == receiver.span`
                // is, and the value's span is the value's own span).
                // Mirrors `OwnershipChecker::binding_types` population
                // at the let-RHS site so subsequent identifier-leaves
                // have a name-keyed type to fall back on when their
                // span lookup would alias.
                // A value coerced into a `dyn` slot binds the `dyn`
                // (`let_value_type`, B-2026-11-24-20).
                if let Some(rhs_ty) = self.tc.let_value_type(value) {
                    // Decompose a tuple destructure field-by-field so each
                    // binding gets its OWN type, not the whole tuple's. Without
                    // this, `let (n, s) = f()` where `f -> (i64, String)` maps
                    // `n` to the tuple type `(i64, String)` — non-Copy because
                    // of the String sibling — so reads of the Copy `n` in a
                    // consuming position are misclassified as `Consume` and the
                    // UAM predicate fires a spurious "value 'n' moved … used
                    // again" (B-2026-06-14-27).
                    let rhs_ty = rhs_ty.clone();
                    self.assign_binding_types(pattern, &rhs_ty);
                }
                // B-2026-07-15-14 — a `let` declared INSIDE a closure body is a
                // closure-local binding; consuming it later is a fresh move, not
                // a capture. No-op at function scope (empty stack), so an outer
                // `let name = closure` is unaffected.
                if let Some(locals) = self.closure_local_stack.last_mut() {
                    for n in pattern.binding_names() {
                        locals.insert(n);
                    }
                }
                // Round 12.20: detect once-callable closure bindings.
                // A closure RHS that produces at least one
                // `ClosureCapture`-tagged consume during the body walk
                // captured at least one outer non-Copy binding by
                // ownership; the closure value is therefore once-
                // callable. We snapshot the count of `ClosureCapture`
                // origins before walking and re-check after, so the
                // detection is local to this let-binding and doesn't
                // confuse with prior closures in the same function.
                // `let ref name @ PATTERN = rhs` borrows the RHS
                // (design.md § @ Bindings) — read, not consume. Mirrors
                // the `block_stmt` Let-arm gate in the legacy walker.
                let mut rhs_mode = self.let_rhs_mode(pattern, value);
                // `let p: mut ref P = w.p;` reads `w.p`: check's error with a
                // fix that writes the borrow operator is the one offered, as
                // the ownership twin does (B-2026-10-15-14).
                if crate::ownership::core_rules()
                    && crate::ownership::is_place_projection(value)
                    && matches!(
                        ty.as_ref().map(|t| &t.kind),
                        Some(crate::ast::TypeKind::Ref(_) | crate::ast::TypeKind::MutRef(_))
                    )
                {
                    rhs_mode = Mode::Reading;
                }
                // v2 core §4.6: a struct pattern that copies or borrows its
                // parts reads just those parts of a local.
                let copied_parts = crate::ownership::core_copied_parts(
                    pattern,
                    value,
                    self.tc,
                    &|t| self.is_copy_type(t),
                    &|p| self.pattern_binds_anything(p),
                );
                let rhs_is_closure = matches!(value.kind, ExprKind::Closure { .. });
                let pre_capture_count = if rhs_is_closure {
                    self.classification
                        .consume_origins
                        .values()
                        .filter(|o| **o == ConsumeOrigin::ClosureCapture)
                        .count()
                } else {
                    0
                };
                // v2 core §3.6: a pattern that takes some parts out of a
                // local moves those parts, not the local (B-2026-11-25-45).
                let moved_parts = match (&copied_parts, rhs_mode) {
                    (None, Mode::Consuming) => crate::ownership::core_pattern_parts(
                        &[pattern],
                        value,
                        self.tc,
                        &|t| self.is_copy_type(t),
                        &|p| self.pattern_binds_anything(p),
                    ),
                    _ => None,
                };
                match (&copied_parts, moved_parts) {
                    (Some(parts), _) => {
                        for part in parts {
                            self.walk_expr(part, Mode::Reading);
                        }
                    }
                    (None, Some(parts)) => self.walk_pattern_parts(value, parts, rhs_mode),
                    (None, None) => self.walk_expr(value, rhs_mode),
                }
                let rhs_is_once = rhs_is_closure && {
                    let post_capture_count = self
                        .classification
                        .consume_origins
                        .values()
                        .filter(|o| **o == ConsumeOrigin::ClosureCapture)
                        .count();
                    post_capture_count > pre_capture_count
                };
                // B-2026-08-15-32 — a `let` REBINDS the name, so it must clear
                // a stale once-callable mark as well as set a fresh one.
                //
                // This arm only ever inserted, which was harmless while the
                // set was populated here alone: a name could not be marked
                // before its own `let`. Seeding parameters broke that
                // invariant, and `fn run(g: OnceFn()) { let g = || …; g(); g(); }`
                // then reported a move of the LOCAL — a repeatable closure that
                // may be called any number of times — because the parameter's
                // mark outlived the shadow. Clearing on every `let` restores
                // the invariant for both sources.
                //
                // Not gated on `rhs_is_closure`: `let g = 5;` shadowing an
                // `OnceFn` parameter must clear the mark too, and it produces
                // no capture consume to distinguish it.
                for name in pattern.binding_names() {
                    if rhs_is_once {
                        self.once_callable_closures.insert(name);
                    } else {
                        self.once_callable_closures.remove(&name);
                    }
                }
                let erased = crate::ownership::core_rules()
                    && matches!(pattern.kind, PatternKind::Binding(_))
                    && self.tc.expr_type(value).is_some_and(holds_fn_value)
                    && self.value_is_erased_fn(value);
                for name in pattern.binding_names() {
                    if erased {
                        self.erased_fns.insert(name);
                    } else {
                        self.erased_fns.remove(&name);
                    }
                }
            }
            StmtKind::LetUninit { .. } => {}
            StmtKind::LetElse {
                pattern,
                value,
                else_block,
                ..
            } => {
                // Same `ref name @` borrow gate as the Let arm above.
                let rhs_mode = self.let_rhs_mode(pattern, value);
                self.walk_expr(value, rhs_mode);
                self.walk_block(else_block, Mode::Reading);
            }
            StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => {
                self.walk_block(body, Mode::Reading);
            }
            StmtKind::Assign { target, value } => {
                // Walk the RHS first so reads of `target`'s binding inside
                // `value` see the pre-assignment state (mirrors the legacy
                // ownership.rs handler at ownership.rs:866).
                // `v[a..b] = other` copies `other`'s elements in, reading it
                // as a slice: a `Vec` there is read, not moved
                // (B-2026-11-19-5).
                let range_target = matches!(&target.kind, ExprKind::Index { index, .. }
                    if is_range_index(index));
                let mode = if range_target {
                    Mode::Reading
                } else {
                    Mode::Consuming
                };
                self.walk_expr(value, mode);
                // Round 12.19: a bare-identifier LHS rebinds the variable.
                // Tag its span with `UseKind::Reassign` so the predicate
                // pipeline treats it as a kill of any prior consume.
                //
                // B-2026-08-04-18: a WHOLE-ELEMENT projection target
                // (`t.0 = e`, `h.items = e`, `a.b.c = e`) is a rebind too
                // — of that element. The original rationale for sending
                // every projection down the reading path was that those
                // are "partial mutations of the projection root, not
                // rebindings" — true for `t.0.push(x)`, false for a
                // whole-element store, which re-initializes exactly the
                // place a prior `let e = t.0` moved out. Leaving it a
                // Read made the canonical move-out-mutate-move-back shape
                // warn `value 't' moved here, used again here`, which is
                // also the shape B-2026-08-02-10's diagnostic recommends.
                //
                // The Reassign is recorded at the ROOT binding's span
                // carrying its place path, so the kill is scoped: it
                // rebinds `t.0` and nothing wider. `Index` targets are
                // deliberately excluded (`v[i] = x` names a dynamic
                // element and can statically kill nothing), as is any
                // non-identifier root.
                if let ExprKind::Identifier(_) = &target.kind {
                    self.record(&target.span, UseKind::Reassign);
                } else if let Some((object, key)) = self.core_map_index_assign(target) {
                    // `m[k] = v` inserts a missing key, so `k` moves into
                    // the map (decided 2026-10-08).
                    self.walk_expr(object, Mode::Reading);
                    self.walk_expr(key, Mode::Consuming);
                } else if !self.record_projection_reassign(target) {
                    self.walk_expr(target, Mode::Reading);
                }
            }
            StmtKind::CompoundAssign { target, value, .. } => {
                // B-2026-10-14-30 — `a += b` on a user type is `a = a + b`:
                // an `own` `rhs` consumes `b`, and `a` is stored back.
                let owned_rhs = self.operator_key(&stmt.span).is_some_and(|key| {
                    matches!(
                        self.method_param_modes.get(key).and_then(|m| m.first()),
                        Some(OwnershipMode::Own)
                    )
                });
                let mode = if owned_rhs {
                    Mode::Consuming
                } else {
                    Mode::Reading
                };
                self.walk_expr(value, mode);
                self.walk_expr(target, Mode::Reading);
            }
            StmtKind::Expr(e) => {
                self.walk_expr(e, Mode::Reading);
                self.walk_core_tail(e);
            }
        }
    }

    /// v2 core C3 only. Legacy walks a function body's tail and an expression
    /// statement as READS, so an index projection there (`fn f() -> String {
    /// v[1] }`, `if c { v[0] } else { v[1] };`) is copied silently. Under the
    /// core both move the element out of the collection, so record the index
    /// projections reachable through the value-producing structure of such an
    /// expression. Nothing else is recorded here: the legacy classification
    /// of these positions is unchanged.
    fn walk_core_tail(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::Index { .. } => {
                if self.core_moves_out_of_place(expr) {
                    self.record_core_index_move(expr);
                }
            }
            // `v[i].name` moves a field out of an element the collection
            // still owns. The whole projection is recorded, so the fix clones
            // what is taken (`v[i].name.clone()`).
            ExprKind::FieldAccess { .. } | ExprKind::TupleIndex { .. } => {
                if !self.core_moves_out_of_place(expr) {
                    return;
                }
                let mut cur = expr;
                loop {
                    match &cur.kind {
                        ExprKind::FieldAccess { object, .. }
                        | ExprKind::TupleIndex { object, .. } => cur = object,
                        ExprKind::Index { index, .. } if !is_range_index(index) => {
                            self.classification.core_index_moves.push(expr.span);
                            return;
                        }
                        _ => return,
                    }
                }
            }
            ExprKind::Block(b) => {
                if let Some(t) = &b.final_expr {
                    self.walk_core_tail(t);
                }
            }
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
                if let Some(t) = &then_block.final_expr {
                    self.walk_core_tail(t);
                }
                if let Some(eb) = else_branch {
                    self.walk_core_tail(eb);
                }
            }
            ExprKind::Match { arms, .. } => {
                for arm in arms {
                    self.walk_core_tail(&arm.body);
                }
            }
            ExprKind::Tuple(es) | ExprKind::ArrayLiteral(es) => {
                for e in es {
                    self.walk_core_tail(e);
                }
            }
            _ => {}
        }
    }

    /// v2 core C3 only. The value of an `if` or `match` is a temporary built
    /// from its arms' tails, which are block tail values (§3.1), so an index
    /// projection there moves the element out of its collection even where
    /// the result is then only borrowed (`println(match t { A(x) => x[1], _
    /// => s })`). `Block` already walks its tail as consuming; this records
    /// the same index moves for the branching forms without changing how
    /// anything else in the arms is classified.
    fn walk_core_value_tails(&mut self, expr: &Expr, mode: Mode) {
        if mode != Mode::Consuming && crate::ownership::core_rules() {
            self.walk_core_tail(expr);
        }
    }

    /// A pattern binding inside a closure body is closure-local, like an
    /// inner `let`: moving it is a fresh move, not a capture consume.
    fn note_closure_locals(&mut self, pattern: &Pattern) {
        if let Some(locals) = self.closure_local_stack.last_mut() {
            locals.extend(pattern.binding_names());
        }
    }

    fn walk_expr(&mut self, expr: &Expr, mode: Mode) {
        match &expr.kind {
            ExprKind::Identifier(name) => {
                self.note_escaping_borrow_capture(expr);
                let kind = self.classify_identifier(name, expr, mode);
                self.note_capture_scope(name, &expr.span, mode, kind);
                self.record_named(&expr.span, kind, Some(name));
                self.record_closure_capture_consume(name, kind, &expr.span);
            }
            ExprKind::SelfValue => {
                self.note_escaping_borrow_capture(expr);
                let kind = self.classify_identifier("self", expr, mode);
                self.note_capture_scope("self", &expr.span, mode, kind);
                self.record_named(&expr.span, kind, Some("self"));
                self.record_closure_capture_consume("self", kind, &expr.span);
            }

            ExprKind::Integer(..)
            | ExprKind::Float(..)
            | ExprKind::Bool(..)
            | ExprKind::CharLit(..)
            | ExprKind::StringLit(..)
            | ExprKind::Path { .. }
            | ExprKind::SelfType => {}

            // B-2026-07-29-28: an f-string was grouped with the LEAF literals
            // above, so every expression inside a `{...}` hole was invisible to
            // this pass. A nested consuming call therefore never had its
            // arguments classified against the callee's declared modes:
            // `let a = f"{consume(t)}"` did not move `t`, so two such calls on
            // one value passed `karac check` while the identical call in
            // statement position was correctly rejected — a value the callee
            // declared ownership of outlived it, and its `impl Drop` ran at the
            // CALLER's last use instead of inside the callee.
            //
            // The hole itself is a READ, not a consume: design.md § String
            // Interpolation (L4667) desugars `{expr}` to `expr.to_string()` with
            // `Display.to_string(ref self)` borrowing the receiver, so "the same
            // value can appear in multiple {} slots without being consumed".
            // `Mode::Reading` preserves that for a plain `f"{t}"`, while the
            // `Call`/`MethodCall` arms still derive their own argument modes
            // from the callee's signature independently of the enclosing mode —
            // which is what makes the nested move visible again.
            //
            // The format spec half of a part is a raw string with no expression
            // in it, so only the hole's expression is walked.
            ExprKind::InterpolatedStringLit(parts) => {
                for part in parts {
                    if let ParsedInterpolationPart::Expr(e, _) = part {
                        self.walk_expr(e, Mode::Reading);
                    }
                }
            }

            // B-2026-10-14-30 — `a + b` dispatched to a user operator impl
            // passes each operand as the method takes it: an `own` receiver
            // or `rhs` consumes it.
            ExprKind::Binary { left, right, .. }
                if self
                    .tc
                    .user_operator_calls
                    .contains_key(&SpanKey::from_span(&expr.span)) =>
            {
                let key = self.operator_key(&expr.span).unwrap_or_default();
                let owned_self = matches!(self.method_self_modes.get(key), Some(SelfParam::Owned));
                let owned_rhs = matches!(
                    self.method_param_modes.get(key).and_then(|m| m.first()),
                    Some(OwnershipMode::Own)
                );
                if owned_self {
                    self.core_operator_moves_out_of_borrow(left);
                }
                let mode = |owned: bool| {
                    if owned {
                        Mode::Consuming
                    } else {
                        Mode::Reading
                    }
                };
                self.walk_expr(left, mode(owned_self));
                self.walk_expr(right, mode(owned_rhs));
            }
            ExprKind::Binary { left, right, .. }
            | ExprKind::Pipe { left, right }
            | ExprKind::NilCoalesce { left, right } => {
                self.walk_expr(left, Mode::Reading);
                self.walk_expr(right, Mode::Reading);
            }
            // B-2026-10-14-33 — `-a` / `~a` on a user `Neg` / `Not` impl: an
            // `own self` consumes the operand.
            ExprKind::Unary { operand, .. }
                if self
                    .tc
                    .user_operator_calls
                    .contains_key(&SpanKey::from_span(&expr.span)) =>
            {
                let key = self.operator_key(&expr.span).unwrap_or_default();
                let owned = matches!(self.method_self_modes.get(key), Some(SelfParam::Owned));
                if owned {
                    self.core_operator_moves_out_of_borrow(operand);
                }
                self.walk_expr(
                    operand,
                    if owned {
                        Mode::Consuming
                    } else {
                        Mode::Reading
                    },
                );
            }
            ExprKind::Unary { operand, .. } => {
                self.walk_expr(operand, Mode::Reading);
            }

            ExprKind::Call { callee, args } => {
                // Round 12.20: a call whose callee identifier is a
                // once-callable closure binding consumes that binding
                // (the legacy state machine sets `Moved { kind: Direct }`
                // at the call site; subsequent calls hit
                // `handle_moved_use` and emit UseAfterMove). Tag the
                // callee's identifier-leaf as Consume so the UAM
                // predicate fires for `f(); f();` shapes.
                if let ExprKind::Identifier(name) = &callee.kind {
                    if self.once_callable_closures.contains(name) {
                        self.record(&callee.span, UseKind::Consume);
                        self.record_closure_capture_consume(name, UseKind::Consume, &callee.span);
                    } else {
                        self.walk_expr(callee, Mode::Reading);
                    }
                } else if matches!(
                    callee.kind,
                    ExprKind::FieldAccess { .. } | ExprKind::TupleIndex { .. }
                ) && matches!(self.tc.expr_type(callee), Some(Type::OnceFunction { .. }))
                {
                    // §9.6: calling an `OnceFn` moves it, a field's too:
                    // `(job.run)(); (job.run)();` is E0500 at the second
                    // call, as for a binding (B-2026-11-07-37).
                    self.walk_expr(callee, Mode::Consuming);
                } else {
                    self.walk_expr(callee, Mode::Reading);
                }
                // B-2026-08-15-27 — a function-TYPED callee (a closure binding,
                // a `Fn(...)`-typed param) has no `callee_param_modes` entry,
                // but its type still declares each parameter's mode. Fall back
                // to reading them off the type so a `Fn(ref T)` call borrows
                // rather than consuming. Strictly a fallback: a real entry
                // always wins, so no declared function's modes change.
                //
                // A LOCAL binding or parameter shadows a function of the same
                // name, so its own type decides: `let take = |n: own String|
                // ..` called as `take(n)` must not borrow `n` because the
                // stdlib declares a `fn take` that does (B-2026-10-30-2).
                let local_value = matches!(&callee.kind, ExprKind::Identifier(n)
                    if self.param_types.contains_key(n.as_str())
                        || self.local_types.contains_key(n.as_str()));
                let modes = if local_value {
                    self.fn_typed_callee_modes(callee, args)
                } else {
                    self.callee_modes_for_call(callee)
                        .cloned()
                        .or_else(|| self.fn_typed_callee_modes(callee, args))
                };
                // B-2026-07-02-23: a comparison operator (`==` `!=` `<` `<=`
                // `>` `>=`) lowers to `Call(Path([Type, "eq"/…]), [lhs, rhs])`
                // — a free-call to an *instance* trait method, so it never
                // gets a `callee_param_modes` entry (that table is static-
                // methods-only) and both args fell to the consume default.
                // Comparisons borrow both operands (`ref self, other: ref
                // Self`), so classify every arg as a read.
                let is_relational = crate::lowering::callee_is_relational_operator(callee);
                // B-2026-08-18-32 — `String + String` lowers to the same
                // free-call-of-an-instance-method shape as the comparisons
                // above (`Call(Path(["String", "add"]), [lhs, rhs])`), so its
                // receiver also fell to the consume default and the checker
                // reported a move neither backend performs. Concatenation
                // borrows only the RECEIVER, so unlike `is_relational` this
                // frees argument 0 alone; the right operand keeps whatever
                // mode its own position gives it.
                let is_string_concat = crate::lowering::callee_is_string_concat(callee);
                // B-2026-07-29-16: the callee is NAMEABLE but has no entry in
                // `callee_param_modes` — its signature is not visible in this
                // compilation unit. That is the normal state of an IMPORTED
                // free function under single-file `karac check <file>`, which
                // parses one file: `peek(a)` where `fn peek(t: ref Thing)`
                // lives in a sibling module resolved only at package level.
                //
                // The consume default is right for the RC-promotion side of
                // this analysis (over-approximating ownership is safe), but it
                // is WRONG for the use-after-move DIAGNOSTIC, which is what
                // this pipeline emits: it asserts a move the compiler cannot
                // substantiate, and a correct program is rejected. The same
                // program passes `karac build` (full module tree, real modes)
                // and runs correctly, so `check` was the component in the
                // wrong.
                //
                // Classify as a READ instead. This can only ever REMOVE a
                // diagnostic, never add one, and only for a callee whose
                // signature genuinely is not here — a locally-declared or
                // baked-stdlib function always has an entry, so a real move
                // through a known callee is still reported. The package path,
                // which has every signature, remains the authority.
                //
                // A NON-nameable callee (a function-typed value, a complex
                // expression) keeps the consume default: there the modes are
                // unknowable in principle rather than merely absent.
                //
                // Gated on the name being IMPORTED, which is precise: a
                // closure or other function-typed VALUE is also a nameable
                // identifier with no `callee_param_modes` entry, and calling
                // one genuinely does consume its owned args — a looser gate
                // regressed closure param-mode inference from `Own` to `Ref`
                // (`nested_closures_each_get_their_own_mode_entry`). Only an
                // imported name can be BOTH a real function call AND absent
                // from the table, and only because its definition lives in
                // another module.
                let callee_signature_unknown = match &callee.kind {
                    ExprKind::Identifier(n) if !local_value => {
                        self.imported_names.contains(n) && !self.callee_param_modes.contains_key(n)
                    }
                    _ => false,
                };
                for (i, arg) in args.iter().enumerate() {
                    let is_borrow = arg.mut_marker
                        || is_relational
                        || (is_string_concat && i == 0)
                        || callee_signature_unknown
                        || modes.as_ref().and_then(|m| m.get(i)).is_some_and(|m| {
                            matches!(m, OwnershipMode::Ref | OwnershipMode::MutRef)
                        });
                    let arg_mode = if is_borrow {
                        Mode::Reading
                    } else {
                        Mode::Consuming
                    };
                    if is_string_concat && i == 1 {
                        self.classification
                            .core_borrowed_spans
                            .insert(SpanKey::from_span(&arg.value.span));
                    }
                    self.walk_expr(&arg.value, arg_mode);
                }
            }
            ExprKind::MethodCall {
                object,
                method,
                args,
                ..
            } => {
                // `i64.parse(s)` / `u8.from_str_radix(s, 16)` only read the
                // text, and `v.extend_from_slice(w)` only copies `w`'s
                // elements. Legacy classifies the argument as consumed; the v2
                // core borrows it (strict commands only, like the concat
                // operand).
                let is_numeric_parse = matches!(method.as_str(), "parse" | "from_str_radix")
                    && matches!(&object.kind, ExprKind::Identifier(t) if matches!(t.as_str(),
                        "i8" | "i16" | "i32" | "i64" | "i128" | "isize"
                        | "u8" | "u16" | "u32" | "u64" | "u128" | "usize"
                        | "f32" | "f64"));
                if is_numeric_parse || method == "extend_from_slice" {
                    if let Some(arg) = args.first() {
                        self.classification
                            .core_borrowed_spans
                            .insert(SpanKey::from_span(&arg.value.span));
                    }
                }
                // An `own self` receiver whose every part is a `shared`
                // handle or `Copy` (`w.o.unwrap()`, `o: Option[H]`) is passed
                // by counting, as `let a = w.o;` is, and a `Copy` receiver
                // (`p.a.unwrap_or(0)`, `a: Option[i64]`) by copying; both
                // stay usable. The receiver's own type is its node's: a
                // projection receiver's span is the call's too, so
                // `expr_types` there holds the call's result (B-2026-10-24-32).
                let receiver_counts = crate::ownership::core_rules()
                    && self
                        .tc
                        .node_types
                        .get(&object.id)
                        .map(|(t, _)| t)
                        .or_else(|| self.tc.expr_type(object))
                        .is_some_and(|mut t| {
                            // A borrow is copied, but the method takes what it
                            // points at (B-2026-10-25-25).
                            while let Type::Ref(inner) | Type::MutRef(inner) = t {
                                t = inner;
                            }
                            self.is_copy_type(t)
                                || type_counts_or_copies(
                                    t,
                                    self.tc,
                                    &|t| self.is_copy_type(t),
                                    true,
                                )
                        });
                let receiver_mode = if !receiver_counts
                    && (self.method_consumes_receiver(expr)
                        || (self.core_builtin_consumes_receiver(object, method)
                            && self.core_receiver_moves(object))
                        || self.distinct_raw_consumes(expr, object, method))
                {
                    Mode::Consuming
                } else {
                    Mode::Reading
                };
                // v2 core C3: a by-value receiver taken out of a borrow or out
                // of a collection element.
                let core_borrowed = receiver_mode == Mode::Consuming
                    && crate::ownership::core_rules()
                    && self.core_receiver_moves(object)
                    && {
                        if self
                            .tc
                            .core_borrowed_receivers
                            .contains(&SpanKey::from_span(&object.span))
                        {
                            self.classification.core_borrow_moves.push(object.span);
                            true
                        } else {
                            if place_has_element_index(object, &self.tc.core_fresh_index_reads) {
                                self.classification.core_index_moves.push(object.span);
                            }
                            false
                        }
                    };
                if core_borrowed {
                    self.walk_expr(object, Mode::Reading);
                } else if receiver_mode == Mode::Consuming {
                    // Round 12.18: sidestep the parser's `MethodCall.span ==
                    // receiver.span` aliasing for projection receivers like
                    // `c.inner.unwrap()`. The aliasing makes
                    // `tc.expr_types[receiver.span]` return the method's
                    // return type, not the field's type, so the FieldAccess
                    // Copy gate would walk `c` as Reading and miss the
                    // partial-move-projection consume of the root. Mirror
                    // the legacy ownership.rs MethodCall handler — walk to
                    // the projection's root identifier and tag it as
                    // Consume directly.
                    self.walk_method_receiver_consuming(object);
                } else {
                    self.walk_expr(object, Mode::Reading);
                }
                let receiver_is_mut_ref = self.method_receiver_is_mut_ref(expr);
                for (i, arg) in args.iter().enumerate() {
                    // A `ref`/`mut ref`/`mut Slice` method param is a borrow
                    // position — read, not consume — even though method calls
                    // never carry a call-site `mut` marker (Part 1½: only
                    // free-fn args mark). Without consulting the param mode, a
                    // borrowed struct arg was tagged `ContainerStore` and the
                    // binding spuriously RC-promoted (B-2026-06-12-8). Mirrors
                    // the `Call` arm's `callee_modes_for_call` borrow check.
                    let is_borrow = arg.mut_marker || self.method_arg_is_borrow_position(expr, i);
                    let arg_mode = if is_borrow {
                        Mode::Reading
                    } else {
                        Mode::Consuming
                    };
                    // Trigger-3 (round 12.12): owned arg of a `mut ref self`
                    // method flows into a container that outlives the call.
                    // Mark the arg's value-expression for sibling-sink
                    // lowering in the CFG so the consume site becomes
                    // dominance-incomparable with subsequent outer uses.
                    let is_sink_arg = receiver_is_mut_ref && !is_borrow;
                    if is_sink_arg {
                        self.mark_sink_arg(&arg.value.span);
                    }
                    // Round 12.14: swap in `ContainerStore` for the
                    // sink-arg walk so any Consume identifier-leaf
                    // discovered inside it carries the trigger-3 origin
                    // tag. Save/restore preserves outer context.
                    let saved = self.consume_origin_ctx;
                    if is_sink_arg {
                        self.consume_origin_ctx = ConsumeOrigin::ContainerStore;
                    }
                    self.walk_expr(&arg.value, arg_mode);
                    self.consume_origin_ctx = saved;
                }
            }

            // Field / tuple-index projection. In a consuming context on a
            // non-Copy field, this is a partial move of the projection root.
            // We record the projection place on the root identifier — for
            // BOTH the consume and the read case — so the predicate can tell
            // `b.left` from `b.right` and not pair two disjoint partial
            // accesses as a use-after-move (B-2026-07-02-25). Recording the
            // place on a READ matters for `eval(c.callee); for a in c.args`:
            // the `c.args` read must be disjoint from the `c.callee` consume,
            // else the whole-`c` read (empty place) would overlap it. The
            // leaf itself is still classified per `mode` (a read stays a
            // read); the place only refines disjointness.
            ExprKind::FieldAccess { .. } | ExprKind::TupleIndex { .. } => {
                self.note_escaping_borrow_capture(expr);
                let leaf_mode = if mode == Mode::Consuming && !self.expr_is_copy(expr) {
                    Mode::Consuming
                } else {
                    Mode::Reading
                };
                if mode == Mode::Consuming {
                    self.walk_core_tail(expr);
                }
                if leaf_mode == Mode::Consuming {
                    self.record_projection_consume(expr);
                }
                let copy_field = leaf_mode == Mode::Reading
                    && matches!(&expr.kind, ExprKind::FieldAccess { object, .. }
                        if matches!(object.kind, ExprKind::Identifier(_) | ExprKind::SelfValue))
                    && self.expr_is_copy(expr);
                let prev = std::mem::replace(&mut self.copy_field_read, copy_field);
                self.walk_place(expr, leaf_mode, &mut PlacePath::new());
                self.copy_field_read = prev;
            }
            ExprKind::Index { object, index } => {
                if mode == Mode::Consuming && self.core_moves_out_of_place(expr) {
                    self.record_core_index_move(expr);
                }
                self.walk_expr(object, Mode::Reading);
                self.walk_expr(index, Mode::Reading);
            }

            // v2 core §3.1: a block's tail value moves, also where the
            // block's value is then only borrowed (`{ loc }.len()`).
            ExprKind::Block(block) => {
                let tail = if crate::ownership::core_rules() {
                    Mode::Consuming
                } else {
                    mode
                };
                self.walk_block(block, tail)
            }
            // A labeled block is a block whose value also leaves through
            // `break 'b v` (B-2026-11-15-94); with no arm here its body's
            // uses fell to the default Read, a move and a reassignment
            // included. Paired with the cfg.rs arm.
            ExprKind::LabeledBlock { body, .. } => {
                let tail = if crate::ownership::core_rules() {
                    Mode::Consuming
                } else {
                    mode
                };
                self.walk_block(body, tail)
            }

            ExprKind::If {
                condition,
                then_block,
                else_branch,
            } => {
                self.walk_core_value_tails(expr, mode);
                self.walk_expr(condition, Mode::Reading);
                // §3.1: a branch's tail is a block tail value, which moves,
                // as the `else` block's already did through the `Block` arm;
                // the `then` block took the enclosing mode, so a place there
                // was only borrowed under a borrowing receiver (`if c { b }
                // else { mk() }.len()`, B-2026-11-26-14).
                let then_mode = if crate::ownership::core_rules() {
                    Mode::Consuming
                } else {
                    mode
                };
                self.walk_block(then_block, then_mode);
                if let Some(eb) = else_branch {
                    self.walk_expr(eb, mode);
                }
            }
            ExprKind::IfLet {
                value,
                then_block,
                else_branch,
                pattern,
            } => {
                self.walk_core_value_tails(expr, mode);
                self.note_closure_locals(pattern);
                // The scrutinee of `if let` is a pattern match — same shape
                // as `match` step 4. For simplicity (and to align with the
                // dataflow conservative read-of-scrutinee in ownership.rs)
                // treat it as Reading; `match` does the binds-anything check.
                // Under the v2 core a by-value binding moves its part out.
                let scrut_mode = if self.core_pattern_moves(value) {
                    Mode::Consuming
                } else {
                    Mode::Reading
                };
                // §3.6: as `let` and `match` do, a pattern that takes parts
                // out of a local moves those parts (B-2026-11-25-45).
                let moved_parts = (scrut_mode == Mode::Consuming)
                    .then(|| {
                        crate::ownership::core_pattern_parts(
                            &[pattern],
                            value,
                            self.tc,
                            &|t| self.is_copy_type(t),
                            &|p| self.pattern_binds_anything(p),
                        )
                    })
                    .flatten();
                match moved_parts {
                    Some(parts) => self.walk_pattern_parts(value, parts, scrut_mode),
                    None => self.walk_expr(value, scrut_mode),
                }
                let shadowed = self.shadow_locals(&pattern.binding_names());
                self.walk_block(then_block, mode);
                self.unshadow_locals(shadowed);
                if let Some(eb) = else_branch {
                    self.walk_expr(eb, mode);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                self.walk_core_value_tails(expr, mode);
                // Match-ergonomics: under a `ref T` / `mut ref T`
                // scrutinee, arm bindings borrow rather than move, so
                // the scrutinee is always read regardless of what the
                // arms bind. Mirrors the ownership pass's
                // `is_borrow_typed_scrutinee` gate (design.md
                // § Match Arm Binding Modes).
                let scrut_is_borrow = self.is_borrow_typed_expr(scrutinee);
                let any_arm_binds = arms
                    .iter()
                    .any(|arm| self.pattern_binds_anything(&arm.pattern));
                // B-2026-08-30-10 — binding a payload out is not by itself a
                // move of the scrutinee. What moves it is the arm going on to
                // hand that binding somewhere: an arm that only READS what it
                // bound leaves the scrutinee whole, which is the semantics the
                // interpreter implements and the borrow classification codegen
                // has used since B-2026-08-08-25.
                //
                // Asking "does any arm bind anything?" instead reported
                // `let b: Option[String] = Some(f"a");
                //  match b { Some(p) => println(p), None => {} }
                //  match b { .. }` as a use-after-move — on a program every
                // backend compiles and runs correctly. It fired on ordinary
                // idiomatic code and on fixtures already in the tree.
                //
                // The arms are walked FIRST so the answer is available before
                // the scrutinee is classified. Order is safe because
                // `classification.kinds` is span-keyed, so insertion order does
                // not affect the result, and an arm body cannot introduce a
                // type the scrutinee expression depends on.
                //
                // `if let` / `while let` stay unconditionally `Reading` below
                // and are NOT made symmetric here. That direction is a false
                // NEGATIVE — an `if let` arm that genuinely moves its binding
                // out draws no warning — and turning it on would ADD
                // diagnostics to existing code, which is a separate change from
                // removing ones that were never true.
                let mut any_arm_moves_its_binding = false;
                for arm in arms {
                    let shadowed = self.shadow_locals(&arm.pattern.binding_names());
                    if let Some(g) = &arm.guard {
                        self.walk_expr(g, Mode::Reading);
                    }
                    let bound = crate::cfg::pattern_bindings(&arm.pattern);
                    self.note_closure_locals(&arm.pattern);
                    self.arm_consumed_names.push(HashSet::new());
                    // §3.1: an arm's value is a tail value, which moves
                    // (B-2026-11-26-14).
                    let arm_mode = if crate::ownership::core_rules() {
                        Mode::Consuming
                    } else {
                        mode
                    };
                    self.walk_expr(&arm.body, arm_mode);
                    self.unshadow_locals(shadowed);
                    let consumed = self.arm_consumed_names.pop().unwrap_or_default();
                    if bound.iter().any(|n| consumed.contains(n.as_str())) {
                        any_arm_moves_its_binding = true;
                    }
                }
                let scrut_mode = if (any_arm_binds && any_arm_moves_its_binding && !scrut_is_borrow)
                    || self.core_pattern_moves(scrutinee)
                {
                    Mode::Consuming
                } else {
                    Mode::Reading
                };
                // v2 core §3.6, §4.6: the arms' bindings take parts out of a
                // local scrutinee, which moves those parts and leaves the
                // rest usable (B-2026-11-25-45).
                let moved_parts = (scrut_mode == Mode::Consuming && !scrut_is_borrow)
                    .then(|| {
                        let patterns: Vec<&Pattern> = arms.iter().map(|a| &a.pattern).collect();
                        crate::ownership::core_pattern_parts(
                            &patterns,
                            scrutinee,
                            self.tc,
                            &|t| self.is_copy_type(t),
                            &|p| self.pattern_binds_anything(p),
                        )
                    })
                    .flatten();
                match moved_parts {
                    Some(parts) => self.walk_pattern_parts(scrutinee, parts, scrut_mode),
                    None => self.walk_expr(scrutinee, scrut_mode),
                }
            }

            ExprKind::While {
                condition, body, ..
            } => {
                self.walk_expr(condition, Mode::Reading);
                self.walk_block(body, Mode::Reading);
            }
            ExprKind::WhileLet {
                value,
                body,
                pattern,
                ..
            } => {
                self.note_closure_locals(pattern);
                let scrut_mode = if self.core_pattern_moves(value) {
                    Mode::Consuming
                } else {
                    Mode::Reading
                };
                self.walk_expr(value, scrut_mode);
                let shadowed = self.shadow_locals(&pattern.binding_names());
                self.walk_block(body, Mode::Reading);
                self.unshadow_locals(shadowed);
            }
            ExprKind::For {
                iterable,
                body,
                pattern,
                ..
            } => {
                self.note_closure_locals(pattern);
                // design.md § Iterable: "The collection is always borrowed
                // — `for` never consumes it. To consume a collection while
                // iterating, call `.into_iter()` explicitly." A consuming
                // iterable sub-expression (`for x in v.into_iter()`) still
                // classifies itself via the method-receiver walk; the For
                // construct contributes only a read. Walking this as
                // Consuming made `for x in v { } … v.len()` a use-after-
                // move under `karac check` (B-2026-07-02-22) — the legacy
                // state-machine walker (`expr_check.rs`) already reads.
                // An iterator value in a local is the exception: the loop
                // consumes it (v2 core, B-2026-10-18-36).
                let mode = if crate::ownership::core_rules()
                    && self
                        .tc
                        .core_consuming_for_iterables
                        .contains(&SpanKey::from_span(&iterable.span))
                {
                    Mode::Consuming
                } else {
                    Mode::Reading
                };
                self.walk_expr(iterable, mode);
                let shadowed = self.shadow_locals(&pattern.binding_names());
                self.walk_block(body, Mode::Reading);
                self.unshadow_locals(shadowed);
            }
            ExprKind::Loop { body, .. } => {
                self.walk_block(body, Mode::Reading);
            }

            ExprKind::Break { value: Some(v), .. } => {
                self.walk_expr(v, Mode::Consuming);
            }
            ExprKind::Break { value: None, .. } | ExprKind::Continue { .. } => {}
            ExprKind::Return(Some(v)) => {
                self.walk_expr(v, Mode::Consuming);
            }
            ExprKind::Return(None) => {}
            ExprKind::Question(inner) => {
                self.walk_expr(inner, Mode::Consuming);
            }
            ExprKind::OptionalChain { object, args, .. } => {
                self.walk_expr(object, Mode::Reading);
                if let Some(arg_list) = args {
                    for arg in arg_list {
                        let arg_mode = if arg.mut_marker {
                            Mode::Reading
                        } else {
                            Mode::Consuming
                        };
                        self.walk_expr(&arg.value, arg_mode);
                    }
                }
            }

            // Closure body: walked in reading mode at the top level —
            // sub-expressions still pick their own consuming/reading
            // context (e.g., the call walker propagates Consuming to
            // owned-arg leaves). The CFG places the body in a sibling
            // sink block of the creation point (round 12.11), so
            // capture-position consumes are dominance-incomparable
            // with subsequent outer uses.
            //
            // Round 12.14: swap the origin context to `ClosureCapture`
            // for the body walk so any Consume identifier-leaf carries
            // the trigger-2 origin tag. Save/restore preserves outer
            // context (relevant for closures expressed inside another
            // closure / sink-arg).
            ExprKind::Closure { params, body, .. } => {
                let saved = self.consume_origin_ctx;
                self.consume_origin_ctx = ConsumeOrigin::ClosureCapture;
                // Phase-7-codegen.md line 45 — push this closure's
                // expression span onto the stack so Consume identifier-
                // leaves walked inside `body` route into the right
                // `closure_capture_consumes` row.
                self.closure_span_stack.push(SpanKey::from_span(&expr.span));
                // B-2026-07-15-14 — seed the closure-local set with this
                // closure's own param names so a consume of a (non-Copy) param
                // inside the body (`push_str(s)` moving `s`) is not mistaken for
                // a capture consume. Inner `let`s add themselves in `walk_stmt`.
                let mut locals = HashSet::new();
                for p in params {
                    for n in p.pattern.binding_names() {
                        locals.insert(n);
                    }
                }
                self.closure_local_stack.push(locals);
                let escaping = crate::ownership::core_rules()
                    && self
                        .tc
                        .core_escaping_closures
                        .contains(&SpanKey::from_span(&expr.span));
                let far = escaping
                    && !self
                        .tc
                        .core_closure_result_only
                        .contains(&SpanKey::from_span(&expr.span));
                self.escaping_closure_depth += u32::from(escaping);
                self.borrow_escaping_depth += u32::from(far);
                self.escaping_closure_flags.push(escaping);
                let moved: Vec<String> = if crate::ownership::core_rules() {
                    self.tc
                        .core_task_moved_captures
                        .get(&SpanKey::from_span(&expr.span))
                        .map(|v| v.iter().map(|(n, ..)| n.clone()).collect())
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                self.task_moved_captures.push(moved);
                let param_names: Vec<String> = params
                    .iter()
                    .flat_map(|p| p.pattern.binding_names())
                    .collect();
                let shadowed = self.shadow_locals(&param_names);
                // v2 core §9.6: the body's value is the closure's result and
                // moves out to the caller, so `|| s` gives `s` away and is an
                // `OnceFn`, as the typechecker's kind inference already says
                // (B-2026-11-04-67). A block body's tail was already walked
                // this way; a bare expression body was read.
                let body_mode = if crate::ownership::core_rules() {
                    Mode::Consuming
                } else {
                    Mode::Reading
                };
                self.walk_expr(body, body_mode);
                self.unshadow_locals(shadowed);
                self.task_moved_captures.pop();
                self.escaping_closure_depth -= u32::from(escaping);
                self.borrow_escaping_depth -= u32::from(far);
                self.escaping_closure_flags.pop();
                self.closure_local_stack.pop();
                self.closure_span_stack.pop();
                self.consume_origin_ctx = saved;
            }

            ExprKind::Cast { expr: inner, .. } => self.walk_expr(inner, mode),
            ExprKind::Range { start, end, .. } => {
                if let Some(s) = start {
                    self.walk_expr(s, Mode::Reading);
                }
                if let Some(e) = end {
                    self.walk_expr(e, Mode::Reading);
                }
            }

            // v2 core: a tuple or collection literal builds a value that
            // owns its elements, so it moves them in wherever it stands, a
            // borrowed argument or an operand included (B-2026-10-22-33).
            ExprKind::Tuple(es) => {
                let mode = if crate::ownership::core_rules() {
                    Mode::Consuming
                } else {
                    mode
                };
                let slots = match self.tc.expr_type(expr) {
                    Some(Type::Tuple(ts)) if ts.len() == es.len() => ts.clone(),
                    _ => Vec::new(),
                };
                for (i, e) in es.iter().enumerate() {
                    self.walk_aggregate_element(e, mode, slots.get(i));
                }
            }
            ExprKind::ArrayLiteral(es) => {
                let mode = if crate::ownership::core_rules() {
                    Mode::Consuming
                } else {
                    mode
                };
                let slot = self.aggregate_element_type(expr);
                for e in es {
                    self.walk_aggregate_element(e, mode, slot.as_ref());
                }
            }
            ExprKind::PrefixCollectionLiteral { items, .. } => {
                let mode = if crate::ownership::core_rules() {
                    Mode::Consuming
                } else {
                    mode
                };
                let slot = self.aggregate_element_type(expr);
                for e in items {
                    self.walk_aggregate_element(e, mode, slot.as_ref());
                }
            }
            ExprKind::RepeatLiteral { value, count, .. } => {
                let slot = self.aggregate_element_type(expr);
                self.walk_aggregate_element(value, mode, slot.as_ref());
                self.walk_expr(count, Mode::Reading);
            }
            ExprKind::MapLiteral { entries, .. } => {
                let (ks, vs) = match self.tc.expr_type(expr) {
                    Some(Type::Named { args, .. }) if args.len() == 2 => {
                        (Some(args[0].clone()), Some(args[1].clone()))
                    }
                    _ => (None, None),
                };
                for (k, v) in entries {
                    self.walk_aggregate_element(k, mode, ks.as_ref());
                    self.walk_aggregate_element(v, mode, vs.as_ref());
                }
            }
            ExprKind::StructLiteral {
                path,
                fields,
                spread,
                ..
            } => {
                // A field declared `ref T` / `mut ref T` lends its value:
                // the declared type, at the literal's type arguments, is
                // the slot (B-2026-12-04-61).
                let info = path
                    .last()
                    .and_then(|n| self.tc.struct_info.get(n.as_str()))
                    .cloned();
                let subs: std::collections::HashMap<String, crate::typechecker::SubstValue> =
                    match (&info, self.tc.expr_type(expr)) {
                        (Some(info), Some(Type::Named { args, .. }))
                            if !info.generic_params.is_empty()
                                && info.generic_params.len() == args.len() =>
                        {
                            info.generic_params
                                .iter()
                                .cloned()
                                .zip(
                                    args.iter()
                                        .cloned()
                                        .map(crate::typechecker::SubstValue::Type),
                                )
                                .collect()
                        }
                        _ => std::collections::HashMap::new(),
                    };
                for f in fields {
                    let slot = info.as_ref().and_then(|info| {
                        info.fields
                            .iter()
                            .find(|(fname, _, _)| fname == &f.name)
                            .map(|(_, ft, _)| {
                                if subs.is_empty() {
                                    ft.clone()
                                } else {
                                    crate::typechecker::inference::substitute_type_params(ft, &subs)
                                }
                            })
                    });
                    self.walk_aggregate_element(&f.value, Mode::Consuming, slot.as_ref());
                }
                if let Some(s) = spread {
                    self.walk_expr(s, Mode::Consuming);
                }
            }

            // Block-bodied "transparent" forms — `par`, `seq`, `unsafe`,
            // `lock`, `providers`. Walking is needed so that consume
            // positions and sink-arg method calls inside their bodies are
            // classified rather than falling through to the default Read.
            // Round 12.13: paired with the matching cfg.rs arm so the
            // CFG and classifier agree on what use sites exist.
            ExprKind::Par(body)
            | ExprKind::Seq(body)
            | ExprKind::Unsafe(body)
            | ExprKind::Try(body) => {
                self.walk_block(body, mode);
            }
            ExprKind::Lock { body, .. } => self.walk_block(body, mode),
            ExprKind::Providers { bindings, body } => {
                for binding in bindings {
                    self.walk_expr(&binding.value, Mode::Consuming);
                }
                self.walk_block(body, mode);
            }

            // Catch-all for forms that don't carry sub-expressions worth
            // walking for use-classification (type annotations, error
            // recovery nodes). They emit no leaves.
            _ => {}
        }
    }

    /// Walk an owned-self method-call receiver. Recurses through
    /// projection layers (FieldAccess / TupleIndex / Index) to the
    /// root identifier and tags THAT as Consume — bypassing
    /// `tc.expr_types[receiver.span]` lookups that would alias to
    /// the method's return type for chained-projection receivers.
    /// Index expressions still record their index sub-expression as
    /// a Read. Non-projection receivers (calls, blocks, etc.) fall
    /// back to a Reading walk; there's no rooted binding to consume.
    fn walk_method_receiver_consuming(&mut self, recv: &Expr) {
        self.record_projection_consume(recv);
        self.walk_place(recv, Mode::Consuming, &mut PlacePath::new());
    }

    /// Walk a place expression, accumulating the projection chain from the
    /// OUTER (widest) projection inward toward the root binding, then
    /// record the full path against the root identifier's span
    /// (B-2026-07-02-25). The leaf is classified per `leaf_mode` — a
    /// consuming access records a Consume, a reading access a Read — but
    /// EITHER way the place is recorded so the predicate can prove two
    /// accesses under the same root touch disjoint sub-places.
    ///
    /// `path` is built by pushing as we DESCEND (outermost projection
    /// first), then reversed at the root so it reads root→leaf (`[left]`
    /// for `b.left`, `[a, b]` for `x.a.b`) — matching
    /// `place_paths_disjoint`'s prefix semantics.
    ///
    /// Non-place leaves (calls, blocks, etc.) fall back to an ordinary
    /// Reading walk — there's no rooted binding — and any dynamic Index
    /// step records `PlaceSeg::Index`, which conservatively overlaps.
    fn walk_place(&mut self, expr: &Expr, leaf_mode: Mode, path: &mut PlacePath) {
        match &expr.kind {
            ExprKind::Identifier(name) => {
                // A by-move capture that takes a non-`Copy` field out of a
                // binding whose type has a `Drop` body takes the whole
                // binding: the type gives up no part (core semantics §9.1),
                // and the MIR builder moves it whole (B-2026-11-19-97).
                if !path.is_empty()
                    && !self.copy_field_read
                    && self.captured_by_move(name)
                    && self.has_own_drop_body(name)
                {
                    self.record_place_at_root(&expr.span, &PlacePath::new());
                } else {
                    self.record_place_at_root(&expr.span, path);
                }
                let raw = self.classify_identifier(name, expr, leaf_mode);
                self.note_capture_scope(name, &expr.span, leaf_mode, raw);
                let kind = self.copied_field_capture(raw, &expr.span);
                self.record(&expr.span, kind);
                // A place rooted at the closure's own local (`match o.sub`
                // on a `let o` inside the body) is a fresh move, not a
                // capture, as for a bare identifier (B-2026-10-21-1).
                if self.consume_origin_ctx == ConsumeOrigin::ClosureCapture
                    && self.is_own_closure_local(name)
                {
                    self.classification
                        .consume_origins
                        .remove(&SpanKey::from_span(&expr.span));
                }
                self.record_closure_capture_consume(name, kind, &expr.span);
            }
            ExprKind::SelfValue => {
                self.record_place_at_root(&expr.span, path);
                let raw = self.classify_identifier("self", expr, leaf_mode);
                self.note_capture_scope("self", &expr.span, leaf_mode, raw);
                let kind = self.copied_field_capture(raw, &expr.span);
                self.record(&expr.span, kind);
                self.record_closure_capture_consume("self", kind, &expr.span);
            }
            ExprKind::FieldAccess { object, field } => {
                path.push(PlaceSeg::Field(field.clone()));
                self.walk_place(object, leaf_mode, path);
            }
            ExprKind::TupleIndex { object, index } => {
                path.push(PlaceSeg::TupleIndex(*index as usize));
                self.walk_place(object, leaf_mode, path);
            }
            ExprKind::Index { object, index } => {
                self.walk_expr(index, Mode::Reading);
                path.push(PlaceSeg::Index);
                // You cannot MOVE out through an index projection: `container[i]`
                // — and any deeper field of it, `container[i].field` — is a
                // borrow/read of the container, never a move of it (a partial
                // move of an element the container still owns is disallowed,
                // exactly like the bare-index arm in `walk_expr`, which walks its
                // object `Mode::Reading`). So the root BELOW an index is always
                // Read, never Consume — even when the outer leaf sits in consuming
                // position. Passing `leaf_mode` through here made `x[i].wf =
                // y[j].wf` classify the RHS field-read `y[j].wf` as CONSUMING the
                // container `y`, colliding with the LHS index-assign into the same
                // container and firing a spurious UseAfterMove (B-2026-07-21-20).
                // The place path still records the `[i].field` projection for
                // disjointness.
                self.walk_place(object, Mode::Reading, path);
            }
            _ => self.walk_expr(expr, Mode::Reading),
        }
    }

    /// Record an assignment whose LHS is a STATIC whole-element
    /// projection (`t.0 = e`, `h.items = e`, `a.b.c = e`) as a
    /// `UseKind::Reassign` of that place, tagged at the ROOT binding's
    /// span. Returns `false` — leaving the caller to keep the ordinary
    /// reading walk — for anything not statically resolvable to one
    /// element: an `Index` step at any depth, or a root that is not a
    /// bare identifier.
    ///
    /// B-2026-08-04-18. The place travels with the marker so the
    /// predicate can scope the kill (see
    /// [`crate::cfg::place_rebind_covers`]); without it, `t.0 = e` would
    /// kill a move of the WHOLE `t` and silently accept a later `t.1`
    /// read that is a genuine use-after-move.
    fn record_projection_reassign(&mut self, target: &Expr) -> bool {
        let mut path = PlacePath::new();
        let mut cur = target;
        // Descend outermost-first, matching `walk_place`'s push order;
        // `record_place_at_root` reverses to root→leaf.
        loop {
            match &cur.kind {
                ExprKind::FieldAccess { object, field } => {
                    path.push(PlaceSeg::Field(field.clone()));
                    cur = object;
                }
                ExprKind::TupleIndex { object, index } => {
                    path.push(PlaceSeg::TupleIndex(*index as usize));
                    cur = object;
                }
                ExprKind::Identifier(_) => break,
                // `Index` (dynamic element), `self`, a call result, a
                // deref — none names one statically-known element of a
                // named binding.
                _ => return false,
            }
        }
        if path.is_empty() {
            return false;
        }
        self.record_place_at_root(&cur.span, &path);
        self.record(&cur.span, UseKind::Reassign);
        true
    }

    /// Record the root-relative place path (reversed to root→leaf order)
    /// against the root identifier's span, if non-empty. Empty paths are
    /// left absent from the map so whole-binding uses default to the empty
    /// path (which overlaps everything) in the predicate.
    fn record_place_at_root(&mut self, root_span: &crate::token::Span, path: &PlacePath) {
        if path.is_empty() {
            return;
        }
        let mut rooted = path.clone();
        rooted.reverse();
        self.classification
            .consume_places
            .insert(SpanKey::from_span(root_span), rooted);
    }

    /// Record the type of every binding introduced by `pattern`, decomposing
    /// a tuple destructure pairwise against a `Type::Tuple` RHS so each binding
    /// is keyed to its OWN field type rather than the whole tuple's. Shapes we
    /// don't structurally split (structs, tuple-variants, slices, or-patterns,
    /// or an arity/kind mismatch) fall back to assigning the whole type to each
    /// binding — the pre-fix behavior. See the B-2026-06-14-27 note at the
    /// let-RHS call site.
    fn assign_binding_types(&mut self, pattern: &Pattern, ty: &Type) {
        match (&pattern.kind, ty) {
            (PatternKind::Binding(name), _) => {
                self.local_types.insert(name.clone(), ty.clone());
            }
            (PatternKind::Tuple(ps), Type::Tuple(field_tys)) if ps.len() == field_tys.len() => {
                for (p, ft) in ps.iter().zip(field_tys.iter()) {
                    self.assign_binding_types(p, ft);
                }
            }
            // #45 — the STRUCT-pattern peer of the tuple case above
            // (B-2026-06-14-27). Decompose a struct destructure field-by-field so
            // each binding is keyed to its OWN field type, not the whole struct's.
            // Without this, a `Copy` field (`span: Span`) bound from
            // `let MethodCallExpr { …, span } = m` inherits the non-`Copy`
            // `MethodCallExpr` type, so reading a SECOND field of it
            // (`span_str(span.offset, span.length)`) classifies the first read as
            // a Consume and fires a spurious "value 'span' moved here, used again
            // here". Surfaced by the self-hosted parser's renderer (a 20-arm
            // match destructuring node structs that all carry a `span: Span`).
            //
            // A generic struct's field is typed at the value's arguments:
            // `let Reverse { value: top } = heap.pop().unwrap()` over a
            // `Reverse[i64]` binds an `i64`, not the declared `T`, which read
            // as not `Copy` (B-2026-11-15-79, kata 2208).
            (PatternKind::Struct { fields, .. }, Type::Named { name, args }) => {
                if let Some(info) = self.tc.struct_info.get(name.as_str()) {
                    let subs: std::collections::HashMap<String, crate::typechecker::SubstValue> =
                        if !info.generic_params.is_empty()
                            && info.generic_params.len() == args.len()
                        {
                            info.generic_params
                                .iter()
                                .cloned()
                                .zip(
                                    args.iter()
                                        .cloned()
                                        .map(crate::typechecker::SubstValue::Type),
                                )
                                .collect()
                        } else {
                            std::collections::HashMap::new()
                        };
                    for fp in fields {
                        let field_ty = info
                            .fields
                            .iter()
                            .find(|(fname, _, _)| fname == &fp.name)
                            .map(|(_, ft, _)| {
                                if subs.is_empty() {
                                    ft.clone()
                                } else {
                                    crate::typechecker::inference::substitute_type_params(ft, &subs)
                                }
                            });
                        match (&fp.pattern, field_ty) {
                            (Some(sub), Some(ft)) => self.assign_binding_types(sub, &ft),
                            // Shorthand `{ field }` binds the field name directly.
                            (None, Some(ft)) => {
                                self.local_types.insert(fp.name.clone(), ft);
                            }
                            // Unknown field / unrecorded type → conservative
                            // whole-type fallback for this binding only.
                            (Some(sub), None) => self.assign_binding_types(sub, ty),
                            (None, None) => {
                                self.local_types.insert(fp.name.clone(), ty.clone());
                            }
                        }
                    }
                } else {
                    for name in pattern.binding_names() {
                        self.local_types.insert(name, ty.clone());
                    }
                }
            }
            // A slice pattern's elements take the element type, through a
            // reference too: `let [h, ..mut ref r] = a` over a
            // `mut ref Array[i64, 4]` copies `h` out as an `i64`; a
            // non-`Copy` element is bound by reference. The rest keeps the
            // value's type (B-2026-11-25-26; mirrors the ownership
            // checker's `record_let_binding_types`).
            (
                PatternKind::Slice {
                    prefix,
                    rest,
                    suffix,
                },
                Type::Array { .. } | Type::Slice { .. } | Type::Ref(_) | Type::MutRef(_),
            ) => {
                let (inner, wrap): (&Type, fn(Box<Type>) -> Type) = match ty {
                    Type::Ref(t) => (t, Type::Ref),
                    Type::MutRef(t) => (t, Type::MutRef),
                    t => (t, |t| *t),
                };
                let (Type::Array { element, .. } | Type::Slice { element, .. }) = inner else {
                    for name in pattern.binding_names() {
                        self.local_types.insert(name, ty.clone());
                    }
                    return;
                };
                let elem = if self.is_copy_type(element) {
                    (**element).clone()
                } else {
                    wrap(element.clone())
                };
                for item in prefix.iter().chain(suffix) {
                    self.assign_binding_types(item, &elem);
                }
                // The rest borrows its middle, a `ref` into an owned array
                // (B-2026-11-25-44).
                if let Some(RestPattern::Bound(name, _)) = rest {
                    let rt = match ty {
                        Type::Array { .. } => Type::Ref(Box::new(ty.clone())),
                        _ => ty.clone(),
                    };
                    self.local_types.insert(name.clone(), rt);
                }
            }
            (
                PatternKind::AtBinding {
                    name,
                    pattern: inner,
                    ..
                },
                _,
            ) => {
                self.local_types.insert(name.clone(), ty.clone());
                self.assign_binding_types(inner, ty);
            }
            _ => {
                for name in pattern.binding_names() {
                    self.local_types.insert(name, ty.clone());
                }
            }
        }
    }

    /// v2 core §9.3: whether an enclosing escaping or task closure captures
    /// `name` by move.
    fn captured_by_move(&self, name: &str) -> bool {
        self.move_capturer(name).is_some()
            && (self.param_types.contains_key(name) || self.local_types.contains_key(name))
    }

    /// The outermost open closure that moves `name` in: an escaping one, or
    /// a task that takes it by move, made where `name` is already declared
    /// (outside the closure's own body). A local of an enclosing closure's
    /// body is captured by a closure made in that body as a function's local
    /// is (B-2026-11-27-66); a closure nested in the mover's body reads the
    /// same copy (B-2026-10-26-12).
    fn move_capturer(&self, name: &str) -> Option<usize> {
        let declared_in = self
            .closure_local_stack
            .iter()
            .rposition(|s| s.contains(name));
        let first = declared_in.map_or(0, |j| j + 1);
        (first..self.closure_span_stack.len()).find(|&i| {
            self.escaping_closure_flags.get(i).copied().unwrap_or(false)
                || self
                    .task_moved_captures
                    .get(i)
                    .is_some_and(|m| m.iter().any(|n| n == name))
        })
    }

    /// A read that is a consume only because its closure captures `name` by
    /// move: the capture moves in once, at the closure's creation, so the
    /// read must not move it from a later use in the same body
    /// (B-2026-10-25-14).
    fn note_capture_scope(
        &mut self,
        name: &str,
        span: &crate::token::Span,
        mode: Mode,
        kind: UseKind,
    ) {
        if mode != Mode::Reading || kind != UseKind::Consume || !self.captured_by_move(name) {
            return;
        }
        if let Some(i) = self.move_capturer(name) {
            self.classification
                .core_capture_scopes
                .insert(SpanKey::from_span(span), self.closure_span_stack[i]);
        }
    }

    fn classify_identifier(&self, name: &str, expr: &Expr, mode: Mode) -> UseKind {
        // v2 core §9.3: an escaping closure captures every outer binding by
        // move, whatever its body does with it.
        let captured_by_move = self.captured_by_move(name);
        if mode == Mode::Reading && !captured_by_move {
            return UseKind::Read;
        }
        // Unit-variant constructors (`None`, `Ok`, custom `Pending`) are
        // parsed as bare `ExprKind::Identifier(name)` even though they
        // construct a fresh enum value rather than reading a binding. Two
        // distinct `None` literals on the same line otherwise collide as
        // two uses of the same `binding: "None"` in the CFG and the UAM
        // predicate fires "value 'None' moved here, used again here".
        if self.unit_variant_names.contains(name) {
            return UseKind::Read;
        }
        // A constant is no place: each use builds its own value, which the
        // user owns and may move (design.md § Constants, "Each use is a
        // fresh value"), so naming it twice moves nothing (B-2026-11-06-21).
        if self.const_names.contains(name)
            && !self.param_types.contains_key(name)
            && !self.local_types.contains_key(name)
        {
            return UseKind::Read;
        }
        // Mode is Consuming: only non-Copy types are actually consumed.
        // Lookup priority (round 12.18): param_types → local_types →
        // span-keyed expr_types. The first two are name-keyed and
        // immune to the parser's `MethodCall.span == receiver.span`
        // aliasing that breaks span-only lookups for projection-root
        // identifiers like `c` in `c.inner.unwrap()`. The last is the use's
        // type as `expr_type` reads it, so a closure parameter a later call
        // solved is that solved type here too, as it is to the operator
        // lowering that hands it on (B-2026-11-17-109).
        let ty = self
            .param_types
            .get(name)
            .or_else(|| self.local_types.get(name))
            .or_else(|| self.tc.expr_type(expr));
        match ty {
            // A `weak` slot holds a counted handle: storing a `shared` value
            // into one (`b.prev = at`, typed `weak N` at `at` by the
            // downgrade) or copying a `weak` value moves nothing
            // (B-2026-10-12-20).
            Some(Type::Weak(_)) => UseKind::Read,
            Some(t) if holds_fn_value(t) && self.erased_fns.contains(name) => UseKind::Consume,
            Some(t) if !self.is_copy_type(t) => UseKind::Consume,
            _ => UseKind::Read,
        }
    }

    fn callee_modes_for_call(&self, callee: &Expr) -> Option<&Vec<OwnershipMode>> {
        // Includes the `with_provider[R]` generic special-form callee
        // (B-2026-07-02-26) via `callee_param_modes_key`.
        lookup_callee_param_modes(self.callee_param_modes, self.trait_static_methods, callee)
    }

    /// B-2026-08-15-27 — parameter modes read off a FUNCTION-TYPED callee's own
    /// type, for a callee that has no `callee_param_modes` entry because it is
    /// a value rather than a declared function.
    ///
    /// The `Call` arm's fallback treats every argument to such a callee as an
    /// owned pass, on the stated grounds that a function-typed value's modes
    /// are "unknowable in principle". That is true of the modes a closure
    /// BODY would infer, but not of the ones its TYPE declares: a binding of
    /// type `Fn(ref String) -> bool` promises its parameter is a borrow, and
    /// calling it therefore cannot move the argument. Consuming anyway made
    /// `p(q)` twice on one `q` report a use-after-move on a program that
    /// compiles and runs correctly on every backend — and the diagnostic's own
    /// help then advised declaring the parameter `ref`, which it already was.
    ///
    /// Only ever turns a Consume into a Read, and only where the type says
    /// `ref` / `mut ref`, or a view (`Str`, `Slice[T]`), in that position.
    /// A `Fn(String)` slot keeps the consume default, because there the call
    /// really does take ownership.
    fn fn_typed_callee_modes(
        &self,
        callee: &Expr,
        args: &[crate::ast::CallArg],
    ) -> Option<Vec<OwnershipMode>> {
        // A function VALUE the checker resolved at this call — a struct
        // field `(h.f)(x)`, or a value whose type parameter has a
        // function-trait bound (`F: MutFn(ref T)`) — keyed by the first
        // argument, which no other call shares.
        let recorded = args.first().and_then(|a| {
            self.tc
                .fn_value_param_types
                .get(&SpanKey::from_span(&a.value.span))
        });
        let ExprKind::Identifier(name) = &callee.kind else {
            return recorded.map(|params| Self::modes_of_fn_params(params));
        };
        // NAME-KEYED TABLES ONLY — deliberately no `expr_types` span fallback,
        // unlike `classify_identifier`'s chain. The parser gives a postfix
        // expression its receiver's span, so `expr_types[callee.span]` for the
        // callee of `p(q)` is the CALL's type, not `p`'s. Reading modes off
        // that would be reading another expression's signature; when it
        // happens to be function-typed the modes would be wrong in the
        // direction that SUPPRESSES a real move warning. Measured inert today
        // (the closure-param case it would reach answers `Bool`, which is not
        // a function type, so the helper declines either way), but it buys
        // nothing and the failure mode is silent, so it stays out.
        let ty = self
            .param_types
            .get(name.as_str())
            .or_else(|| self.local_types.get(name.as_str()));
        match ty {
            Some(Type::Function { params, .. } | Type::OnceFunction { params, .. }) => {
                Some(Self::modes_of_fn_params(params))
            }
            // `f: F` with `F: MutFn(ref T)`: the checker called it with the
            // bound's signature and recorded it.
            _ => recorded.map(|params| Self::modes_of_fn_params(params)),
        }
    }

    fn modes_of_fn_params(params: &[Type]) -> Vec<OwnershipMode> {
        params
            .iter()
            .map(|p| match p {
                // A `Str` or `Slice[T]` slot is a view: a `String` or `Vec`
                // argument passes borrowed, as to a function's `Str`
                // parameter (`param_modes_from_signature`, B-2026-10-29-49).
                Type::Ref(_) | Type::Slice { mutable: false, .. } => OwnershipMode::Ref,
                Type::Named { name, .. } if name == "StringSlice" => OwnershipMode::Ref,
                Type::MutRef(_) | Type::Slice { mutable: true, .. } => OwnershipMode::MutRef,
                _ => OwnershipMode::Own,
            })
            .collect()
    }

    /// The resolved `"Type.method"` / `"Trait.method"` mode key for a method
    /// call: prefers the concrete `method_callee_types`, falls back to
    /// `method_typeparam_trait_key` for a single-bound generic-receiver call
    /// (`a.cmp(b)` where `a: T`, `T: Ord`). Twin of the `borrow.rs`
    /// `resolved_method_mode_key` — both the predicate pipeline (this file)
    /// and the legacy `states` machine must resolve the same modes, else a
    /// generic trait-method `ref Self` param is seen as a move here and the
    /// UAM witness false-rejects a user generic body (B-2026-07-08-6).
    fn resolved_method_mode_key(&self, method_call: &Expr) -> Option<&String> {
        let span = SpanKey::from_span(&method_call.span);
        self.tc
            .method_callee(method_call)
            .or_else(|| self.tc.method_typeparam_trait_key.get(&span))
    }

    fn method_consumes_receiver(&self, method_call: &Expr) -> bool {
        // A relational-trait method (`a.cmp(b)` / `a.eq(b)` / `a.lt(b)` …)
        // BORROWS its receiver — its canonical signature is `ref self` (design.md
        // § comparisons borrow), so comparing a value must not consume it. The
        // operator forms (`a < b`) already read both operands via
        // `callee_is_relational_operator`; the explicit method-call form must
        // agree, else `p1.cmp(p2)` followed by any reuse of `p1`/`p2` (or
        // `min`/`max`/`sort_by` bodies) false-rejects as a use-after-move. This
        // fires before the resolved-mode lookup because a `#[derive(Ord)]` type
        // registers no method mode. roadmap Phase 8 § Eq/Ord.
        if is_relational_method_call(method_call) {
            return false;
        }
        let Some(key) = self.resolved_method_mode_key(method_call) else {
            return false;
        };
        matches!(self.method_self_modes.get(key), Some(SelfParam::Owned))
    }

    fn method_receiver_is_mut_ref(&self, method_call: &Expr) -> bool {
        let Some(key) = self.resolved_method_mode_key(method_call) else {
            return false;
        };
        matches!(self.method_self_modes.get(key), Some(SelfParam::MutRef))
    }

    /// Whether call-arg `arg_index` of `method_call` lands in a borrow
    /// position — the resolved method's NON-self param `arg_index` is
    /// `ref`/`mut ref`/`mut Slice`. Arg indices map 1:1 to
    /// `method_param_modes` (the receiver is `method_self_modes`). `false`
    /// for unresolved methods (stdlib / typecheck errors). The `MethodCall`
    /// analogue of the `Call` arm's `callee_modes_for_call` borrow check;
    /// without it a borrowed struct arg was treated as a container-store
    /// consume and the binding spuriously RC-promoted (B-2026-06-12-8).
    fn method_arg_is_borrow_position(&self, method_call: &Expr, arg_index: usize) -> bool {
        // A relational-trait method borrows BOTH operands — its `other` param is
        // `ref Self` — so `a.cmp(b)` reads `b` rather than consuming it. Same
        // rationale as the receiver arm in `method_consumes_receiver`; without
        // it the arg falls to the consume default and `p1.cmp(p2)` then reusing
        // `p2` false-rejects. roadmap Phase 8 § Eq/Ord.
        if is_relational_method_call(method_call) {
            return true;
        }
        // The tensor binary methods (`matmul`, `broadcast_*`) borrow their
        // tensor argument — `other: ref Tensor[T, S]` in the stdlib surface
        // signature. That signature IS in `method_param_modes` (via the baked
        // stdlib walk), but the resolved-key lookup below is defeated by the
        // parser's `MethodCall.span == receiver.span` aliasing in a CHAIN:
        // in `a.matmul(b).transpose()` the outer call clobbers the inner's
        // `method_callee_types` entry at the shared span, the lookup then
        // resolves the inner matmul to `Tensor.transpose` (zero params), and
        // `modes.get(0)` → None → consume — `b` false-rejects as moved
        // (B-2026-07-14-18). Match on the AST method NAME instead (immune to
        // the span collision), like the relational short-circuit above.
        if is_tensor_borrow_arg_method_call(method_call) {
            return true;
        }
        // The `gpu.*` whole-buffer family, for the same reason and by the same
        // receiver-plus-name test the ownership twin uses (B-2026-08-20-23).
        if crate::ownership::is_gpu_readonly_buffer_call(method_call) {
            return true;
        }
        // `ptr.mut(place)` / `ptr.const(place)` take the address of a place;
        // the place is not moved, so `ptr.mut(xs[0])` of a non-`Copy`
        // element is not a move out of the collection.
        if crate::ownership::is_ptr_place_call(method_call) {
            return true;
        }
        // A built-in `String` method reads its arguments, as the ownership
        // twin decides (B-2026-10-15-23).
        if crate::ownership::numeric_parse_arg_is_borrow(method_call, arg_index) {
            return true;
        }
        if let Some(b) = crate::ownership::string_receiver_arg_is_borrow(
            self.tc,
            self.method_param_modes,
            method_call,
            arg_index,
        ) {
            return b;
        }
        if let Some(b) = crate::ownership::sequence_receiver_arg_is_borrow(
            self.tc,
            self.method_param_modes,
            method_call,
            arg_index,
        ) {
            return b;
        }
        // Trust the span-resolved modes whenever they carry an entry for THIS
        // arg position; only when the entry is missing (the chained-call span
        // collision resolved the inner call to a sibling with fewer params —
        // e.g. `.zip_with(x, f).sum()`) fall back to a collision-immune
        // method-NAME lookup. A present entry preserves the prior behavior,
        // correct when chained calls share the arg mode (`x.mul(x).add(..)`).
        // (B-2026-07-14-18, B-2026-07-20-6 — see `arg_is_borrow_by_method_name`.)
        if let Some(key) = self.resolved_method_mode_key(method_call) {
            if let Some(m) = self
                .method_param_modes
                .get(key)
                .and_then(|modes| modes.get(arg_index))
            {
                return matches!(m, OwnershipMode::Ref | OwnershipMode::MutRef);
            }
        }
        // `fs.write(p, c)`, as the ownership twin does (B-2026-10-14-53).
        if let Some(b) =
            crate::ownership::ambient_arg_is_borrow(self.method_param_modes, method_call, arg_index)
        {
            return b;
        }
        if let ExprKind::MethodCall { method, .. } = &method_call.kind {
            return crate::ownership::arg_is_borrow_by_method_name(
                self.method_param_modes,
                self.method_keys_by_name,
                method,
                arg_index,
            );
        }
        false
    }

    /// Record `v[i]` as a v2 C3 move, unless it is a range slice (`s[i..j]`),
    /// which builds a new value rather than naming an element.
    /// v2 core: the prelude `Option` / `Result` methods that take `self` by
    /// value (the set Rust's take by value), and the collections' consuming
    /// iterators (`v.into_iter()` moves `v`, core semantics §4.3). Legacy
    /// reads the receiver of every one of them, so this applies under the
    /// strict commands only.
    fn core_builtin_consumes_receiver(&self, object: &Expr, method: &str) -> bool {
        if !crate::ownership::core_rules() {
            return false;
        }
        let Some((ty, _)) = self.tc.node_types.get(&object.id) else {
            return false;
        };
        let mut ty: &Type = ty;
        while let Type::Ref(inner) | Type::MutRef(inner) = ty {
            ty = inner;
        }
        let Type::Named { name, .. } = ty else {
            return false;
        };
        if matches!(
            name.as_str(),
            "Vec" | "VecDeque" | "Map" | "Set" | "SortedMap" | "SortedSet"
        ) {
            return matches!(method, "into_iter" | "into_keys" | "into_values");
        }
        // `fn join(own self) -> T` (task_group.kara): joining takes the handle.
        if name == "TaskHandle" {
            return matches!(method, "join" | "try_join");
        }
        matches!(name.as_str(), "Option" | "Result")
            && matches!(
                method,
                "unwrap"
                    | "expect"
                    | "unwrap_or"
                    | "unwrap_or_else"
                    | "unwrap_or_default"
                    | "unwrap_err"
                    | "expect_err"
                    | "map"
                    | "map_err"
                    | "map_or"
                    | "map_or_else"
                    | "and_then"
                    | "or_else"
                    | "and"
                    | "or"
                    | "xor"
                    | "ok"
                    | "err"
                    | "ok_or"
                    | "ok_or_else"
                    | "filter"
                    | "flatten"
                    | "zip"
                    | "unzip"
            )
    }

    /// v2 core C3: whether handing `object` to a by-value `self` moves it:
    /// its type (seen through a `ref`) is neither `Copy` nor a counted handle.
    /// design.md § Distinct Types: `.raw()` on an owned wrapper gives up
    /// the base, so the wrapper is moved. Of a borrowed one it yields
    /// `ref Base` (or a copy of a `Copy` base), which the call's own type
    /// records, so only a by-value result over a non-`Copy` base consumes
    /// (B-2026-11-18-17). The call's type is read by node id, since a
    /// method call's span aliases its receiver's.
    fn distinct_raw_consumes(&self, call: &Expr, object: &Expr, method: &str) -> bool {
        if method != "raw" || !crate::ownership::core_rules() {
            return false;
        }
        let Some((ty, _)) = self.tc.node_types.get(&object.id) else {
            return false;
        };
        let Type::Named { name, .. } = ty else {
            return false;
        };
        if !self.tc.distinct_bases.contains_key(name) {
            return false;
        }
        // The call's type is the base with a generic wrapper's arguments
        // substituted (`Wrap[i64]`'s is `i64`, a copy).
        self.tc.node_types.get(&call.id).is_some_and(|(t, _)| {
            !matches!(t, Type::Ref(_) | Type::MutRef(_)) && !self.is_copy_type(t)
        }) && self.core_receiver_moves(object)
    }

    fn core_receiver_moves(&self, object: &Expr) -> bool {
        let Some((ty, _)) = self.tc.node_types.get(&object.id) else {
            return false;
        };
        let mut ty: &Type = ty;
        while let Type::Ref(inner) | Type::MutRef(inner) = ty {
            ty = inner;
        }
        !matches!(ty, Type::Weak(_) | Type::Error | Type::Never) && !self.is_copy_type(ty)
    }

    /// v2 core C3 for a user operator whose impl takes `own self`
    /// (B-2026-10-28-22): an operand that is a borrowed place (`x + y` with
    /// `x: ref Col`) would be moved out of the borrow, unless it is `Copy`
    /// or counted, as a method call's receiver would.
    fn core_operator_moves_out_of_borrow(&mut self, operand: &Expr) {
        if !crate::ownership::core_rules()
            || !self
                .tc
                .core_borrowed_receivers
                .contains(&SpanKey::from_span(&operand.span))
            || !self.core_receiver_moves(operand)
        {
            return;
        }
        let counts = self.tc.node_types.get(&operand.id).is_some_and(|(t, _)| {
            let mut t: &Type = t;
            while let Type::Ref(inner) | Type::MutRef(inner) = t {
                t = inner;
            }
            type_counts_or_copies(t, self.tc, &|t| self.is_copy_type(t), true)
        });
        if !counts {
            self.classification.core_borrow_moves.push(operand.span);
        }
    }

    /// v2 core: when a consumed place is a field projection of a named root
    /// (`h.o`), remember the projection under the root's span, so a later
    /// use-after-move names the moved part and clones it rather than the root.
    fn record_projection_consume(&mut self, expr: &Expr) {
        if !crate::ownership::core_rules() {
            return;
        }
        fn text(e: &Expr) -> Option<(crate::token::Span, String)> {
            match &e.kind {
                ExprKind::Identifier(n) => Some((e.span, n.clone())),
                ExprKind::SelfValue => Some((e.span, "self".to_string())),
                ExprKind::FieldAccess { object, field } => {
                    text(object).map(|(root, t)| (root, format!("{t}.{field}")))
                }
                ExprKind::TupleIndex { object, index } => {
                    text(object).map(|(root, t)| (root, format!("{t}.{index}")))
                }
                _ => None,
            }
        }
        if !matches!(
            expr.kind,
            ExprKind::FieldAccess { .. } | ExprKind::TupleIndex { .. }
        ) {
            return;
        }
        if let Some((root, t)) = text(expr) {
            self.classification
                .core_projection_consumes
                .insert(SpanKey::from_span(&root), (expr.span, t));
        }
    }

    /// `m[k]` as an assignment target over a `Map` or `SortedMap`, under
    /// the v2 core: the map and the key expressions.
    fn core_map_index_assign<'e>(&self, target: &'e Expr) -> Option<(&'e Expr, &'e Expr)> {
        if !crate::ownership::core_rules() {
            return None;
        }
        let ExprKind::Index { object, index } = &target.kind else {
            return None;
        };
        let ty = self.tc.expr_type(object)?;
        let ty = match ty {
            Type::Ref(t) | Type::MutRef(t) => t.as_ref(),
            t => t,
        };
        matches!(ty, Type::Named { name, .. } if name == "Map" || name == "SortedMap")
            .then_some((object.as_ref(), index.as_ref()))
    }

    fn record_core_index_move(&mut self, expr: &Expr) {
        if let ExprKind::Index { index, .. } = &expr.kind {
            if !is_range_index(index) {
                self.classification.core_index_moves.push(expr.span);
            }
        }
    }

    /// v2 core C3: whether taking `expr` by value out of a place its owner
    /// keeps is a move. A `Copy` value is copied, and a `weak` handle (what a
    /// shared node stored into a `weak` field becomes) is a counted handle
    /// like a `shared` one, so neither moves anything.
    fn core_moves_out_of_place(&self, expr: &Expr) -> bool {
        match self.tc.expr_type(expr) {
            Some(Type::Weak(_)) => false,
            // A value of a written function type is move-only (core §1.1:
            // only a `Fn` closure whose captures are all `Copy` is `Copy`,
            // and the type does not say what was captured), though the
            // legacy rules read it as `Copy` (B-2026-07-02-24). Moving one
            // out of an element is refused here, in the element's words,
            // rather than by the MIR borrow check's E0517 over the temporary
            // the index lowers to (B-2026-10-22-43).
            Some(Type::Function { .. }) => true,
            Some(t) => !self.is_copy_type(t),
            None => false,
        }
    }

    fn expr_is_copy(&self, expr: &Expr) -> bool {
        self.tc
            .expr_type(expr)
            .map(|t| self.is_copy_type(t))
            .unwrap_or(false)
    }

    /// `is_copy_type` against the enclosing function's generic bounds — a
    /// `T: Copy` parameter is `Copy` inside its own body (B-2026-09-02-19).
    fn is_copy_type(&self, ty: &Type) -> bool {
        is_copy_type_in_scope(ty, self.tc, &self.copy_bounded_type_params)
    }

    /// A `let` reads its initializer when its pattern only borrows: a
    /// `ref name @ PATTERN`, or (v2 core, §4.6) bindings that are all
    /// `ref` / `mut ref`.
    /// A tuple, array or struct literal is a temporary built by value, so it
    /// is consumed whatever the pattern binds (`let (ref a, ref b) = (x, y);`
    /// moves `x` and `y`).
    /// Whether a function-typed `let` initializer is an erased function
    /// value rather than a closure literal or a function name, whose values
    /// MIR copies (B-2026-11-04-67).
    fn value_is_erased_fn(&self, value: &Expr) -> bool {
        match &value.kind {
            ExprKind::Closure { .. } | ExprKind::Path { .. } => false,
            ExprKind::Identifier(n) => self.erased_fns.contains(n),
            // A function value stored in a tuple or an array is a stored
            // `Fn(..)`, erased whatever it was built from: a closure literal
            // that is `Copy` as itself is not once it is an element
            // (design.md § Escaping function values, "A value of a function
            // type is move-only"; B-2026-11-20-99, B-2026-11-20-102).
            ExprKind::Tuple(parts) | ExprKind::ArrayLiteral(parts) => parts
                .iter()
                .any(|p| self.tc.expr_type(p).is_some_and(holds_fn_value)),
            _ => true,
        }
    }

    fn let_rhs_mode(&self, pattern: &Pattern, value: &Expr) -> Mode {
        if !(crate::ownership::core_rules() && builds_a_temporary(value))
            && (matches!(&pattern.kind, PatternKind::AtBinding { by_ref: true, .. })
                || (crate::ownership::core_rules()
                    && !pattern.binding_names().is_empty()
                    && !self.pattern_binds_anything(pattern))
                // Destructuring a reference copies or borrows its parts;
                // the reference stays usable (mirrors block_stmt's let).
                || (crate::ownership::core_rules()
                    && matches!(
                        pattern.kind,
                        PatternKind::Slice { .. } | PatternKind::Tuple(_) | PatternKind::Struct { .. }
                    )
                    && self.is_borrow_typed_expr(value)))
        {
            Mode::Reading
        } else {
            Mode::Consuming
        }
    }

    fn pattern_binds_anything(&self, pattern: &Pattern) -> bool {
        match &pattern.kind {
            PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::RangePattern { .. } => {
                false
            }
            PatternKind::Binding(name) => {
                let borrows = crate::ownership::core_rules()
                    && self
                        .ref_bindings
                        .contains(&SpanKey::from_span(&pattern.span));
                !self.unit_variant_names.contains(name) && !borrows
            }
            // `ref name @ PATTERN` flips the whole subtree to borrow mode
            // (design.md § @ Bindings) — nothing under it binds by-move.
            // Mirrors `ownership::expr_check::pattern_binds_anything`.
            PatternKind::AtBinding { by_ref, .. } => !by_ref,
            PatternKind::Tuple(patterns) | PatternKind::TupleVariant { patterns, .. } => {
                patterns.iter().any(|p| self.pattern_binds_anything(p))
            }
            PatternKind::Struct { fields, .. } => fields.iter().any(|f| match &f.pattern {
                Some(sub) => self.pattern_binds_anything(sub),
                None => true,
            }),
            PatternKind::Or(alts) => alts.iter().any(|p| self.pattern_binds_anything(p)),
            PatternKind::Slice {
                prefix,
                rest,
                suffix,
            } => {
                // The rest binding borrows, never moves, even under an owned
                // scrutinee (design.md § Slice and array patterns,
                // B-2026-11-25-26, B-2026-11-25-44).
                (matches!(rest, Some(RestPattern::Bound(..))) && !crate::ownership::core_rules())
                    || prefix
                        .iter()
                        .chain(suffix.iter())
                        .any(|p| self.pattern_binds_anything(p))
            }
        }
    }
}

/// True when `expr` is a `MethodCall` whose method is a relational-trait
/// method (`cmp`/`eq`/`ne`/`lt`/`le`/`gt`/`ge`/`partial_cmp`) — the calls that
/// BORROW both operands (`ref self, other: ref Self`; design.md § comparisons
/// borrow). Used by the receiver/arg borrow classification so an explicit
/// `a.cmp(b)` on a non-Copy type is a read, not a consume — matching the
/// operator forms and unblocking `.cmp()` on `#[derive(Ord)]` types.
fn is_relational_method_call(expr: &Expr) -> bool {
    matches!(
        &expr.kind,
        ExprKind::MethodCall { method, .. } if crate::lowering::is_relational_operator_method(method)
    )
}

/// The tensor binary methods whose argument is declared `ref Tensor[T, S]`
/// in `runtime/stdlib/tensor.kara` — both operands are read, never moved.
/// Name-matched (not resolved-key-matched) so a chained outer call sharing
/// the span can't clobber the classification; see the call site in
/// `method_arg_is_borrow_position`. These names are tensor-intercept
/// methods in the typechecker, so a user type reusing one of the names on
/// an OWNED arg would be mis-read here — acceptable conservatism (a read
/// where a consume happens can only under-reject, and the RC-fallback
/// machinery keeps such a value alive).
fn is_tensor_borrow_arg_method_call(expr: &Expr) -> bool {
    matches!(
        &expr.kind,
        ExprKind::MethodCall { method, .. } if matches!(
            method.as_str(),
            // `matmul` / `broadcast_*` borrow their tensor arg (B-2026-07-14-18).
            "matmul" | "broadcast_add" | "broadcast_sub" | "broadcast_mul" | "broadcast_div"
            // `zip_with(other: ref Tensor|Column, f)` borrows `other` on every
            // type that defines it (Tensor, Column, the `ElementwiseMap` trait).
            // Same span-collision false-consume as the tensor binops when it is
            // a CHAIN receiver — `a.zip_with(b, f).sum()` resolves the inner
            // `zip_with` to `Tensor.sum` (0 params) → arg 0 → consume → `b`
            // false-rejects as moved (B-2026-07-20-6). Name-match, span-immune.
            | "zip_with"
        )
    )
}

fn collect_unit_variant_names(tc: &TypeCheckResult) -> HashSet<String> {
    let mut s = HashSet::new();
    for info in tc.enum_info.values() {
        for (vn, _) in &info.variants {
            s.insert(vn.clone());
        }
    }
    s
}

/// Build a `param_types` map for a function: parameter name → type.
/// Handles bare identifiers and self-receivers; nested patterns get
/// skipped (the param's structural type doesn't decompose for our
/// Copy lookup needs).
pub fn param_types_for_function(
    f: &crate::ast::Function,
    tc: &TypeCheckResult,
) -> HashMap<String, Type> {
    let mut map = HashMap::new();
    if let Some(self_param) = &f.self_param {
        // A `ref self` / `mut ref self` receiver is a BORROW, and a borrowed
        // receiver can never be *consumed* (you cannot move `self` out of a
        // borrow — the language clones), so every use of `self` must classify
        // as a Read, exactly like a `ref`/`mut ref` PARAM whose `param_types`
        // entry makes it Copy. Record `self` as a `Ref` (Copy) so
        // `classify_identifier` reads it. `MutRef` is deliberately non-Copy
        // for a *param* (exclusive-borrow aliasing detection lives in the
        // borrow checker), but for the receiver's MOVE analysis the mutable
        // vs. immutable distinction is irrelevant — neither is movable — so
        // both map to `Ref` here; the pointee is irrelevant to Copy-ness.
        //
        // Leaving `self` ABSENT (the prior behavior) made `classify_identifier`
        // fall through to the span-keyed `expr_types`, which records `self` as
        // the BARE Self type (`current_self_type`, non-Copy) → a spurious
        // Consume. Benign until 5426bbd1 (projection-aware partial-move
        // tracking) started recording `self.field` consumes, after which
        // `match self.field { V(x) => .. }; self.method()` read as a
        // self-consume-then-use and reddened the selfhost parser oracles
        // (B-2026-07-03-26). Owned `self` is left absent so its genuine
        // consume semantics stand.
        match self_param {
            SelfParam::Ref | SelfParam::MutRef => {
                map.insert("self".to_string(), Type::Ref(Box::new(Type::Error)));
            }
            SelfParam::Owned => {}
        }
    }
    for p in &f.params {
        if let PatternKind::Binding(name) = &p.pattern.kind {
            if let Some(ty) = tc.expr_types.get(&SpanKey::from_span(&p.span)) {
                map.insert(name.clone(), ty.clone());
            } else if let Some(ty) = fn_type_from_annotation(&p.ty) {
                // B-2026-08-15-29 — a FUNCTION-TYPED param, recovered from its
                // ANNOTATION because the span lookup above answers nothing.
                //
                // Measured: `tc.expr_types` has no entry at a param's span for
                // ANY param, of any type, so the loop above contributes
                // nothing and this map arrives holding only `self`. Harmless
                // for an ordinary param — `classify_identifier` falls through
                // to a span-keyed lookup and a plain identifier use has its
                // own span, so the answer is right — but it left
                // B-2026-08-15-27's `fn_typed_callee_modes` with nowhere to
                // read a closure PARAMETER's declared modes. `fn run(f: Fn(ref
                // String))` calling `f(q)` twice kept reporting a
                // use-after-move on `q` while the local form was fixed.
                //
                // DELIBERATELY FUNCTION TYPES ONLY. Filling in every param
                // from its annotation would change what `classify_identifier`
                // answers for every parameter identifier in the program — a
                // far wider change than this needs, and one that would flip
                // `mut ref` params from Read to Consume. A function type is
                // safe on that axis because `is_copy_type` already answers
                // TRUE for `Type::Function` (a capture-free code pointer,
                // B-2026-07-02-24), which is the same Read the span fallback
                // produces today, so no identifier's classification moves.
                // Verified: the local once-callable reuse report is identical
                // before and after.
                map.insert(name.clone(), ty);
            }
        }
    }
    map
}

/// `Type::Function` / `Type::OnceFunction` for a `Fn(...)` / `OnceFn(...)`
/// annotation; `None` for anything else.
///
/// Only the PARAMETER MODES are meaningful in the result — each parameter
/// lowers to a bare `Ref` / `MutRef` / `Error` marker rather than its real
/// pointee, the same mode-only idiom `param_types_for_function` already uses
/// for a `ref self` receiver. That is all `fn_typed_callee_modes` reads, and
/// `is_copy_type` does not inspect a function type's parameters at all. Do not
/// reach into these for a pointee.
///
/// `is_once` picks the target, and the two differ where it matters:
/// `Type::Function` is Copy, `Type::OnceFunction` is not. Mapping it faithfully
/// keeps them from being conflated here.
///
/// It is NOT what reports a once-callable reuse, and this was measured rather
/// than assumed: the `let g = || …; g(); g();` report comes from
/// `once_callable_closures`, which is populated at `let` bindings, and it is
/// unchanged by this (1 warning before, 1 after). An `OnceFn()` PARAMETER
/// called twice is reported by neither mechanism, before this change or after
/// — a separate gap, filed rather than fixed here.
fn fn_type_from_annotation(te: &crate::ast::TypeExpr) -> Option<Type> {
    let crate::ast::TypeKind::FnType {
        params, is_once, ..
    } = &te.kind
    else {
        return None;
    };
    fn mode_marker(te: &crate::ast::TypeExpr) -> Type {
        match &te.kind {
            crate::ast::TypeKind::Ref(_) => Type::Ref(Box::new(Type::Error)),
            crate::ast::TypeKind::MutRef(_) => Type::MutRef(Box::new(Type::Error)),
            _ => Type::Error,
        }
    }
    let params = params.iter().map(mode_marker).collect();
    // The return type is not read by any consumer of this map, so it is left
    // as `Unit` rather than lowered — inventing a pointee would suggest a
    // fidelity this value does not have.
    let return_type = Box::new(Type::Unit);
    Some(if *is_once {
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
    })
}

/// Convenience wrapper: locate `fn <name>` at the program top level and
/// classify its body. Returns None if the function isn't found.
pub fn classify_top_level_fn(
    program: &Program,
    tc: &TypeCheckResult,
    fn_name: &str,
) -> Option<Classification> {
    let f = program.items.iter().find_map(|i| match i {
        Item::Function(f) if f.name == fn_name => Some(f),
        _ => None,
    })?;
    let param_types = param_types_for_function(f, tc);
    Some(classify_function_body(program, tc, &f.body, param_types))
}

/// `s[i..j]`, `v[..k]`: an index by a range slices out a new value; it does
/// not name an element of the collection.
fn is_range_index(index: &Expr) -> bool {
    matches!(index.kind, ExprKind::Range { .. })
}

/// Whether a place expression reaches its root through an element index
/// (`v[i].o`, `v[i]`), not a range slice.
fn place_has_element_index(expr: &Expr, fresh: &rustc_hash::FxHashSet<SpanKey>) -> bool {
    match &expr.kind {
        ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
            place_has_element_index(object, fresh)
        }
        ExprKind::Index { index, .. } => {
            !is_range_index(index) && !fresh.contains(&SpanKey::from_span(&expr.span))
        }
        _ => false,
    }
}

/// v2 core §4.6: a scrutinee written as a tuple, array or struct literal
/// (`match (a, b) { .. }`) is a temporary built by value, so its operands
/// move into it whatever the patterns bind: a `ref` binding borrows the
/// temporary, not `a` and `b` (B-2026-10-15-70).
fn builds_a_temporary(e: &Expr) -> bool {
    matches!(
        e.kind,
        ExprKind::Tuple(_) | ExprKind::ArrayLiteral(_) | ExprKind::StructLiteral { .. }
    )
}

/// The standard types that hold a closure only through their type
/// arguments. A range is two bounds, so `(1..n + 1).filter(|i| ..).collect()`
/// is a chain whose root holds no closure, like `v.iter()`'s
/// (B-2026-11-03-20). They are asked before the user-type tables, which
/// list some of them too.
const STANDARD_CLOSURE_FREE: &[&str] = &[
    "String",
    "Vec",
    "VecDeque",
    "Map",
    "Set",
    "SortedMap",
    "SortedSet",
    "Option",
    "Result",
    "Range",
    "RangeInclusive",
    "RangeFrom",
    "RangeTo",
    "RangeToInclusive",
    "RangeFull",
];

/// Whether a value of `ty` can hold no closure (B-2026-10-29-43): scalars,
/// strings, the standard collections, `Option`, `Result` and ranges over
/// such types, and a user struct or enum (plain or `shared`) whose fields
/// hold none either, read from the typechecker's tables
/// (`ps.iter().any(|p| p.name == name)` over a `Vec[P]` of plain records,
/// B-2026-11-07-4). A type parameter's argument or a `dyn` might hold one. `seen` cuts a recursive type off at its second visit;
/// `params` are the generic parameters in scope, whose arguments the
/// caller has already checked.
fn holds_no_closure_in(
    ty: &Type,
    tc: Option<&TypeCheckResult>,
    seen: &mut Vec<String>,
    params: &[String],
) -> bool {
    let rec = |t: &Type, seen: &mut Vec<String>| holds_no_closure_in(t, tc, seen, params);
    match ty {
        Type::Int(_)
        | Type::UInt(_)
        | Type::Float(_)
        | Type::Bool
        | Type::Char
        | Type::Str
        | Type::Unit
        | Type::Never => true,
        Type::Ref(t) | Type::MutRef(t) => rec(t, seen),
        Type::Tuple(ts) => ts.iter().all(|t| rec(t, seen)),
        Type::Array { element, .. } | Type::Slice { element, .. } => rec(element, seen),
        Type::Named { name, args } if args.is_empty() && params.contains(name) => true,
        Type::Shared(name) => tc.is_some_and(|tc| user_type_holds_no_closure(tc, name, &[], seen)),
        Type::Named { name, args } if STANDARD_CLOSURE_FREE.contains(&name.as_str()) => {
            args.iter().all(|t| rec(t, seen))
        }
        Type::Named { name, args }
            if tc.is_some_and(|tc| {
                tc.struct_info.contains_key(name) || tc.enum_info.contains_key(name)
            }) =>
        {
            args.iter().all(|t| rec(t, seen))
                && tc.is_some_and(|tc| user_type_holds_no_closure(tc, name, args, seen))
        }
        _ => false,
    }
}

/// Whether every field of the user struct or enum `name` holds no closure.
/// A generic parameter's field is the caller's argument, already checked.
fn user_type_holds_no_closure(
    tc: &TypeCheckResult,
    name: &str,
    args: &[Type],
    seen: &mut Vec<String>,
) -> bool {
    if seen.iter().any(|n| n == name) {
        return true;
    }
    seen.push(name.to_string());
    let ok = if let Some(si) = tc.struct_info.get(name) {
        si.generic_params.len() == args.len()
            && si
                .fields
                .iter()
                .all(|(_, t, _)| holds_no_closure_in(t, Some(tc), seen, &si.generic_params))
    } else if let Some(ei) = tc.enum_info.get(name) {
        ei.generic_params.len() == args.len()
            && ei.variants.iter().all(|(_, v)| match v {
                VariantTypeInfo::Unit => true,
                VariantTypeInfo::Tuple(ts) => ts
                    .iter()
                    .all(|t| holds_no_closure_in(t, Some(tc), seen, &ei.generic_params)),
                VariantTypeInfo::Struct(fs) => fs
                    .iter()
                    .all(|(_, t)| holds_no_closure_in(t, Some(tc), seen, &ei.generic_params)),
            })
    } else {
        false
    };
    seen.pop();
    ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cfg::{build_cfg_with_classification, UseKind};
    use crate::{parse, resolve, typecheck};

    fn classify(
        src: &str,
    ) -> (
        FxHashMap<SpanKey, UseKind>,
        crate::ast::Program,
        TypeCheckResult,
    ) {
        let parsed = parse(src);
        assert!(
            parsed.errors.is_empty(),
            "parse errors: {:?}",
            parsed.errors
        );
        let resolved = resolve(&parsed.program);
        assert!(
            resolved.errors.is_empty(),
            "resolve errors: {:?}",
            resolved.errors
        );
        let tc = typecheck(&parsed.program, &resolved);
        let class = classify_top_level_fn(&parsed.program, &tc, "main").expect("expected fn main");
        (class.kinds, parsed.program, tc)
    }

    /// Classify and also return the sink-arg span set — used by the
    /// trigger-3 detection tests (round 12.12).
    fn classify_full(src: &str) -> (Classification, crate::ast::Program, TypeCheckResult) {
        let parsed = parse(src);
        assert!(
            parsed.errors.is_empty(),
            "parse errors: {:?}",
            parsed.errors
        );
        let resolved = resolve(&parsed.program);
        assert!(
            resolved.errors.is_empty(),
            "resolve errors: {:?}",
            resolved.errors
        );
        let tc = typecheck(&parsed.program, &resolved);
        let class = classify_top_level_fn(&parsed.program, &tc, "main").expect("expected fn main");
        (class, parsed.program, tc)
    }

    fn count_kinds(class: &FxHashMap<SpanKey, UseKind>) -> (usize, usize) {
        let mut consumes = 0;
        let mut reads = 0;
        for k in class.values() {
            match k {
                UseKind::Consume => consumes += 1,
                UseKind::Read => reads += 1,
                // `Reassign` / `Define` are CFG-only rebind markers (the
                // classifier's `class` map never holds them); count neither.
                UseKind::Reassign | UseKind::Define => {}
            }
        }
        (consumes, reads)
    }

    #[test]
    fn copy_value_let_rhs_stays_read() {
        // i32 is Copy — even in a consuming let-RHS position, the use is
        // recorded as Read by the classifier.
        let (class, _, _) = classify(
            "fn main() {\n\
                 let x = 1;\n\
                 let y = x;\n\
             }",
        );
        let (consumes, _reads) = count_kinds(&class);
        assert_eq!(consumes, 0, "no Copy consumes expected, got {consumes}");
    }

    #[test]
    fn non_copy_let_rhs_is_consume() {
        let (class, _, _) = classify(
            "struct Box { v: i32 }\n\
             fn main() {\n\
                 let b = Box { v: 1 };\n\
                 let c = b;\n\
             }",
        );
        // `c = b` should record `b`'s identifier-use as Consume.
        let consumes: Vec<_> = class
            .iter()
            .filter(|(_, k)| **k == UseKind::Consume)
            .collect();
        assert!(
            !consumes.is_empty(),
            "expected at least one Consume; got {:?}",
            class
        );
    }

    #[test]
    fn ref_arg_is_read_not_consume() {
        // A function with a `ref` param — the call argument is a borrow
        // position even on a non-Copy value.
        let src = "struct Box { v: i32 }\n\
                   fn use_ref(b: ref Box) -> i32 { b.v }\n\
                   fn main() {\n\
                       let b = Box { v: 1 };\n\
                       let _x = use_ref(b);\n\
                       let _y = b;\n\
                   }";
        let (class, _, _) = classify(src);
        // `b` appears in two use positions — the call-arg (ref → read) and
        // the trailing `let _y = b;` (let RHS → consume). Exactly one
        // Consume on `b`.
        let consumes = class.values().filter(|k| **k == UseKind::Consume).count();
        assert_eq!(consumes, 1, "expected exactly 1 Consume, got {}", consumes);
    }

    #[test]
    fn mut_ref_arg_is_read_not_consume() {
        let src = "struct Box { v: i32 }\n\
                   fn use_mut(b: mut ref Box) -> i32 { b.v }\n\
                   fn main() {\n\
                       let mut b = Box { v: 1 };\n\
                       let _x = use_mut(mut b);\n\
                       let _y = b;\n\
                   }";
        let (class, _, _) = classify(src);
        let consumes = class.values().filter(|k| **k == UseKind::Consume).count();
        assert_eq!(consumes, 1);
    }

    #[test]
    fn owned_call_arg_is_consume() {
        let src = "struct Box { v: i32 }\n\
                   fn take(b: Box) -> i32 { b.v }\n\
                   fn main() {\n\
                       let b = Box { v: 1 };\n\
                       let _x = take(b);\n\
                   }";
        let (class, _, _) = classify(src);
        let consumes = class.values().filter(|k| **k == UseKind::Consume).count();
        assert_eq!(consumes, 1, "owned arg `take(b)` should consume `b`");
    }

    #[test]
    fn if_condition_is_read_branch_assignment_is_consume() {
        let src = "struct Box { v: i32 }\n\
                   fn main() {\n\
                       let b = Box { v: 1 };\n\
                       let cond = true;\n\
                       if cond {\n\
                           let _y = b;\n\
                       }\n\
                   }";
        let (class, _, _) = classify(src);
        // `cond` is bool (Copy) — never Consume. `b` in the then-block let
        // RHS is the only Consume.
        let consumes = class.values().filter(|k| **k == UseKind::Consume).count();
        assert_eq!(consumes, 1);
    }

    #[test]
    fn integration_branch_consume_then_outer_read_predicate_fires() {
        // End-to-end: classify → build_cfg_with_classification →
        // dominator → rc_candidates. The branch consumes `b`; the
        // outer use after the if reads `b`. Expect a witness.
        let src = "struct Box { v: i32 }\n\
                   fn take(b: Box) -> i32 { b.v }\n\
                   fn main() {\n\
                       let b = Box { v: 1 };\n\
                       let cond = true;\n\
                       if cond {\n\
                           let _x = take(b);\n\
                       }\n\
                       let _y = b;\n\
                   }";
        let parsed = parse(src);
        assert!(parsed.errors.is_empty());
        let resolved = resolve(&parsed.program);
        assert!(resolved.errors.is_empty());
        let tc = typecheck(&parsed.program, &resolved);
        let class = classify_top_level_fn(&parsed.program, &tc, "main").unwrap();

        let main = parsed
            .program
            .items
            .iter()
            .find_map(|i| match i {
                Item::Function(f) if f.name == "main" => Some(f),
                _ => None,
            })
            .unwrap();
        let cfg = build_cfg_with_classification(&main.body, &class, &[]);
        let dom = crate::dominator::compute_dominators(&cfg);
        let candidates = crate::rc_predicate::rc_candidates(&cfg, &dom);
        assert!(
            candidates.contains_key("b"),
            "expected RC witness on `b`; got candidates: {:?}",
            candidates.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn linear_consume_no_witness_in_predicate() {
        // Sequential consume + read on the same path: the consume block
        // dominates the read block, predicate must not fire.
        let src = "struct Box { v: i32 }\n\
                   fn take(b: Box) -> i32 { b.v }\n\
                   fn main() {\n\
                       let b = Box { v: 1 };\n\
                       let _x = take(b);\n\
                       let _y = 0;\n\
                   }";
        let parsed = parse(src);
        let resolved = resolve(&parsed.program);
        let tc = typecheck(&parsed.program, &resolved);
        let class = classify_top_level_fn(&parsed.program, &tc, "main").unwrap();
        let main = parsed
            .program
            .items
            .iter()
            .find_map(|i| match i {
                Item::Function(f) if f.name == "main" => Some(f),
                _ => None,
            })
            .unwrap();
        let cfg = build_cfg_with_classification(&main.body, &class, &[]);
        let dom = crate::dominator::compute_dominators(&cfg);
        let candidates = crate::rc_predicate::rc_candidates(&cfg, &dom);
        assert!(
            !candidates.contains_key("b"),
            "linear consume must not produce a predicate witness"
        );
    }

    /// B-2026-08-30-10 — the read-only half of
    /// `match_arm_binding_consumes_scrutinee` below. An arm that BINDS a
    /// payload but only READS it leaves the scrutinee whole, so nothing here
    /// may be recorded as a Consume; the second `match` is the use that the
    /// old "does any arm bind?" rule reported as a use-after-move.
    #[test]
    fn readonly_match_arm_does_not_consume_scrutinee() {
        let src = "fn main() {\n\
                       let opt: Option[String] = Some(\"hi\");\n\
                       match opt { Some(s) => { println(s); } None => {} }\n\
                       match opt { Some(t) => { println(t); } None => {} }\n\
                   }";
        let (class, _, _) = classify(src);
        let consumes = class.values().filter(|k| **k == UseKind::Consume).count();
        assert_eq!(
            consumes, 0,
            "a read-only arm must not consume its scrutinee; got {consumes} consume(s)"
        );
    }

    /// B-2026-08-30-10 — the guard in the other direction: an arm that hands
    /// its binding to a consuming callee DOES move the scrutinee, so the
    /// warning must survive. Distinct from the test below, whose arm yields the
    /// binding as the match's own value.
    #[test]
    fn arm_that_moves_its_binding_still_consumes_scrutinee() {
        let src = "fn eat(s: String) { println(s) }\n\
                   fn main() {\n\
                       let opt: Option[String] = Some(\"hi\");\n\
                       match opt { Some(s) => { eat(s); } None => {} }\n\
                       match opt { Some(t) => { println(t); } None => {} }\n\
                   }";
        let (class, _, _) = classify(src);
        let consumes = class.values().filter(|k| **k == UseKind::Consume).count();
        assert!(
            consumes >= 1,
            "an arm that moves its binding out must consume the scrutinee; got {consumes}"
        );
    }

    #[test]
    fn match_arm_binding_consumes_scrutinee() {
        // Non-Copy scrutinee (`Option[String]`) — the `Some(s)` arm YIELDS `s`
        // as the match's value, so the binding escapes the arm and the
        // scrutinee identifier is recorded as Consume per design.md § Consume
        // Predicate step 4. B-2026-08-30-10 narrowed the rule from "any arm
        // binds" to "an arm moves what it bound"; this shape satisfies both,
        // which is why it reads the same before and after.
        let src = "fn main() {\n\
                       let opt: Option[String] = Some(\"hi\");\n\
                       let _ = match opt { Some(s) => s, None => \"\" };\n\
                   }";
        let (class, _, _) = classify(src);
        let consumes = class.values().filter(|k| **k == UseKind::Consume).count();
        assert!(
            consumes >= 1,
            "binding-arm match on non-Copy scrutinee `opt` should record at least one Consume; got {consumes}"
        );
    }

    #[test]
    fn match_with_no_binding_arms_is_read() {
        // No arm binds anything — scrutinee stays Read even on non-Copy
        // (mirrors design.md § Consume Predicate step 4).
        let src = "fn main() {\n\
                       let opt: Option[String] = Some(\"hi\");\n\
                       let _ = match opt { Some(_) => 1, None => 0 };\n\
                   }";
        let (class, _, _) = classify(src);
        let consumes = class.values().filter(|k| **k == UseKind::Consume).count();
        assert_eq!(
            consumes, 0,
            "non-binding arms should not record any Consume on the scrutinee; got {consumes}"
        );
    }

    #[test]
    fn return_value_is_consume() {
        let src = "struct Box { v: i32 }\n\
                   fn make() -> Box {\n\
                       let b = Box { v: 1 };\n\
                       return b;\n\
                   }\n\
                   fn main() {\n\
                       let _x = make();\n\
                   }";
        let parsed = parse(src);
        let resolved = resolve(&parsed.program);
        let tc = typecheck(&parsed.program, &resolved);
        let class = classify_top_level_fn(&parsed.program, &tc, "make").unwrap();
        let consumes = class
            .kinds
            .values()
            .filter(|k| **k == UseKind::Consume)
            .count();
        assert_eq!(consumes, 1, "`return b` should consume `b`");
    }

    #[test]
    fn struct_literal_field_value_is_consume() {
        let src = "struct Inner { v: i32 }\n\
                   struct Outer { inner: Inner }\n\
                   fn main() {\n\
                       let i = Inner { v: 1 };\n\
                       let _o = Outer { inner: i };\n\
                   }";
        let (class, _, _) = classify(src);
        let consumes = class.values().filter(|k| **k == UseKind::Consume).count();
        assert_eq!(
            consumes, 1,
            "struct-literal field value `inner: i` should consume `i`"
        );
    }

    // ── Round 12.12: trigger-3 sink-arg detection ─────────────────────

    #[test]
    fn mut_ref_self_owned_arg_is_sink_arg() {
        // `bag.insert(0, w)` where `insert` takes `mut ref self`: the
        // owned arg `w` is marked as a sink-arg so the CFG lowers it
        // into a sibling sink block.
        let src = "struct Widget { value: i64 }\n\
                   struct Bag { count: i64 }\n\
                   impl Bag {\n\
                       fn insert(mut ref self, key: i64, value: Widget) { }\n\
                   }\n\
                   fn main() {\n\
                       let w = Widget { value: 42 };\n\
                       let mut bag = Bag { count: 0 };\n\
                       bag.insert(0, w);\n\
                   }";
        let (class, _, _) = classify_full(src);
        // Exactly one sink-arg span — the `w` argument expression.
        // The literal `0` is not consumed (Copy-ish), so even though
        // we mark every non-mut-marker arg of a mut-ref-self method,
        // we should still detect the structurally-relevant one.
        assert!(
            !class.sink_arg_spans.is_empty(),
            "expected at least one sink-arg span for `bag.insert(0, w)`"
        );
    }

    #[test]
    fn mut_ref_self_mut_marker_arg_is_not_sink() {
        // Receiver is `mut ref self`, but the arg has an explicit `mut`
        // marker (a borrow, not a consume) — must NOT be marked.
        let src = "struct Widget { value: i64 }\n\
                   struct Bag { count: i64 }\n\
                   impl Bag {\n\
                       fn touch(mut ref self, w: mut ref Widget) { }\n\
                   }\n\
                   fn main() {\n\
                       let mut w = Widget { value: 42 };\n\
                       let mut bag = Bag { count: 0 };\n\
                       bag.touch(mut w);\n\
                   }";
        let (class, _, _) = classify_full(src);
        assert!(
            class.sink_arg_spans.is_empty(),
            "mut-borrowed arg of mut-ref-self method must not be a sink-arg"
        );
    }

    #[test]
    fn owned_self_method_arg_is_not_sink() {
        // Receiver is owned `self`, not `mut ref self` — no container
        // store flavor; sink-arg set must be empty.
        let src = "struct Widget { value: i64 }\n\
                   impl Widget {\n\
                       fn merge(self, other: Widget) { }\n\
                   }\n\
                   fn main() {\n\
                       let a = Widget { value: 1 };\n\
                       let b = Widget { value: 2 };\n\
                       a.merge(b);\n\
                   }";
        let (class, _, _) = classify_full(src);
        assert!(
            class.sink_arg_spans.is_empty(),
            "owned-self method args must not be sink-args"
        );
    }

    #[test]
    fn ref_self_method_arg_is_not_sink() {
        let src = "struct Widget { value: i64 }\n\
                   struct Bag { count: i64 }\n\
                   impl Bag {\n\
                       fn read(ref self, w: Widget) { }\n\
                   }\n\
                   fn main() {\n\
                       let w = Widget { value: 42 };\n\
                       let bag = Bag { count: 0 };\n\
                       bag.read(w);\n\
                   }";
        let (class, _, _) = classify_full(src);
        assert!(
            class.sink_arg_spans.is_empty(),
            "ref-self method args must not be sink-args"
        );
    }

    // ── Round 12.18: projection-receiver consume ──────────────────

    #[test]
    fn owned_self_on_field_consumes_root() {
        // `c.inner.unwrap()` where unwrap takes owned self: the
        // receiver `c.inner` is a partial move of `c`. The classifier
        // must tag `c` as Consume even though the parser aliases
        // `MethodCall.span == receiver.span`, which would otherwise
        // make `expr_is_copy(c.inner)` query the method's return
        // type (`i64` here, Copy) and demote the consume to Read.
        let src = "struct Container { inner: Inner }\n\
                   struct Inner { value: i64 }\n\
                   impl Inner {\n\
                       fn unwrap(self) -> i64 { self.value }\n\
                   }\n\
                   fn main() {\n\
                       let c = Container { inner: Inner { value: 1 } };\n\
                       let _ = c.inner.unwrap();\n\
                   }";
        let (class, _, _) = classify_full(src);
        let consumes = class
            .kinds
            .values()
            .filter(|k| **k == UseKind::Consume)
            .count();
        assert!(
            consumes >= 1,
            "owned-self on projection receiver should record at least one Consume; \
             got {consumes} consumes in {:?}",
            class.kinds
        );
    }

    #[test]
    fn owned_self_on_nested_field_consumes_root() {
        // Two-level projection: `c.outer.inner.unwrap()`.
        let src = "struct Wrap { outer: Container }\n\
                   struct Container { inner: Inner }\n\
                   struct Inner { value: i64 }\n\
                   impl Inner {\n\
                       fn unwrap(self) -> i64 { self.value }\n\
                   }\n\
                   fn main() {\n\
                       let c = Wrap { outer: Container { inner: Inner { value: 1 } } };\n\
                       let _ = c.outer.inner.unwrap();\n\
                   }";
        let (class, _, _) = classify_full(src);
        let consumes = class
            .kinds
            .values()
            .filter(|k| **k == UseKind::Consume)
            .count();
        assert!(
            consumes >= 1,
            "owned-self on nested projection should record Consume on root; \
             got {consumes} consumes"
        );
    }

    #[test]
    fn ref_self_on_projection_does_not_consume_root() {
        // Counterpart: `c.inner.read_only(self: ref self)` — the
        // receiver is *not* consumed. The root must stay Read.
        let src = "struct Container { inner: Inner }\n\
                   struct Inner { value: i64 }\n\
                   impl Inner {\n\
                       fn peek(ref self) -> i64 { self.value }\n\
                   }\n\
                   fn main() {\n\
                       let c = Container { inner: Inner { value: 1 } };\n\
                       let _ = c.inner.peek();\n\
                   }";
        let (class, _, _) = classify_full(src);
        let consumes = class
            .kinds
            .values()
            .filter(|k| **k == UseKind::Consume)
            .count();
        assert_eq!(
            consumes, 0,
            "ref-self method on projection must NOT tag the root as Consume; \
             got {:?}",
            class.kinds
        );
    }

    // ── Round 12.14: ConsumeOrigin tagging ─────────────────────────

    /// Helper: collect every Consume span and its origin (defaulting
    /// absent entries to `Direct`).
    fn consume_origins_by_line(class: &Classification) -> Vec<(usize, ConsumeOrigin)> {
        let mut out = Vec::new();
        for (key, kind) in &class.kinds {
            if *kind != UseKind::Consume {
                continue;
            }
            let origin = class
                .consume_origins
                .get(key)
                .copied()
                .unwrap_or(ConsumeOrigin::Direct);
            // The SpanKey doesn't expose its line directly, but we
            // can recover it by matching against the Direct catch-all
            // — for these tests, line-precision isn't required, so we
            // just collect origins.
            let _ = key;
            out.push((0, origin));
        }
        out
    }

    #[test]
    fn closure_capture_consume_records_closure_capture_origin() {
        // `let h = || apply(cfg);` — `apply` takes owned non-Copy, so
        // the capture-position identifier-leaf for `cfg` is tagged
        // Consume with origin `ClosureCapture`.
        let src = "struct Config { name: i64 }\n\
                   fn apply(c: Config) { }\n\
                   fn make(cfg: Config) {\n\
                       let h = || apply(cfg);\n\
                       let _ = h;\n\
                   }";
        let parsed = parse(src);
        assert!(parsed.errors.is_empty(), "parse: {:?}", parsed.errors);
        let resolved = resolve(&parsed.program);
        assert!(resolved.errors.is_empty(), "resolve: {:?}", resolved.errors);
        let tc = typecheck(&parsed.program, &resolved);
        let class = classify_top_level_fn(&parsed.program, &tc, "make").expect("expected fn make");

        let origins = consume_origins_by_line(&class);
        assert!(
            origins
                .iter()
                .any(|(_, o)| *o == ConsumeOrigin::ClosureCapture),
            "expected at least one ClosureCapture origin; got {:?}",
            origins
        );
    }

    #[test]
    fn mut_ref_self_sink_arg_records_container_store_origin() {
        // `bag.insert(0, w)` with `insert(mut ref self, _, value: Widget)`:
        // the `w` identifier-leaf inside the sink-arg position is
        // tagged Consume with origin `ContainerStore`.
        let src = "struct Widget { value: i64 }\n\
                   struct Bag { count: i64 }\n\
                   impl Bag {\n\
                       fn insert(mut ref self, key: i64, value: Widget) { }\n\
                   }\n\
                   fn main() {\n\
                       let w = Widget { value: 42 };\n\
                       let mut bag = Bag { count: 0 };\n\
                       bag.insert(0, w);\n\
                   }";
        let (class, _, _) = classify_full(src);
        let origins = consume_origins_by_line(&class);
        assert!(
            origins
                .iter()
                .any(|(_, o)| *o == ConsumeOrigin::ContainerStore),
            "expected at least one ContainerStore origin for the sink-arg `w`; got {:?}",
            origins
        );
    }

    #[test]
    fn direct_consume_has_no_explicit_origin_entry() {
        // `let c = b;` — non-Copy let-RHS — is a Consume with no
        // closure body / no sink-arg context; the classifier must
        // NOT record a non-Direct origin (defaulting via absence).
        let src = "struct Box { v: i32 }\n\
                   fn main() {\n\
                       let b = Box { v: 1 };\n\
                       let c = b;\n\
                   }";
        let (class, _, _) = classify_full(src);
        // At least one Consume exists.
        let consumes = class
            .kinds
            .values()
            .filter(|k| **k == UseKind::Consume)
            .count();
        assert!(consumes >= 1, "expected at least 1 Consume");
        // No Consume span should carry a non-Direct origin tag.
        assert!(
            class.consume_origins.is_empty(),
            "direct consumes must not populate consume_origins; got {:?}",
            class.consume_origins
        );
    }

    #[test]
    fn closure_capture_origin_does_not_leak_outside_closure() {
        // After walking a closure body, subsequent direct consumes in
        // the outer function must not pick up the ClosureCapture tag.
        let src = "struct Config { name: i64 }\n\
                   fn apply(c: Config) { }\n\
                   fn make(cfg: Config, other: Config) {\n\
                       let h = || apply(cfg);\n\
                       let _ = h;\n\
                       apply(other);\n\
                   }";
        let parsed = parse(src);
        assert!(parsed.errors.is_empty());
        let resolved = resolve(&parsed.program);
        assert!(resolved.errors.is_empty());
        let tc = typecheck(&parsed.program, &resolved);
        let class = classify_top_level_fn(&parsed.program, &tc, "make").expect("expected fn make");

        // Two Consume sites with non-Direct origin would mean the
        // outer `apply(other)` was tagged. The closure capture (cfg)
        // is the only ClosureCapture; `other` must default to Direct
        // (i.e. absent from consume_origins).
        let closure_capture_count = class
            .consume_origins
            .values()
            .filter(|o| **o == ConsumeOrigin::ClosureCapture)
            .count();
        assert_eq!(
            closure_capture_count, 1,
            "expected exactly 1 ClosureCapture origin (cfg only); got {:?}",
            class.consume_origins
        );
    }

    // ── Round 12.19: reassignment-marker emission ─────────────────────

    #[test]
    fn bare_identifier_assign_target_records_reassign() {
        // `x = 2;` with bare-identifier LHS — the LHS span carries
        // UseKind::Reassign. The `2` literal contributes no use site.
        let src = "fn main() {\n\
                       let mut x = 1;\n\
                       x = 2;\n\
                   }";
        let (class, _, _) = classify(src);
        let reassigns: Vec<_> = class
            .iter()
            .filter(|(_, k)| **k == UseKind::Reassign)
            .collect();
        assert_eq!(
            reassigns.len(),
            1,
            "expected exactly one Reassign marker, got {:?}",
            class
        );
    }

    #[test]
    fn whole_element_assign_target_records_placed_reassign() {
        // B-2026-08-04-18 REPLACES round 12.19's
        // `field_assign_target_does_not_emit_reassign`, which pinned the
        // opposite. `s.value = 2` IS a rebinding — of `s.value` — and the
        // marker now carries that place so the predicate can scope the
        // kill to it. The place is what makes this safe: without it the
        // marker would kill a move of the whole `s`.
        let src = "struct S { value: i64 }\n\
                   fn main() {\n\
                       let mut s = S { value: 1 };\n\
                       s.value = 2;\n\
                   }";
        let (class, _, _) = classify_full(src);
        let reassigns: Vec<_> = class
            .kinds
            .iter()
            .filter(|(_, k)| **k == UseKind::Reassign)
            .collect();
        assert_eq!(
            reassigns.len(),
            1,
            "whole-element field assign must emit one Reassign marker; got {:?}",
            class.kinds
        );
        let (span, _) = reassigns[0];
        assert_eq!(
            class.consume_places.get(span),
            Some(&vec![PlaceSeg::Field("value".to_string())]),
            "the marker must carry the assigned element's place; places={:?}",
            class.consume_places
        );
    }

    #[test]
    fn tuple_element_assign_target_records_placed_reassign() {
        // The tuple spelling of the above — the shape B-2026-08-04-18 was
        // reported against.
        let src = "fn main() {\n\
                       let mut t: (i64, i64) = (1, 2);\n\
                       t.0 = 3;\n\
                   }";
        let (class, _, _) = classify_full(src);
        let reassigns: Vec<_> = class
            .kinds
            .iter()
            .filter(|(_, k)| **k == UseKind::Reassign)
            .collect();
        assert_eq!(reassigns.len(), 1, "got {:?}", class.kinds);
        assert_eq!(
            class.consume_places.get(reassigns[0].0),
            Some(&vec![PlaceSeg::TupleIndex(0)]),
            "places={:?}",
            class.consume_places
        );
    }

    #[test]
    fn index_assign_target_emits_no_reassign() {
        // `v[i] = x` names a DYNAMIC element, so it can statically kill
        // nothing and must stay on the reading walk. Recording it as a
        // Reassign — with any place — would let one element's store
        // suppress a move-out of a different element.
        let src = "fn main() {\n\
                       let mut v: Vec[i64] = Vec.new();\n\
                       v.push(1);\n\
                       v[0] = 3;\n\
                   }";
        let (class, _, _) = classify(src);
        let reassigns = class.values().filter(|k| **k == UseKind::Reassign).count();
        assert_eq!(
            reassigns, 0,
            "index-assign LHS must not emit a Reassign marker; got {:?}",
            class
        );
    }

    // ── Round 12.20: once-callable closure call-site consume ────────

    #[test]
    fn once_callable_closure_first_call_is_consume() {
        // `let f = || apply(cfg);` — the body consumes `cfg` (non-Copy
        // owned outer binding) → f is once-callable. The call site
        // `f()` must be tagged as a Consume of f so the UAM predicate
        // can fire on a subsequent `f()`.
        let src = "struct Config { name: i64 }\n\
                   fn apply(c: Config) { }\n\
                   fn main() {\n\
                       let cfg = Config { name: 1 };\n\
                       let f = || apply(cfg);\n\
                       f();\n\
                   }";
        let (class, _, _) = classify(src);
        // At least one Consume tagged on an `f` use — that's the call.
        let f_consumes: Vec<_> = class
            .iter()
            .filter(|(_, k)| **k == UseKind::Consume)
            .collect();
        assert!(
            !f_consumes.is_empty(),
            "expected at least one Consume tag for f's call site; got {:?}",
            class
        );
    }

    #[test]
    fn repeatable_closure_call_is_read() {
        // Closure body only reads (Copy field) → no ClosureCapture
        // origin → not once-callable → call site stays Read.
        let src = "struct Config { value: i64 }\n\
                   fn main() {\n\
                       let cfg = Config { value: 1 };\n\
                       let f = || cfg.value;\n\
                       let _a = f();\n\
                       let _b = f();\n\
                   }";
        let (class, _, _) = classify(src);
        // Two `f()` call sites — both Read because cfg.value is i64
        // (Copy) and no capture-by-ownership occurred. The call-site
        // identifier-leaves of f should NOT be tagged Consume.
        let f_consumes: Vec<_> = class
            .iter()
            .filter(|(_, k)| **k == UseKind::Consume)
            .collect();
        // The let-RHS `f` in `let _a = f();` is NOT a Consume because
        // the call returns i64 (Copy). And both calls of f are Read.
        // So no Consume tags expected for f.
        assert_eq!(
            f_consumes.len(),
            0,
            "no Consume tags expected when closure is repeatable; got {:?}",
            class
        );
    }

    #[test]
    fn explicit_ref_closure_only_reading_capture_is_repeatable() {
        // `let f = ref || println(name);` — explicit ref capture mode +
        // body only reads. No ClosureCapture origin emitted, so f is
        // not once-callable. (The classifier doesn't model the
        // CaptureModeViolation E0504 case where ref is declared but
        // body consumes — that's a hard error caught earlier.)
        let src = "fn main() {\n\
                       let name = 1;\n\
                       let f = ref || name;\n\
                       f();\n\
                       f();\n\
                   }";
        let (class, _, _) = classify(src);
        let f_consumes = class.values().filter(|k| **k == UseKind::Consume).count();
        assert_eq!(
            f_consumes, 0,
            "ref-capture closure with reading body must not produce Consumes; got {:?}",
            class
        );
    }

    #[test]
    fn second_let_with_non_closure_rhs_does_not_taint_once_callable_set() {
        // After `let f = || consume_capture(cfg)`, walking `let g = 1`
        // must not perturb f's once-callability — the once-callable
        // detection only fires when the RHS itself is a closure.
        let src = "struct Config { name: i64 }\n\
                   fn apply(c: Config) { }\n\
                   fn main() {\n\
                       let cfg = Config { name: 1 };\n\
                       let f = || apply(cfg);\n\
                       let g = 1;\n\
                       f();\n\
                   }";
        let (class, _, _) = classify(src);
        // f's call site must be Consume.
        let consumes_count = class.values().filter(|k| **k == UseKind::Consume).count();
        // Expected: cfg in `apply(cfg)` (ClosureCapture-tagged) +
        // f's call site (Direct-tagged). Two Consumes.
        assert!(
            consumes_count >= 2,
            "expected at least two Consumes (capture + call); got {} ({:?})",
            consumes_count,
            class
        );
    }

    #[test]
    fn reassign_target_not_double_counted_as_read() {
        // The bare-ident LHS of an Assign goes onto the Reassign-only
        // path; it must not also leave a Read entry behind. Pin that by
        // verifying the let-RHS reads (`let _y = x;`) are exactly the
        // Read sites the classifier produces.
        let src = "fn main() {\n\
                       let mut x = 1;\n\
                       let _y = x;\n\
                       x = 2;\n\
                   }";
        let (class, _, _) = classify(src);
        let reads = class.values().filter(|k| **k == UseKind::Read).count();
        let reassigns = class.values().filter(|k| **k == UseKind::Reassign).count();
        // One Read on `x` in `let _y = x;` (Copy → Read), one Reassign
        // on the LHS of `x = 2;`. No third Read.
        assert_eq!(
            reads, 1,
            "expected exactly one Read (let-RHS use of x); got {:?}",
            class
        );
        assert_eq!(
            reassigns, 1,
            "expected exactly one Reassign (LHS of x = 2); got {:?}",
            class
        );
    }
}
