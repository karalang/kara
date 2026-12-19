// src/effectchecker.rs

//! Effect system analysis for the Kāra language.
//!
//! Infers effects for private functions by tracing the call graph,
//! verifies public function effect declarations match their bodies,
//! and detects effect conflicts for auto-concurrency analysis.

use crate::ast::*;
use crate::intern::{Interner, Symbol};
use crate::manifest::{CompileProfile, ProfileConfig};
use crate::resolver::SpanKey;
use crate::token::Span;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

mod bounds;
mod drop_edges;
mod dyn_effects;
mod effect_vars;
pub(crate) mod elem_impls;
mod extern_ffi;
mod fn_values;
mod gpu_effect_gate;
mod inference;
mod modbind_synth;
mod no_effect;
mod profile_compat;
mod pure_loop;
mod sig_bounds;
mod stored_charges;
mod subtyping;
mod target_gate;
pub mod unused_effect;
mod verify;

pub use elem_impls::{ElemImplIndex, TypeImpls};
pub use unused_effect::UnusedEffect;

use modbind_synth::ModBindingInfo;

// ── Configuration ───────────────────────────────────────────────

/// Policy for effect declarations on public functions.
///
/// Mirrors the `public_effects` knob in `kara.toml`:
/// - `Declared` (default): every `pub fn` must declare its effects; the
///   compiler verifies the declaration matches the inferred set.
/// - `Inferred`: `pub fn` effects may be left undeclared and are inferred
///   from the body (same treatment as private functions). If a `pub fn`
///   does write an explicit `with ...` clause, it is still verified —
///   writing the declaration is an implicit per-function opt-in. This
///   mode targets prototyping and application crates where the stability
///   contract of declared effects isn't worth the annotation cost.
///
/// Does not affect private-function inference or trait method policy —
/// trait method rules are specified separately in `docs/design.md`
/// § Trait Coherence and Effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PublicEffectsPolicy {
    #[default]
    Declared,
    Inferred,
}

// ── Core Types ──────────────────────────────────────────────────

/// A single effect: a verb applied to a resource.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Effect {
    pub verb: EffectVerbKind,
    pub resource: String,
}

/// An effect as a `with` clause writes it: `writes(Stdout)`, and a verb with
/// no resource bare, `blocks` rather than `blocks()`, which would not parse
/// (B-2026-11-16-213). Every user-facing rendering of an effect goes through
/// this: diagnostics, `karac explain`, `karac query effects`, JSON.
impl std::fmt::Display for Effect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.resource.is_empty() {
            true => f.write_str(&verb_name(&self.verb)),
            false => write!(f, "{}({})", verb_name(&self.verb), self.resource),
        }
    }
}

/// Whether a declared effect clause covers `effect`, wherever a declared set
/// is checked as a ceiling: a public function's `with`, the fixed part of
/// `with E ...`, a trait method's ceiling, and a function-typed slot.
/// `blocks` admits `suspends` (core-semantics §11.8): a clause that lets a
/// function hold its worker while it waits also lets it give the worker up,
/// so no `blocks` declaration has to change when a callee moves to
/// `suspends`. The other way round is refused: `suspends` alone promises
/// never to hold the worker.
pub(crate) fn declared_admits(declared: &HashSet<Effect>, effect: &Effect) -> bool {
    declared.contains(effect)
        || (effect.verb == EffectVerbKind::Suspends
            && declared
                .iter()
                .any(|d| d.verb == EffectVerbKind::Blocks && d.resource == effect.resource))
}

/// The resource an effect of the every-effect set names: "any value of the
/// verb's class". No source clause can write it, so no declaration admits it,
/// and `#[no_effect(verb(R))]` forbids it for every `R` (`no_effect.rs`).
pub(crate) const EVERY_RESOURCE: &str = "*";

/// Every effect, as one set: what a callee the checker cannot see into has
/// (design.md § 15, an `extern` function with no `with` clause; core-semantics
/// § 12). Each resource verb on [`EVERY_RESOURCE`], `allocates(Heap)` named
/// as well so the default-permitted check and `#[no_effect(allocates(Heap))]`
/// both see it, and the capability verbs. `suspends` is left out: a foreign
/// call cannot yield to the scheduler, and `blocks` already admits it.
pub(crate) fn every_effect_set(origin: EffectOrigin) -> EffectSet {
    let mut set = EffectSet::new();
    for verb in [
        EffectVerbKind::Reads,
        EffectVerbKind::Writes,
        EffectVerbKind::Sends,
        EffectVerbKind::Receives,
        EffectVerbKind::Allocates,
    ] {
        set.add(
            Effect {
                verb,
                resource: EVERY_RESOURCE.to_string(),
            },
            origin.clone(),
        );
    }
    set.add(
        Effect {
            verb: EffectVerbKind::Allocates,
            resource: "Heap".to_string(),
        },
        origin.clone(),
    );
    for verb in [EffectVerbKind::Panics, EffectVerbKind::Blocks] {
        set.add(
            Effect {
                verb,
                resource: String::new(),
            },
            origin.clone(),
        );
    }
    set
}

/// The origin note of an every-effect finding: which callee has every
/// effect, why, and where the fix goes. Every message that carries it names
/// [`EVERY_EFFECT_MARK`], so a function draws one finding per such call
/// rather than one per verb.
pub(crate) fn every_effect_origin(callee: &str, line: usize) -> String {
    if callee == fn_values::FN_EVERY_KEY {
        return format!(
            " (via a call at line {line} through a function value whose type writes no \
             `with` clause, which {EVERY_EFFECT_MARK}; write the clause on the type, \
             `Fn(..) with ...`, or `with ()` for none)"
        );
    }
    match callee.strip_prefix("__dyn_every.") {
        Some(method) => format!(
            " (via a call of `{method}` at line {line} through a `dyn` value whose type writes \
             no `with` clause, which {EVERY_EFFECT_MARK}; write the clause on the type, \
             `dyn {} with ...`, or `with ()` for none)",
            method.split('.').next().unwrap_or(method)
        ),
        None => format!(
            " (via call to '{callee}' at line {line}, an `extern` fn with no `with` clause, \
             which {EVERY_EFFECT_MARK}; declare its effects on the extern, or `pure fn` for none)"
        ),
    }
}

/// The phrase that marks an every-effect finding (see [`every_effect_origin`]).
pub(crate) const EVERY_EFFECT_MARK: &str = "has every effect";

/// Where an effect originates (for diagnostic tracing).
#[derive(Debug, Clone)]
pub enum EffectOrigin {
    /// Effect performed directly in this function.
    Direct(Span),
    /// Effect inherited from calling another function.
    Callee { fn_name: String, span: Span },
}

/// A traced effect with its origin for diagnostics.
#[derive(Debug, Clone)]
pub struct TracedEffect {
    pub effect: Effect,
    pub origin: EffectOrigin,
}

/// The resolved set of effects for a function.
#[derive(Debug, Clone, Default)]
pub struct EffectSet {
    pub effects: Vec<TracedEffect>,
}

impl EffectSet {
    pub fn new() -> Self {
        EffectSet {
            effects: Vec::new(),
        }
    }

    pub fn add(&mut self, effect: Effect, origin: EffectOrigin) {
        // Don't add duplicates (same verb+resource)
        if !self.effects.iter().any(|e| e.effect == effect) {
            self.effects.push(TracedEffect { effect, origin });
        }
    }

    fn contains(&self, effect: &Effect) -> bool {
        self.effects.iter().any(|e| &e.effect == effect)
    }

    fn effect_set(&self) -> HashSet<Effect> {
        self.effects.iter().map(|e| e.effect.clone()).collect()
    }

    /// Each effect once, in the order of their text: what a diagnostic
    /// walks, so its findings come out the same on every run
    /// (B-2026-11-24-23). `effect_set` is a hash set.
    fn effects_in_order(&self) -> Vec<Effect> {
        let mut out: Vec<Effect> = self.effects.iter().map(|e| e.effect.clone()).collect();
        out.sort_by_cached_key(|e| e.to_string());
        out.dedup();
        out
    }

    fn is_empty(&self) -> bool {
        self.effects.is_empty()
    }

    /// Put the effects in the order a `with` clause's fix writes them, by
    /// their text. A set is filled in the order inference reaches its
    /// callees, which follows the checker's hash tables, so the same program
    /// listed its effects differently after an unrelated change to the
    /// compiler (B-2026-11-23-9).
    fn sort(&mut self) {
        self.effects.sort_by_cached_key(|e| e.effect.to_string());
    }
}

/// Whether a function's effects are declared, polymorphic, or absent.
#[derive(Debug, Clone)]
pub enum DeclaredEffects {
    /// Explicit effect list declared on the function.
    Explicit(EffectSet),
    /// `with _` — effects vary by context. May also carry fixed effects
    /// from concrete verbs declared alongside `_` (e.g. `with reads(X) + _`).
    Polymorphic,
    /// `with _` combined with concrete effect declarations.
    /// The `EffectSet` holds the fixed (non-polymorphic) portion.
    PolymorphicWithFixed(EffectSet),
    /// No effect annotation — pure or inferred.
    None,
}

/// A conflict between two effects.
#[derive(Debug, Clone)]
pub struct Conflict {
    pub effect_a: Effect,
    pub effect_b: Effect,
    pub resource: String,
}

// ── Errors ──────────────────────────────────────────────────────

/// Structured payload for E0404 `EffectSubtypeViolation` diagnostics.
///
/// Carries the slot effect set, the argument effect set, and the specific
/// offending effects so JSON clients can display a precise subset trace
/// without re-parsing the human-readable message.
#[derive(Debug, Clone)]
pub struct EffectSubtypeTrace {
    /// Declared effects of the slot (the parameter's `with` annotation).
    pub slot_effects: Vec<String>,
    /// Full effect set inferred for the argument.
    pub argument_effects: Vec<String>,
    /// Effects in the argument that are not in the slot (`argument \ slot`).
    pub offending_effects: Vec<String>,
    /// Round 10.3 step 7: the callee's signature with type parameters resolved
    /// to concrete types and effect variables resolved to their per-call
    /// bindings. `None` when the callee has no generic parameters or no
    /// substitutions are known. Always concrete when `Some` — by step 6's
    /// error-ordering guarantee, type substitution finished before the
    /// effect-subtyping check fired.
    pub monomorphized_signature: Option<String>,
}

#[derive(Debug, Clone)]
pub struct EffectError {
    pub message: String,
    pub span: Span,
    pub kind: EffectErrorKind,
    /// Optional structured payload — currently only populated for E0404.
    pub subtype_trace: Option<EffectSubtypeTrace>,
    /// Machine-applicable edit, when one can be derived (today: the
    /// E0412 receiver rewrite `self` → `ref self`). Same currency as
    /// the resolver's and ownership checker's fixes — `karac fix`
    /// applies the edit verbatim and `--output=json` surfaces it as
    /// the `replacement` payload. Boxed for the same sparse-payload
    /// reason as `ResolveError::replacement`.
    pub replacement: Option<Box<crate::resolver::TextEdit>>,
    /// For a missing-declaration error (E0400): the function and the
    /// effects it performs beyond its clause, so `--output=json` can give
    /// the inferred and declared sets and the derivation of each
    /// (design.md § Diagnostic quality commitments, rule 5).
    pub undeclared: Option<Box<UndeclaredEffects>>,
    /// The edit that resolves the error, when the site can name one but
    /// not apply it. Rendered as a `help:` line and as the JSON record's
    /// `suggestion`.
    pub help: Option<String>,
}

/// The payload of a missing-declaration error: `function` (its key in
/// `inferred_effects`) performs `effects` without declaring them.
#[derive(Debug, Clone)]
pub struct UndeclaredEffects {
    pub function: String,
    pub effects: Vec<Effect>,
}

/// Whether an effect diagnostic of this kind STOPS A BUILD.
///
/// The single classifier behind every gate that asks the question — the CLI's
/// `has_fatal_effect_kind` (which `karac build` and `karac run` share) and the
/// E2E harnesses' `assert_effects_clean`. It lives next to the enum on purpose:
/// a new variant added above is fatal by default, and making it advisory is a
/// deliberate edit to the `matches!` below rather than an omission somewhere
/// else in the tree.
///
/// That placement is the lesson of two prior rows. B-2026-08-05-17 found
/// `karac build` running the effect checker and then ignoring every finding,
/// because the build gate simply lacked an effect arm — `check` rejected a
/// program that `build` compiled and exited 0 on. B-2026-07-31-29 was the same
/// shape one phase over, for ownership. Both were fixed by hoisting ONE
/// predicate that every lane calls, and this is that predicate for effects,
/// hoisted once more so the test harnesses cannot drift from the CLI either
/// (B-2026-08-19-5).
///
/// Four kinds stay advisory, all by explicit design:
///
///   * [`EffectErrorKind::FfiLintHint`] — declared "never a compile error" at
///     its definition; rendered as `note[effect]`.
///   * [`EffectErrorKind::TargetGateViolation`] (E0411) — a target-AVAILABILITY
///     finding, not a correctness bug, with its own target-aware abort in the
///     build path. Routing it through this generic gate as well would make a
///     NATIVE build reject the deliberate cross-target dev workflow `karac run`
///     supports by design.
///   * [`EffectErrorKind::MutualRecursionNote`] — design.md calls it "a note
///     (not an error)"; rendered as `note[effect]` (B-2026-08-21-2).
///   * [`EffectErrorKind::PureLoopInPar`] — design.md spells it
///     `warn[pure_loop_in_par]`; rendered as a WARNING, not a note, and never
///     counted toward an exit code (B-2026-08-21-2).
pub fn kind_blocks_production(kind: &EffectErrorKind) -> bool {
    !matches!(
        kind,
        EffectErrorKind::FfiLintHint
            | EffectErrorKind::TargetGateViolation
            | EffectErrorKind::MutualRecursionNote
            | EffectErrorKind::ConstInitEffectNote
            | EffectErrorKind::PureLoopInPar
    )
}

/// True when an effect set carries a RESOURCE verb — the single definition of
/// "this call is an effect boundary", shared by codegen's cooperative-cancel
/// check and the `pure_loop_in_par` lint.
///
/// Hoisted out of `cli::diag_json::build_callee_effectful_table`
/// (B-2026-08-21-2) so the lint cannot drift from the checks actually
/// emitted. A lint that disagreed would be worse than none: it would report a
/// loop as uncancellable while codegen had placed a check inside it.
///
/// `allocates` / `panics` and the execution verbs `blocks` / `suspends` are
/// deliberately excluded, matching the table codegen reads.
pub fn effect_set_is_effectful(set: &EffectSet) -> bool {
    set.effects.iter().any(|t| {
        matches!(
            t.effect.verb,
            EffectVerbKind::Reads
                | EffectVerbKind::Writes
                | EffectVerbKind::Sends
                | EffectVerbKind::Receives
        )
    })
}

/// The lowered builtin operator methods on primitive heads — `i64.add`,
/// `f64.lt`, and the rest of the set [`crate::lowering`] rewrites `a OP b`
/// into.
///
/// These have no declaration to infer effects from, so every table keyed by
/// callee name misses them, and a miss means "unclassifiable" — which the
/// cooperative-cancel narrowing treats as an effect boundary. That put a
/// cancel check before every arithmetic operation inside a `par` branch
/// (B-2026-08-21-2). They are pure by construction; a trapping overflow is
/// `panics`, which [`effect_set_is_effectful`] already excludes.
///
/// Shared by `build_callee_effectful_table` (which seeds the codegen table
/// from it) and the `pure_loop_in_par` lint (which asks it directly), so the
/// warning and the emitted checks answer the same question the same way.
pub const LOWERED_PURE_OPS: &[&str] = &[
    "add", "sub", "mul", "div", "rem", "eq", "ne", "lt", "le", "gt", "ge", "bitand", "bitor",
    "bitxor", "shl", "shr",
];
pub const LOWERED_OP_HEADS: &[&str] = &[
    "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize", "f16",
    "bf16", "f32", "f64", "bool", "char",
];

pub fn lowered_builtin_op_is_pure(key: &str) -> bool {
    let Some((head, op)) = key.split_once('.') else {
        return false;
    };
    LOWERED_OP_HEADS.contains(&head) && LOWERED_PURE_OPS.contains(&op)
}

/// True for a call the lowering wrote for a built-in operator on two
/// primitives: `x * k` on `f64` becomes `f64.mul(x, k)`.
///
/// Such a call names the same `head.op` key as a program's own
/// `impl Mul[Col] for f64` (admitted since B-2026-10-28-16), and the effect
/// tables hold that impl under the key, so resolving the call by name charged
/// every float multiply in the program the impl's effects, and could report
/// a helper the impl calls as mutually recursive with it (B-2026-10-29-48).
/// It is always the built-in: the lowering rewrites only an operator whose two
/// operands have one type, and no impl gives a primitive an operator on
/// itself. The built-in is pure (see [`LOWERED_PURE_OPS`]).
///
/// `crate::lowering`'s `call_path` gives the callee its first argument's span,
/// while a written `f64.mul(a, b)` names its callee with its own text, so the
/// two spans coincide only on a lowered call.
/// The `panics` atom for integer arithmetic that may overflow or shift out of
/// range in checked mode, the default (design.md §12 Effect lattice,
/// core-semantics §10.1; B-2026-11-04-29).
pub const INT_OVERFLOW_KEY: &str = "__builtin_int_overflow";

/// The `panics` atom for an access to a `mut` field of a `shared` value that
/// carries a borrow flag: another handle may hold it (design.md §12 Effect
/// lattice, core semantics §6.2; B-2026-11-19-21).
pub const BORROW_FLAG_KEY: &str = "__builtin_borrow_flag";

/// The `(type, method)` pairs a type has from more than one source: two
/// traits' impls, or a trait's and an inherent one. Each such trait impl's
/// method is keyed `Type.method#Trait` ([`EffectChecker::impl_method_key`]),
/// as MIR keys it (`impl_suffix`), so that each is checked against its own
/// trait and a UFCS call is charged the one it names (design.md §9 Effects
/// of an ambiguous call, B-2026-11-19-14).
pub(crate) fn apart_impl_methods(program: &Program) -> FxHashSet<(String, String)> {
    let mut sources: FxHashMap<(String, String), FxHashSet<Option<String>>> = FxHashMap::default();
    for item in &program.items {
        let Item::ImplBlock(imp) = item else {
            continue;
        };
        let TypeKind::Path(p) = &imp.target_type.kind else {
            continue;
        };
        let Some(ty) = p.segments.last() else {
            continue;
        };
        let tr = impl_trait_name(imp).map(str::to_string);
        for it in &imp.items {
            if let ImplItem::Method(m) = it {
                sources
                    .entry((ty.clone(), m.name.clone()))
                    .or_default()
                    .insert(tr.clone());
            }
        }
    }
    sources
        .into_iter()
        .filter(|(_, s)| s.len() > 1)
        .map(|(k, _)| k)
        .collect()
}

/// Each struct's fields whose type holds a function type with an effect
/// clause (`Fn(Event) with E`, `Vec[Fn(i64) with writes(Db)]`), as
/// `(struct, field)` ([`EffectChecker::clause_slots`]).
pub(crate) fn clause_slots(program: &Program) -> FxHashSet<(String, String)> {
    fn has_clause(t: &TypeExpr) -> bool {
        match &t.kind {
            TypeKind::FnType { effect_spec, .. } => effect_spec.is_some(),
            TypeKind::Path(p) => p.generic_args.iter().flatten().any(|a| match a {
                GenericArg::Type(t) => has_clause(t),
                _ => false,
            }),
            TypeKind::Tuple(ts) => ts.iter().any(has_clause),
            TypeKind::Array { element, .. } => has_clause(element),
            _ => false,
        }
    }
    let mut out = FxHashSet::default();
    for item in &program.items {
        if let Item::StructDef(s) = item {
            for f in &s.fields {
                if has_clause(&f.ty) {
                    out.insert((s.name.clone(), f.name.clone()));
                }
            }
        }
    }
    out
}

/// The struct literals filling a [`clause_slots`] slot inside a function
/// that also calls through a function value (a field, an element, a local):
/// there the closures stored are charged to the function as before, since
/// a call through a slot whose clause names an effect variable is not
/// charged the clause (B-2026-11-19-22; `fn_values.rs` charges the others,
/// B-2026-11-19-38). A function that only stores is charged nothing.
pub(crate) fn stores_beside_value_calls(
    program: &Program,
    slots: &FxHashSet<(String, String)>,
) -> FxHashSet<crate::ids::NodeId> {
    let mut out = FxHashSet::default();
    if slots.is_empty() {
        return out;
    }
    let mut scan = |params: &[Param], body: &Block| {
        if body_calls_through_value(params, body) {
            crate::span_visitor::for_each_expr_in_block(body, &mut |e: &Expr| {
                if let ExprKind::StructLiteral { path, fields, .. } = &e.kind {
                    let name = path.last().map(String::as_str).unwrap_or_default();
                    if fields
                        .iter()
                        .any(|f| slots.iter().any(|(n, fn_)| n == name && fn_ == &f.name))
                    {
                        out.insert(e.id);
                    }
                }
            });
        }
    };
    for item in &program.items {
        match item {
            Item::Function(f) => scan(&f.params, &f.body),
            Item::ImplBlock(imp) => {
                for it in &imp.items {
                    if let ImplItem::Method(m) = it {
                        scan(&m.params, &m.body);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Whether a body calls through a function value: a field, an element, or a
/// local (a parameter, or a name a `let`, a `for` or a closure binds). A
/// name nothing binds is a function's.
pub(crate) fn body_calls_through_value(params: &[Param], body: &Block) -> bool {
    let mut locals: FxHashSet<String> = params
        .iter()
        .flat_map(|p| crate::cfg::pattern_bindings(&p.pattern))
        .collect();
    crate::span_visitor::for_each_stmt_in_block(body, &mut |st: &Stmt| {
        if let StmtKind::Let { pattern, .. } = &st.kind {
            locals.extend(crate::cfg::pattern_bindings(pattern));
        }
    });
    let mut callees = Vec::new();
    crate::span_visitor::for_each_expr_in_block(body, &mut |e: &Expr| match &e.kind {
        ExprKind::For { pattern, .. } => {
            locals.extend(crate::cfg::pattern_bindings(pattern));
        }
        ExprKind::Closure { params, .. } => {
            for p in params {
                locals.extend(crate::cfg::pattern_bindings(&p.pattern));
            }
        }
        ExprKind::Call { callee, .. } => match &callee.kind {
            ExprKind::Identifier(n) => callees.push(Some(n.clone())),
            ExprKind::FieldAccess { .. } | ExprKind::Index { .. } => callees.push(None),
            _ => {}
        },
        _ => {}
    });
    callees
        .iter()
        .any(|c| c.as_ref().is_none_or(|n| locals.contains(n)))
}

/// Which type implements which trait, as the program's impl blocks say it.
/// A method call the typechecker resolved to a concrete type's method that
/// has no body of its own can only be a trait default the type inherits, and
/// only from a trait the type implements (core-semantics.md §12 default 4:
/// a callee is identified by its definition, never by its name).
#[derive(Default)]
pub(crate) struct TraitImpls {
    /// `(type, trait)`, the type keyed as a method key's owner is.
    pairs: FxHashSet<(String, String)>,
    /// Traits an impl gives to a type that has no such key: a blanket impl's
    /// parameter, a slice, an array, a type alias. Any type may have these.
    open_traits: FxHashSet<String>,
    /// Types with an impl of a trait the program does not define under the
    /// impl's name for it (an import's alias). Any trait may be theirs.
    open_types: FxHashSet<String>,
    /// Each trait's supertraits, as written.
    supertraits: FxHashMap<String, Vec<String>>,
    /// Every method call written in a trait's default method body, by the
    /// call's node, with the trait.
    default_body_calls: FxHashMap<crate::ids::NodeId, String>,
}

impl TraitImpls {
    pub(crate) fn of(program: &Program, trait_names: &FxHashSet<String>) -> Self {
        let aliases: FxHashSet<&str> = program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::TypeAlias(a) => Some(a.name.as_str()),
                _ => None,
            })
            .collect();
        let mut out = Self::default();
        for item in &program.items {
            if let Item::TraitDef(t) = item {
                let supers = t.supertraits.iter().filter_map(|b| b.path.last().cloned());
                out.supertraits
                    .entry(t.name.clone())
                    .or_default()
                    .extend(supers);
                for ti in &t.items {
                    let TraitItem::Method(m) = ti else { continue };
                    let Some(body) = &m.body else { continue };
                    crate::span_visitor::for_each_expr_in_block(body, &mut |e| {
                        if matches!(e.kind, ExprKind::MethodCall { .. }) {
                            out.default_body_calls.insert(e.id, t.name.clone());
                        }
                    });
                }
            }
            let Item::ImplBlock(imp) = item else {
                continue;
            };
            let Some(tr) = impl_trait_name(imp) else {
                continue;
            };
            let own_param = |name: &str| {
                imp.generic_params
                    .as_ref()
                    .is_some_and(|g| g.params.iter().any(|p| p.name == name))
            };
            let ty = match &imp.target_type.kind {
                TypeKind::Path(p) => match p.segments.last().map(String::as_str) {
                    Some(name) if p.segments.len() == 1 && own_param(name) => None,
                    Some(name) if aliases.contains(name) => None,
                    // The typechecker's name for both string types.
                    Some("Str") => Some("String".to_string()),
                    Some(name) => Some(name.to_string()),
                    None => None,
                },
                TypeKind::Tuple(_) | TypeKind::Pointer { .. } => {
                    Some(crate::formatter::render_type_expr(&imp.target_type))
                }
                _ => None,
            };
            match ty {
                Some(ty) if trait_names.contains(tr) => {
                    out.pairs.insert((ty, tr.to_string()));
                }
                Some(ty) => {
                    out.open_types.insert(ty);
                }
                None => {
                    out.open_traits.insert(tr.to_string());
                }
            }
        }
        out
    }

    /// The trait whose default method body the method call `call` is
    /// written in.
    pub(crate) fn default_body_of(&self, call: crate::ids::NodeId) -> Option<&str> {
        self.default_body_calls.get(&call).map(String::as_str)
    }

    /// Whether `other` is `trait_name` or one of its supertraits, at any
    /// depth.
    pub(crate) fn is_or_extends(&self, trait_name: &str, other: &str) -> bool {
        let mut seen: FxHashSet<&str> = FxHashSet::default();
        let mut stack = vec![trait_name];
        while let Some(t) = stack.pop() {
            if t == other {
                return true;
            }
            if !seen.insert(t) {
                continue;
            }
            if let Some(supers) = self.supertraits.get(t) {
                stack.extend(supers.iter().map(String::as_str));
            }
        }
        false
    }

    /// Whether the type keyed `ty` may have `trait_name`'s default methods.
    pub(crate) fn gives(&self, ty: &str, trait_name: &str) -> bool {
        // `BufReader[TcpStream]` is keyed with its argument; the impl is
        // `BufReader`'s.
        let head = match ty.split_once('[') {
            Some((head, _)) if !head.is_empty() => head,
            _ => ty,
        };
        self.open_traits.contains(trait_name)
            || self.open_types.contains(head)
            || self
                .pairs
                .iter()
                .any(|(t, tr)| t == head && tr == trait_name)
    }
}

/// The trait an impl block implements, by its last segment.
pub(crate) fn impl_trait_name(imp: &ImplBlock) -> Option<&str> {
    imp.trait_name
        .as_ref()
        .and_then(|t| t.segments.last())
        .map(String::as_str)
}

/// The `allocates(Heap)` a construct performs with no call to charge it to:
/// an f-string with a hole, a `Vec` / `Map` / `Set` literal
/// (B-2026-11-04-28).
pub const HEAP_ALLOC_KEY: &str = "__builtin_heap_alloc";

/// The integer heads of [`LOWERED_OP_HEADS`].
pub fn is_int_head(head: &str) -> bool {
    matches!(
        head,
        "i8" | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
    )
}

/// The `panics` atom a lowered built-in operator on integers performs:
/// `__builtin_div_rem` for `/` and `%`, [`INT_OVERFLOW_KEY`] for `+`, `-`,
/// `*`, `<<`, `>>` and negation, none for the rest. The lowering writes
/// `a % b` on `i64` as `i64.rem(a, b)` and `-a` as `i64.neg(a)`, both with
/// the callee spanned as the first argument (see
/// [`is_lowered_builtin_operator_call`]).
pub fn lowered_int_op_panic_atom(callee: &Expr, args: &[CallArg]) -> Option<&'static str> {
    let ExprKind::Path { segments, .. } = &callee.kind else {
        return None;
    };
    let [head, op] = segments.as_slice() else {
        return None;
    };
    if !is_int_head(head) || args.is_empty() || callee.span != args[0].value.span {
        return None;
    }
    match (op.as_str(), args.len()) {
        ("div" | "rem", 2) => Some("__builtin_div_rem"),
        ("add" | "sub" | "mul" | "shl" | "shr", 2) | ("neg", 1) => Some(INT_OVERFLOW_KEY),
        _ => None,
    }
}

pub fn is_lowered_builtin_operator_call(callee: &Expr, args: &[CallArg]) -> bool {
    let ExprKind::Path { segments, .. } = &callee.kind else {
        return false;
    };
    let [head, op] = segments.as_slice() else {
        return false;
    };
    args.len() == 2
        && callee.span == args[0].value.span
        && LOWERED_OP_HEADS.contains(&head.as_str())
        && LOWERED_PURE_OPS.contains(&op.as_str())
}

/// True for the NOTE-severity effect diagnostics — the ones rendered
/// `note[effect]`, never counted toward an exit code, and never an error in
/// any harness.
///
/// Distinct from [`kind_blocks_production`], and the distinction is
/// load-bearing: `TargetGateViolation` does NOT block production, but it IS a
/// real finding that tests assert on and that `check` reports as an error.
/// Conflating the two (using `kind_blocks_production` as "is this a note")
/// makes every target-gate test stop seeing its diagnostic — measured, not
/// hypothesised (B-2026-08-21-2).
///
/// Hoisted because this predicate was open-coded as `!= FfiLintHint` in
/// FIFTEEN places — three in the CLI and twelve in the effect-checker test
/// harness — so adding a second note kind silently broke every one of them at
/// once. Same one-classifier discipline as `kind_blocks_production`
/// (B-2026-08-19-5) and the ownership gate (B-2026-07-31-29).
/// True for the WARNING-severity effect diagnostics — advisory like the notes
/// (they never block production) but rendered and counted as warnings.
///
/// A third band was needed because the renderers were binary, note-or-error,
/// and `pure_loop_in_par` is spelled `warn[pure_loop_in_par]` in design.md:
/// routing it through `kind_is_note` would have mislabelled it, and leaving it
/// out made it print `error[effect]` for a diagnostic that stops nothing
/// (B-2026-08-21-2). Hoisted rather than open-coded for the reason the note
/// predicate was: the last time a band was added, fifteen open-coded copies of
/// the test went stale at once.
pub fn kind_is_lint_warning(kind: &EffectErrorKind) -> bool {
    matches!(kind, EffectErrorKind::PureLoopInPar)
}

pub fn kind_is_note(kind: &EffectErrorKind) -> bool {
    matches!(
        kind,
        EffectErrorKind::FfiLintHint
            | EffectErrorKind::MutualRecursionNote
            | EffectErrorKind::ConstInitEffectNote
    )
}

/// True when a declaration carries `#[allow(mutual_recursion_note)]`.
/// Mirrors `ownership.rs`'s `rc_fallback` attribute read: a positional
/// `allow` arg whose value is the bare identifier.
fn fn_allows_mutual_recursion_note(attributes: &[crate::ast::Attribute]) -> bool {
    attributes.iter().any(|a| {
        a.is_bare("allow")
            && a.args.iter().any(|arg| {
                matches!(
                    &arg.value,
                    Some(crate::ast::Expr {
                        kind: crate::ast::ExprKind::Identifier(name),
                        ..
                    }) if name == "mutual_recursion_note"
                )
            })
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum EffectErrorKind {
    MissingEffectDeclaration,
    OverDeclaredEffect,
    CircularEffectGroup,
    UndefinedEffectGroup,
    /// A function argument's effect set is not a subset of the slot's declared effects.
    EffectSubtypeViolation,
    /// A contract expression (`requires` / `ensures` / `invariant`) has an
    /// inferred effect set that is not a subset of `{panics}` — i.e. it
    /// performs an observable side effect (`reads`, `writes`, `sends`,
    /// `receives`, `allocates`, `blocks`, `suspends`). Contract predicates
    /// must be pure (design.md § Contracts rule 1). `panics` alone is
    /// permitted (indexing / division / `unwrap` are idiomatic in
    /// predicates).
    ForbiddenEffectInContract,
    /// An `extern` declaration includes an effect forbidden by the active compile profile.
    ProfileViolation,
    /// Advisory lint hint on an `extern` declaration — never a compile error.
    FfiLintHint,
    /// `mutual_recursion_note` (B-2026-08-21-2) — a mutual recursion group
    /// was detected during inference. design.md § Effect Inference and
    /// Boundaries: "it emits a note (not an error) listing the functions and
    /// their inferred or resolved effects … Suppress with
    /// `#[allow(mutual_recursion_note)]`." Never a compile error, exactly as
    /// the spec words it — it rides the same never-blocking path as
    /// `FfiLintHint`. The `"mutual_recursion_groups"` JSON field the same
    /// sentence promises was already populated; only the note was missing, so
    /// `#[allow]` had nothing to suppress and `#[deny]` passed vacuously.
    MutualRecursionNote,
    /// A constant's initializer calls something that performs an effect
    /// (B-2026-11-22-32). The typechecker already refuses the call as not a
    /// constant form; this note names the effect at the call. Never an
    /// error on its own.
    ConstInitEffectNote,
    /// `pure_loop_in_par` (B-2026-08-21-2) — a loop inside a `par { }` branch
    /// whose body has no effect boundary, so cooperative cancellation has
    /// nowhere to observe the flag. design.md § Parallel Failure and Cleanup
    /// spells it `warn[pure_loop_in_par]`, so it is a WARNING, not a note: it
    /// never blocks production, but it is not routed through `kind_is_note`
    /// either (that set is the `note[effect]` renderings).
    PureLoopInPar,
    /// An impl method's inferred effects exceed the trait method's declared ceiling.
    /// An `impl Drop for T`'s `fn drop` body has `panics` in its INFERRED
    /// effect set. design.md § Drop and Destructors ("Drop bodies must not
    /// panic") makes this a definition-site rejection and says so explicitly:
    /// "This is a static rule, not a runtime one -- there is no 'abort on
    /// panic in drop' fallback to discover at runtime." B-2026-08-30-29.
    DropBodyMayPanic,
    ImplExceedsTraitCeiling,
    /// A trait default method body's inferred effects exceed the method's declared ceiling.
    TraitDefaultExceedsCeiling,
    /// Retired (E0406, B-2026-11-25-30): nothing constructs it. It refused a
    /// call whose function values at one effect variable's positions had
    /// different sets, but several values at one use give the union of
    /// their sets (design.md § Effect variables); a later binding that does
    /// not fit the solved set is the subtyping error E0404. Kept so the
    /// code-table and JSON mappings stay total.
    EffectVariableConflict,
    /// A function with `#[profile(P1, P2, ...)]` declared compatibility
    /// with a set of profiles, but its transitive (declared + inferred)
    /// effect set includes an effect that at least one listed profile
    /// forbids. Emitted by `check_profile_compat` after inference
    /// settles.
    ProfileIncompatibleEffect,
    /// A function with `#[no_effect(V, ...)]` declared that its effect set
    /// EXCLUDES the named effects, but the transitive (declared + inferred)
    /// set includes one of them. Emitted by `check_no_effect` after inference
    /// settles — the per-function twin of `ProfileIncompatibleEffect`.
    NoEffectViolated,
    /// Two branches of a `par` block, or two iterations of a `par for`, use
    /// one place or resource in a way whose order matters (core semantics
    /// §11.2): found by the MIR effect pass (`mir::effects`), which `check`
    /// runs on a program its own rules pass, so that check refuses what the
    /// MIR backends refuse (B-2026-10-19-39, B-2026-10-19-47).
    ParBranchConflict,
    /// A call needs the provider of a resource where nothing supplies it
    /// (`E_NO_PROVIDER`, core semantics §14.6): found by the MIR effect
    /// pass, which decides which functions take a hidden provider
    /// parameter (B-2026-10-20-7). `main` takes none, so a resource it
    /// reaches must be bound by a `with_provider` inside it.
    NoProvider,
    /// `main` calls a `mut ref self` method of a resource whose default
    /// has fields, outside every override (`E_STATEFUL_DEFAULT`, core
    /// semantics §14.14): the default would be a global every task
    /// writes. Found by the MIR effect pass, as `NoProvider` is.
    StatefulDefault,
    /// Under an override of `Network`, a call of UDP, TLS, WebSocket or a
    /// server, which no provider serves (`E_PROVIDER_UNSUPPORTED`, core
    /// semantics §14.12): the call would reach the real network. Found by
    /// MIR provider specialisation (`mir::providers`, B-2026-10-29-20).
    ProviderUnsupported,
    /// A `FileSystem` or `Network` provider's handle method uses a
    /// resource overridden where the provider is bound, though it runs
    /// with every other resource at its default (core semantics §14.11,
    /// §14.12). Found as `ProviderUnsupported` is (B-2026-10-29-15).
    HandleUsesOverride,
    /// A coercion to `dyn` of a type whose methods reach a provider-rooted
    /// resource, or a program-rooted one overridden at the coercion
    /// (`E_DYN_PROVIDER`, design.md §9): the value has no room to carry
    /// the provider. Found as `ProviderUnsupported` is.
    DynProvider,
    /// Provider bindings nested more than 16 deep through their providers'
    /// environments (`E_PROVIDER_NEST`, core semantics §14.4): each
    /// provider bound where the one before it is in scope and using it, as
    /// a recursion that binds a tee on every round does, needs a copy of
    /// its methods per depth (B-2026-11-25-50). Found as
    /// `ProviderUnsupported` is.
    ProviderNestTooDeep,
    /// A closure or function that suspends (a lock, a channel, a join, a
    /// socket) handed to a library native that calls it synchronously,
    /// such as `sort_by`'s comparator or `retain`'s predicate, where it
    /// cannot wait (E0426, B-2026-11-27-61). Found by the MIR coroutine
    /// transform's rule, which check runs over the program as lowered, so
    /// check refuses what the build does.
    SuspendingCallback,
    /// A `TaskGroup` task holds a provider-rooted resource's provider
    /// while another task of the group, a second run of its spawn or the
    /// spawner uses it, one of them writing (core semantics §14.9): a task
    /// borrows the provider like a captured place until its group drops.
    /// Found by the MIR effect pass, as `NoProvider` is (B-2026-10-30-6).
    TaskProviderConflict,
    /// Phase-10 target gate: a function reachable from the build's
    /// entry point requires a HOST resource the current compilation
    /// target does not provide (and no provider is bound on the call
    /// chain). See `effectchecker/target_gate.rs`.
    TargetGateViolation,
    /// A `par { }` branch's transitive effect set contains
    /// `writes(BINDING_resource)` for a module-level `let mut BINDING`
    /// whose type is not an explicit concurrency primitive
    /// (`Atomic[T]`, `Mutex[T]`, `RwLock[T]`, `Arc[...]`) and is not
    /// `#[thread_local]` (whose resource is wrapped as
    /// `ThreadLocal[BINDING_resource]` and never conflicts with
    /// itself across tasks). Slice 7 of the phase-8 module-let work
    /// (design.md §1328) — upgrades the existing reads/writes
    /// conflict from a "serialize" to a hard error inside `par { }`
    /// because serialising within a par region is almost never what
    /// the programmer meant. Both the offending par span and the
    /// binding's decl span are labeled; the fix-it list is the §1328
    /// verbatim three-way split (`Atomic[T]` / `Mutex[T]` /
    /// `#[thread_local]`).
    ModuleBindingWriteInPar,
    /// A `pub fn` carries an effect whose resource is the synthetic
    /// per-binding resource (`<NAME>_resource` or
    /// `ThreadLocal[<NAME>_resource]`) for a module-level `let mut`
    /// whose type is not an explicit concurrency primitive and is not
    /// `#[thread_local]`. The synthetic resource is not nameable in a
    /// `with ...` declaration, so the `public_effects = "declared"`
    /// discipline cannot be satisfied. Slice 8 of the phase-8
    /// module-let work (design.md §1326) — fires only under the
    /// `Declared` policy. The two supported escapes are: wrap the
    /// binding in `Atomic[T]` / `Mutex[T]` / `RwLock[T]` /
    /// `Arc[shared struct S]` and declare effects against those
    /// well-known resources, or set `public_effects = "inferred"` at
    /// the project level. `#[thread_local]` is also implicitly
    /// permitted — its `ThreadLocal[...]` resource never conflicts
    /// across tasks, so a public function carrying that effect raises
    /// no synchronisation concern.
    PubFnSyntheticResource,
    /// An `effect resource R: Trait` method whose declared `with`
    /// clause mentions `R` but omits `writes(R)`, while its receiver
    /// mode (bare `self` or `mut ref self`) makes every `R.method(...)`
    /// call site infer `writes(R)` via the dispatch seed. The
    /// declaration is unsatisfiable as written — no caller can ever
    /// see the reads-only contract it promises, and every public
    /// caller is forced to declare `writes(R)` it never asked for.
    /// Fires at the trait method definition (the root cause) with a
    /// machine-applicable `ref self` receiver rewrite.
    ResourceReceiverContradiction,
    /// An exported `extern "C-unwind" fn` definition whose body's
    /// inferred effects include `panics`, but whose signature omits a
    /// `panics` effect in its `with` clause. The `"C-unwind"` ABI's
    /// whole purpose is to admit an unwinding panic across the FFI
    /// boundary into the C++ caller; silently absorbing a body panic
    /// would defeat it, so the declaration must be honest. This rule
    /// fires regardless of the `public_effects` policy — even under
    /// the `Inferred` policy (where a plain `pub fn` may omit its
    /// effect declaration), a C-unwind export must spell `panics`
    /// out, because the declaration *is* the public ABI contract.
    /// design.md § Panic Semantics at the FFI Boundary, case 2
    /// (`E_EXTERN_C_UNWIND_REQUIRES_PANICS`).
    ExternCUnwindRequiresPanics,
    /// An `extern "C-unwind"` site (a foreign-import declaration in an
    /// `unsafe extern "C-unwind" { ... }` block, or a `pub extern "C-unwind"
    /// fn` export) under a build whose panic strategy is `Abort`. The
    /// `"C-unwind"` ABI's entire purpose is to let an unwinding panic cross the
    /// FFI boundary, which needs a stack unwinder; under `Abort` there is none,
    /// so the ABI cannot be honored. v1 is abort-only (the unwind codegen is
    /// the v1.x-gated slice 9), so this fires for every `"C-unwind"` site at
    /// v1. Strategy-driven — it lifts automatically once a build can select
    /// `panic = "unwind"`. design.md § FFI / Panic Semantics at the FFI
    /// Boundary (`E_EXTERN_C_UNWIND_REQUIRES_UNWIND_PROFILE`, E0415).
    ExternCUnwindRequiresUnwindProfile,
    /// Producer-mode export boundary (additive-interop Slice 3½;
    /// design.md § Exported C ABI): a `pub extern "C"` / `"C-unwind"`
    /// function definition — a body callable from C — whose effect set
    /// contains `suspends`. A C caller drives no Kāra scheduler, so a
    /// suspending export cannot run on a bare foreign thread; the v1
    /// C-export boundary is synchronous-only. Fires regardless of the
    /// `public_effects` policy, like the C-unwind rule — the boundary
    /// constraint is about the ABI, not the annotation posture
    /// (`E_EXPORT_SUSPENDS_UNSUPPORTED`).
    ExternExportSuspendsUnsupported,
    /// FE-4 — a function reachable from a `#[gpu]` root performs an effect
    /// forbidden in the GPU subset: `panics` (incl. `todo()`/`unreachable()`),
    /// `allocates(Heap)`, channel `sends`/`receives`, or an I/O
    /// `reads`/`writes` on a host resource other than `GpuBuffer`. The GPU
    /// execution model has no host heap, no unwinding, and no host-resource
    /// access beyond explicit GPU buffers. See `effectchecker/gpu_effect_gate.rs`
    /// and design.md § GPU Subset Constraints > Call graph validation.
    /// `E0802`.
    GpuEffectViolation,
}

/// Broad-category class for an effect-checker diagnostic, mirroring
/// [`crate::typechecker::class_for_type_error_kind`].
///
/// `None` means "not individually classified" and renders as `OTHER` in the
/// JSON `class` field. That is the honest answer for most of this enum: the
/// published classes are a small, deliberately coarse taxonomy, and a kind is
/// mapped here ONLY where the class's own documentation covers it. Inventing a
/// fit would put fiction into a field machine consumers route on — the whole
/// value of `class` is that it is narrower than the message text, so a wrong
/// class is worse than `OTHER` (B-2026-08-20-31).
pub(crate) fn class_for_effect_error_kind(
    kind: &EffectErrorKind,
) -> Option<crate::diagnostic_class::DiagnosticClass> {
    use crate::diagnostic_class::DiagnosticClass as DC;
    match kind {
        // "A public function uses an effect not present in its declared
        // effect row" — the class doc describes this kind exactly.
        EffectErrorKind::MissingEffectDeclaration => Some(DC::EffectUndeclared),

        // "Effect-set conflict between concurrent / interleaved
        // computations": a `writes` to module state from inside `par {}` is
        // the canonical instance.
        EffectErrorKind::ModuleBindingWriteInPar
        | EffectErrorKind::ParBranchConflict
        | EffectErrorKind::TaskProviderConflict => Some(DC::EffectConflict),

        // `TargetIncompatible`'s doc names "cross-target effect violations"
        // among its members, and the GPU gate is the other half of the same
        // rule — which is why `GpuEffectViolation` was allocated into the
        // shared `E08xx` target band rather than the effect band.
        EffectErrorKind::TargetGateViolation | EffectErrorKind::GpuEffectViolation => {
            Some(DC::TargetIncompatible)
        }

        // FFI-shape rules: what an `extern` declaration's effect row must
        // contain, and which profile it must be compiled under. Not casts, so
        // `FfiViolation` rather than `InvalidCast`.
        EffectErrorKind::ExternCUnwindRequiresPanics
        | EffectErrorKind::ExternExportSuspendsUnsupported
        | EffectErrorKind::ExternCUnwindRequiresUnwindProfile => Some(DC::FfiViolation),

        // A note-severity lint hint, not a hard rule.
        EffectErrorKind::FfiLintHint => Some(DC::LintWarning),

        // `mutual_recursion_note` is a lint like `FfiLintHint` — same class,
        // same never-blocking path (B-2026-08-21-2).
        EffectErrorKind::MutualRecursionNote => Some(DC::LintWarning),
        EffectErrorKind::PureLoopInPar => Some(DC::LintWarning),

        // Deliberately unclassified. `OverDeclaredEffect` is the INVERSE of
        // `EffectUndeclared` and would be actively misleading under it;
        // `EffectVariableConflict` is a unification failure, not the
        // concurrency conflict `EffectConflict` names; the rest describe
        // shapes no published class covers. Back-filling any of these means
        // adding a class first.
        EffectErrorKind::OverDeclaredEffect
        | EffectErrorKind::CircularEffectGroup
        | EffectErrorKind::UndefinedEffectGroup
        | EffectErrorKind::EffectSubtypeViolation
        | EffectErrorKind::ProfileViolation
        | EffectErrorKind::ImplExceedsTraitCeiling
        | EffectErrorKind::DropBodyMayPanic
        | EffectErrorKind::NoProvider
        | EffectErrorKind::StatefulDefault
        | EffectErrorKind::ProviderUnsupported
        | EffectErrorKind::HandleUsesOverride
        | EffectErrorKind::DynProvider
        | EffectErrorKind::ProviderNestTooDeep
        | EffectErrorKind::SuspendingCallback
        | EffectErrorKind::TraitDefaultExceedsCeiling
        | EffectErrorKind::EffectVariableConflict
        | EffectErrorKind::ProfileIncompatibleEffect
        | EffectErrorKind::NoEffectViolated
        | EffectErrorKind::PubFnSyntheticResource
        | EffectErrorKind::ForbiddenEffectInContract
        | EffectErrorKind::ConstInitEffectNote
        | EffectErrorKind::ResourceReceiverContradiction => None,
    }
}

impl std::fmt::Display for EffectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{}: {}",
            self.span.line, self.span.column, self.message
        )
    }
}

// ── Mutual Recursion Tracing ───────────────────────────────────

/// A single step in the effect resolution trace for a mutual recursion group.
#[derive(Debug, Clone)]
pub struct ResolvedEffect {
    /// The function containing the call site.
    pub call_site_function: String,
    /// Line number of the call site.
    pub call_site_line: usize,
    /// The callee through which the effect was resolved.
    pub resolved_via: String,
    /// The effect that was resolved, e.g. "reads(DB)".
    pub effect: String,
}

/// Why an SCC in the effect-inference graph is a cycle at all.
///
/// B-2026-08-24-23. The graph carries two kinds of edge — a CALL, and a
/// mention of a function as a VALUE (B-2026-08-23-7). Both are real effect
/// dependencies, so a cycle through either genuinely needs the fixed point,
/// which is why the group is reported. But only a cycle of calls is *mutual
/// recursion*, and the field reporting these is named `mutual_recursion_
/// groups` — so a value-only cycle was carried under a name asserting
/// something false about the user's program. B-2026-08-23-13 fixed exactly
/// that claim in the terminal note; this is the same claim on the JSON
/// channel.
///
/// Narrowing the field's MEMBERSHIP was rejected: it would drop the fact
/// that a fixed point was needed over the cycle at all, which is the true
/// half of what the field reports (and what `resolution_trace` describes).
/// Discriminating is additive — every existing field keeps its meaning and
/// existing consumers are untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutualRecursionKind {
    /// Every member reaches every other through CALLS alone: real mutual
    /// recursion, the case the field name always described.
    MutualRecursion,
    /// Every cycle here passes through a function-as-value reference, so no
    /// member is mutually recursive with another. The fixed point was still
    /// required — the effects propagate — but nobody calls anybody.
    ValueReferenceCycle,
    /// Some members mutually recurse by calls and others are joined to them
    /// only by a value reference. `call_recursive_members` is the subset that
    /// genuinely recurses; the rest do not, and saying so is the whole point.
    Mixed,
}

impl MutualRecursionKind {
    /// The stable string used in `--output=json`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MutualRecursion => "mutual_recursion",
            Self::ValueReferenceCycle => "value_reference_cycle",
            Self::Mixed => "mixed",
        }
    }
}

/// A mutual recursion group (SCC with >1 function) and its effect resolution trace.
#[derive(Debug, Clone)]
pub struct MutualRecursionGroup {
    /// Functions in the group.
    pub functions: Vec<String>,
    /// The resolution trace showing how effects propagated through the cycle.
    pub resolution_trace: Vec<ResolvedEffect>,
    /// Whether this cycle is real mutual recursion, a value-reference cycle,
    /// or a mix — see [`MutualRecursionKind`].
    pub kind: MutualRecursionKind,
    /// The members that mutually recurse through CALLS. Equal to `functions`
    /// for `MutualRecursion`, empty for `ValueReferenceCycle`, and a proper
    /// subset for `Mixed` — which is the case where `kind` alone would leave
    /// a consumer unable to tell which functions the claim applies to.
    pub call_recursive_members: Vec<String>,
}

/// How one function's effect set grew in the fixed point over its
/// recursive group: design.md §12 (Recursion and fixpoints, `karac
/// explain`) promises the chain `∅ = φ₀ ⊊ φ₁ ⊊ … ⊊ φ*` with, for each step,
/// the callee or operation that added atoms (B-2026-11-24-46). The passes
/// are the checker's own: a pass visits the members in order and each sees
/// what the members before it already gained.
#[derive(Debug, Clone, Default)]
pub struct FixpointChain {
    /// The group, the function itself included, sorted. One name when the
    /// function only calls itself.
    pub group: Vec<String>,
    /// Each pass that grew the set: the atoms it added, each with the
    /// callee or operation that added it. Never empty steps.
    pub steps: Vec<Vec<TracedEffect>>,
}

// ── Result ──────────────────────────────────────────────────────

pub struct EffectCheckResult {
    /// Inferred effects for each function (by name).
    pub inferred_effects: HashMap<String, EffectSet>,
    /// For each function in a recursive group (or calling itself), how its
    /// set grew in the fixed point: the chain `karac explain` shows.
    pub fixpoint_chains: HashMap<String, FixpointChain>,
    /// What the body of each function with an explicit clause performs,
    /// by name: `inferred_effects` there starts from the clause, which
    /// callers and diagnostics read, so a clause wider than its body is
    /// visible only here (`karac query effects`, B-2026-12-04-5).
    pub body_effects: HashMap<String, EffectSet>,
    /// The parameters a clause named for each effect it counts as a class
    /// (`writes(f)` on a `File`, `sends(tx)` on a `Sender`), keyed by the
    /// verb's offset and the effect: what `karac query effects` shows as
    /// `"roots"` (B-2026-11-25-35).
    pub declared_roots: HashMap<(usize, Effect), Vec<String>>,
    /// Declared effects for each function.
    pub declared_effects: HashMap<String, DeclaredEffects>,
    /// Expanded effect groups.
    pub expanded_groups: HashMap<String, EffectSet>,
    /// Transparent effect verbs.
    pub transparent_effects: HashSet<String>,
    /// Detected mutual recursion groups with effect resolution traces.
    pub mutual_recursion_groups: Vec<MutualRecursionGroup>,
    /// Whether each function is public (by name). Used by CLI output to
    /// surface per-public-fn inferred effects.
    pub function_visibility: HashMap<String, bool>,
    /// The policy this result was produced under.
    pub public_effects_policy: PublicEffectsPolicy,
    /// Errors and warnings.
    pub errors: Vec<EffectError>,
    /// Phase-8 stdlib-floor § Compiler queries channel sub-item 2.
    /// Empty in v1; future catalogue entries originating from the
    /// effect checker push `CompilerQuery` values here.
    pub queries: Vec<crate::queries::CompilerQuery>,
    /// Phase 6 line 26 slice 8aa: per-call-site effect-variable
    /// substitutions, the sibling of `TypeCheckResult.call_type_subs`.
    /// Maps a call-expression span to (effect-variable name → concrete
    /// `Effect` set), recording how each `with E` named effect
    /// variable resolved at the call site. The bindings are computed
    /// by `compute_call_var_bindings`: for each effect-variable `E`,
    /// the binding is the union of effects supplied at every Fn-slot
    /// parameter position that references `E` in the callee's
    /// signature. When `E` has no Fn-slot references (e.g.
    /// `fn op[T, with E](item: T) with E` with no closure args), the
    /// resolved set is empty (`⊥`) — semantically correct because
    /// the callee has no path to produce concrete effects through
    /// `E`. The Kāra effect model is callee-effects-flow-UP (not
    /// caller-context-flows-DOWN), so the caller's `with` clause is
    /// NOT broadcast into `E`. Slice 8ab (entry 35) threads this
    /// table from `EffectCheckResult` through `src/cli.rs` to
    /// codegen; slice 8y (entry 32) consumes it to gate
    /// state-machine emission on whether the resolved per-call
    /// effects include any network-yield verb. Empty entries are
    /// omitted (a call site without any `with E` bindings has no
    /// table entry); consumers default to "no constraints" when the
    /// lookup misses.
    pub call_effect_subs: FxHashMap<SpanKey, HashMap<String, HashSet<Effect>>>,
    /// The functions whose declarations name effects their bodies never
    /// perform: the `unused_effect` lint's candidates, which the CLI reports
    /// at the level the attributes and lint flags give it.
    pub unused_effects: Vec<UnusedEffect>,
    /// Under `public_effects = "inferred"`, the package's own public
    /// functions, by name and sorted: the ones whose effects `karac build`
    /// shows. A dependency's and the library's are not among them.
    pub inferred_public: Vec<String>,
}

// ── Effect Checker ──────────────────────────────────────────────

/// What the effect checker reads from the typechecker about `dyn` values
/// (design.md § `dyn Trait`, Effects), built by [`crate::dyn_tables`].
#[derive(Debug, Clone, Default)]
pub struct DynTables {
    /// Each coercion to a `dyn` type, by the coerced expression's node.
    pub coercions: FxHashMap<crate::ids::NodeId, DynCoercion>,
    /// Each expression typed as a `dyn` value, or a view of one, whose type
    /// writes a `with` clause, by node.
    pub clauses: FxHashMap<crate::ids::NodeId, DynValue>,
    /// Each expression typed as a `dyn` value, or a view of one, whose type
    /// writes NO clause: a call through one has every effect (design.md §
    /// `dyn Trait`, B-2026-11-14-34).
    pub unclaused: FxHashMap<crate::ids::NodeId, String>,
}

/// A coercion to `dyn`: the trait, the concrete type's name when it has a
/// plain one, and the target type's `with` clause.
#[derive(Debug, Clone)]
pub struct DynCoercion {
    pub trait_name: String,
    pub concrete: Option<String>,
    pub clause: Option<EffectList>,
}

/// The `next` a `for` loop over a value of the library type `name` calls,
/// when that `next` has effects of its own: a channel receiver's receives
/// (B-2026-12-02-227). The loop charges it whether or not the program writes
/// a trait impl, so [`crate::node_type_facts`] keeps these iterables' types.
pub fn effectful_library_iteration(name: &str) -> Option<&'static str> {
    match name {
        "Receiver" | "ReceiverIter" => Some("ReceiverIter.next"),
        _ => None,
    }
}

/// A `dyn` value whose type writes a `with` clause.
/// The expressions the typechecker typed as a primitive integer, and those
/// typed as a heap collection, by `NodeId` ([`crate::node_type_facts`]).
#[derive(Debug, Clone, Default)]
pub struct NodeTypeFacts {
    pub ints: FxHashSet<crate::ids::NodeId>,
    pub heap: FxHashSet<crate::ids::NodeId>,
    /// Receivers whose `.clone()` builds a heap value: a `String`, a
    /// collection, a `Box`, or an `Option`, tuple, array or derived-`Clone`
    /// type holding one (B-2026-11-25-51). And those typed `Option[ref T]`
    /// whose `.cloned()` does, by `T`.
    pub clone_allocs: FxHashSet<crate::ids::NodeId>,
    pub cloned_allocs: FxHashSet<crate::ids::NodeId>,
    /// Receivers of a closed type whose `.clone()` builds nothing on the
    /// heap (`(i64, bool)`, a derived-`Clone` struct of numbers): the
    /// name-matched `Map.clone` seed is not charged on them.
    pub clone_free: FxHashSet<crate::ids::NodeId>,
    /// Expressions typed `BufReader[TcpStream]` or `BufWriter[TcpStream]`
    /// (or over a `TlsStream`, B-2026-11-10-28): a call on one has the
    /// connection's effects (B-2026-11-10-14).
    pub net_buffers: FxHashSet<crate::ids::NodeId>,
    /// Expressions typed `BufReader[ChildStdout]` (or `[ChildStderr]`) or
    /// `BufWriter[ChildStdin]`: a call on one has the pipe's effects, and
    /// suspends where the pipe's own calls do (B-2026-11-27-76).
    pub pipe_buffers: FxHashSet<crate::ids::NodeId>,
    /// Expressions whose type holds no channel end, pipe or other handle
    /// (numbers, text, collections of them): a value of one cannot carry a
    /// resource rooted at a parameter (design.md § Value-rooted resources).
    pub plain: FxHashSet<crate::ids::NodeId>,
    /// Method calls on a raw pointer (`*const T` / `*mut T`), by span
    /// (`TypeCheckResult::pointer_method_receiver_pointees`): their
    /// `read_volatile` / `write_volatile` are the `volatile_read` /
    /// `volatile_write` intrinsics' device access (B-2026-11-26-98).
    pub raw_ptr_calls: FxHashSet<SpanKey>,
    /// Expressions and patterns whose type owns a value of a type with a
    /// `Drop` impl, each with those types' names: dropping one runs their
    /// `drop` bodies (core semantics §12 default 3, B-2026-11-17-13).
    pub drops: FxHashMap<crate::ids::NodeId, Vec<String>>,
    /// The same, per struct or enum name, for a receiver `own self`.
    pub drops_by_type: FxHashMap<String, Vec<String>>,
    /// Each `shared` struct's fields that carry a borrow flag: declared
    /// `mut`, of a type neither `Copy` nor counted (core semantics §6.2).
    /// An access to one is a `panics` atom, since another handle may hold
    /// the flag (design.md §12 Effect lattice, B-2026-11-19-21).
    pub flagged_fields: FxHashMap<String, FxHashSet<String>>,
    /// Expressions typed by one of those structs, seen through `ref` /
    /// `mut ref`, each with the struct's name.
    pub flag_objects: FxHashMap<crate::ids::NodeId, String>,
    /// Expressions typed by a struct with a field of function type, seen
    /// through `ref` / `mut ref`, each with the struct's name: a call
    /// through such a field has the effects its type declares
    /// (B-2026-11-19-38).
    pub fn_field_objects: FxHashMap<crate::ids::NodeId, String>,
    /// The typechecker's `Trait.m(x)` calls, by span, with the name as
    /// written (`TypeCheckResult::ufcs_calls`).
    pub ufcs_calls: FxHashMap<SpanKey, String>,
    /// The spans copies of one trait default body share, in a program where
    /// two impls take one default (`TypeCheckResult::default_copy_spans`),
    /// and each method call's callee by its own node. A span-keyed table
    /// holds only the last copy's entry there.
    pub default_copy_spans: FxHashSet<SpanKey>,
    pub copy_method_callees: FxHashMap<crate::ids::NodeId, String>,
    /// The `Type.method` each operator on a program type runs, by the
    /// operator's node (`TypeCheckResult::node_operator_calls`).
    pub operator_calls: FxHashMap<crate::ids::NodeId, String>,
    /// What the element traits reach in each expression's type, for the
    /// expressions where one reaches anything ([`ElemImplIndex::of`]), and
    /// the index itself, for the types a call binds its parameters to.
    pub elem_impls: FxHashMap<crate::ids::NodeId, std::sync::Arc<TypeImpls>>,
    pub elem_index: std::sync::Arc<ElemImplIndex>,
    /// The type of each expression whose type names a type the program
    /// wrote a trait impl for, a type parameter, or a `dyn` or opaque type:
    /// what a library method's bounds are charged on (`sig_bounds`).
    pub node_types: FxHashMap<crate::ids::NodeId, std::sync::Arc<crate::typechecker::Type>>,
    /// The type behind each `impl Trait` return, by where it is written
    /// (`TypeCheckResult::impl_trait_witness_types`).
    pub witness_types: FxHashMap<SpanKey, crate::typechecker::Type>,
}

#[derive(Debug, Clone)]
pub struct DynValue {
    pub trait_name: String,
    pub clause: EffectList,
}

/// Pre-minted symbols for the fixed names the body walkers push on hot
/// paths (name-interning spike stage 3). Everything here is interned
/// once at construction so `collect_calls_in_expr` and friends compare
/// `Symbol`s instead of allocating/format!-ing per call site.
pub(crate) struct BuiltinSyms {
    pub(crate) builtin_index: Symbol,
    pub(crate) builtin_unwrap: Symbol,
    pub(crate) builtin_expect: Symbol,
    pub(crate) builtin_div_rem: Symbol,
    pub(crate) builtin_int_overflow: Symbol,
    pub(crate) builtin_heap_alloc: Symbol,
    pub(crate) builtin_refinement_assert: Symbol,
    pub(crate) builtin_borrow_flag: Symbol,
    pub(crate) float_trunc_to_int: Symbol,
    pub(crate) try_alloc: Symbol,
    pub(crate) unwrap: Symbol,
    pub(crate) expect: Symbol,
    pub(crate) main: Symbol,
}

impl BuiltinSyms {
    fn new(interner: &Interner) -> Self {
        BuiltinSyms {
            builtin_index: interner.intern("__builtin_index"),
            builtin_unwrap: interner.intern("__builtin_unwrap"),
            builtin_expect: interner.intern("__builtin_expect"),
            builtin_div_rem: interner.intern("__builtin_div_rem"),
            builtin_int_overflow: interner.intern(INT_OVERFLOW_KEY),
            builtin_heap_alloc: interner.intern(HEAP_ALLOC_KEY),
            builtin_refinement_assert: interner.intern("__builtin_refinement_assert"),
            builtin_borrow_flag: interner.intern(BORROW_FLAG_KEY),
            float_trunc_to_int: interner.intern("float.trunc_to_int"),
            try_alloc: interner.intern(crate::fallible_alloc::TRY_ALLOC_EFFECT_KEY),
            unwrap: interner.intern("unwrap"),
            expect: interner.intern("expect"),
            main: interner.intern("main"),
        }
    }
}

/// One bound-dispatch fact met while `compute_bound_calls` walks a body
/// (B-2026-10-15-21).
#[derive(Debug, Clone)]
pub(crate) enum BoundEvent {
    /// `x.method(..)` on a value of type parameter `param`, through a bound
    /// whose trait method declares no effects.
    TypeParam { param: String, method: Symbol },
    /// A call to a method with no body in the program, bounded on trait
    /// `tr` for the type parameter `param`: whatever `param` is, the call
    /// may run its impl of `tr` (`sig_bounds`).
    TraitParam { param: String, tr: String },
    /// A call to the user function or method `callee`, at call node `node`.
    Generic {
        callee: Symbol,
        node: crate::ids::NodeId,
    },
}

/// Handle to a function body the checker walks: a direct borrow of the
/// AST for real functions and impl methods (`program` outlives the
/// checker, so this is the zero-clone common case) or a synthesized
/// trait-default stub (owned, `Rc`-shared). Cloning a handle is a
/// pointer copy / refcount bump — never a deep body clone. Before this
/// existed, `collect_function_info` deep-cloned EVERY function body in
/// the program into the checker (`Rc::new(f.clone())`) — ~89% of all
/// front-end `Expr` clone allocations (name-interning spike, DHAT).
#[derive(Clone)]
pub(crate) enum FnHandle<'a> {
    Ast(&'a Function),
    Stub(Rc<Function>),
}

impl std::ops::Deref for FnHandle<'_> {
    type Target = Function;
    fn deref(&self) -> &Function {
        match self {
            FnHandle::Ast(f) => f,
            FnHandle::Stub(f) => f,
        }
    }
}

pub struct EffectChecker<'a> {
    pub(crate) program: &'a Program,
    /// Per-compilation name interner: every function-name key in the
    /// tables below is a `Symbol` minted here. Resolve back to text
    /// only at diagnostic-emission and result-boundary sites.
    pub(crate) interner: Interner,
    /// Pre-minted symbols for fixed walker names (see [`BuiltinSyms`]).
    pub(crate) syms: BuiltinSyms,
    /// Bare stdlib method name → pre-seeded qualified keys (the old
    /// `STDLIB_METHOD_MAP` linear scan, now one `Symbol` map probe per
    /// method-call site).
    pub(crate) stdlib_method_seeds: FxHashMap<Symbol, Vec<Symbol>>,
    /// Public-function effect declaration policy (see `PublicEffectsPolicy`).
    pub(crate) public_effects_policy: PublicEffectsPolicy,
    /// Expanded effect groups: group name → EffectSet.
    pub(crate) expanded_groups: FxHashMap<String, EffectSet>,
    /// Per-profile knob carrier — the active compile profile plus any
    /// `[profile]`-table knobs. Determines which effects are forbidden at
    /// extern sites (via the active profile) and carries the typed knobs
    /// downstream consumers read. Use [`Self::profile`] for the bare profile.
    pub(crate) profile_config: ProfileConfig,
    /// Transparent effect verb names.
    pub(crate) transparent_effects: FxHashSet<String>,
    /// Declared effects per function name.
    pub(crate) declared_effects: FxHashMap<Symbol, DeclaredEffects>,
    /// Inferred effects per function name.
    pub(crate) inferred_effects: FxHashMap<Symbol, EffectSet>,
    /// [`EffectCheckResult::body_effects`], filled after inference.
    pub(crate) body_effects: FxHashMap<Symbol, EffectSet>,
    /// For each function in a recursive group, the group and what each
    /// pass of the fixed point added to its set (B-2026-11-24-46).
    pub(crate) fixpoint_chains: FxHashMap<Symbol, (Vec<Symbol>, Vec<Vec<TracedEffect>>)>,
    /// Whether each function is public.
    pub(crate) function_visibility: FxHashMap<Symbol, bool>,
    /// The library's `#[observability]` functions (`std.log`): a call to
    /// one adds no effect (design.md § Observability).
    pub(crate) observability: FxHashSet<Symbol>,
    /// Function spans for error reporting.
    pub(crate) function_spans: FxHashMap<Symbol, Span>,
    /// Functions carrying `#[allow(mutual_recursion_note)]`
    /// (B-2026-08-21-2). The effect checker has no access to the
    /// typechecker's `lint_override_stack` cascade, so the attribute is read
    /// straight off the declaration exactly as `ownership.rs` does for
    /// `rc_fallback` — the established pattern for a phase outside the
    /// typechecker. A group is suppressed when ANY member carries the allow:
    /// the note describes the CYCLE, not one function, so annotating any
    /// participant is the user saying that cycle is intentional.
    pub(crate) mutual_recursion_allow: FxHashSet<Symbol>,
    /// Every channel-endpoint parameter name declared anywhere in the program
    /// (B-2026-08-21-32) — the precise signal for "this verb's resource is
    /// value-rooted". See `canonical_resource_name` for why the cheaper
    /// "not locally declared" test is unsound.
    pub(crate) channel_param_names: std::collections::HashSet<String>,
    /// True while `parse_signature_effects` reads the clause of a method in
    /// an `impl` of a channel endpoint (`impl Sender[T]`), where a resource
    /// rooted at `self` is the channel (B-2026-10-31-4).
    pub(crate) self_is_channel_endpoint: bool,
    /// The capability class of the receiver's type, while a signature's
    /// clause is parsed: `receives(self)` on a `ChildStdout` method is
    /// `receives(ChildPipe)` ([`crate::ast::handle_class_of`]).
    pub(crate) self_class: Option<&'static str>,
    /// The parameters of the signature being parsed, each with its root
    /// position (`0` the receiver, `i + 1` the `i`th parameter), and what
    /// its clause roots at them: see [`Self::declared_value_roots`].
    pub(crate) root_param_positions: Vec<(String, u32)>,
    pub(crate) last_value_roots: inference::ValueRoots,
    /// Per callee, the effects on a channel or a child's pipe its clause
    /// roots at the receiver or at a parameter, with their positions
    /// (design.md § Value-rooted resources). A caller passing its own
    /// local there is not charged them.
    pub(crate) declared_value_roots: FxHashMap<Symbol, inference::ValueRoots>,
    /// The same, for the effects inference finds rooted in a function's
    /// parameters.
    pub(crate) inferred_value_roots: FxHashMap<Symbol, inference::ValueRoots>,
    /// The call shapes of each body, by call span: computed once.
    pub(crate) call_shapes:
        std::cell::RefCell<FxHashMap<Symbol, std::rc::Rc<inference::CallShapes>>>,
    /// The parameters of that signature that root a resource this checker
    /// does not charge: every one whose type is not a channel endpoint
    /// (B-2026-10-31-9). See `parse_effect_list`.
    pub(crate) uncharged_root_params: Vec<String>,
    /// The parameters of that signature whose type is a file or a
    /// connection, with the class a resource rooted at one collapses to
    /// (`writes(f)` on an `f: ref File` is `writes(FileSystem)`;
    /// B-2026-11-25-35).
    pub(crate) class_root_params: Vec<(String, &'static str)>,
    /// The channel-endpoint parameters of that signature.
    pub(crate) channel_root_params: Vec<String>,
    /// For a clause that names a resource rooted at a parameter (`writes(f)`,
    /// `sends(tx)`), which this checker counts as its class: the parameter
    /// names, keyed by the verb's offset and the effect it became, so a
    /// query can show what the clause wrote (B-2026-11-25-35).
    pub(crate) declared_roots: FxHashMap<(usize, Effect), Vec<String>>,
    /// Functions and their AST bodies (for inference). [`FnHandle`]
    /// borrows the AST directly (the SCC convergence loop and
    /// whole-program walks clone the HANDLE, never the body — review
    /// item 9b, then the stage-3 zero-copy upgrade).
    pub(crate) function_bodies: FxHashMap<Symbol, FnHandle<'a>>,
    /// Impl method bodies: "TypeName.method" → Function (same rationale).
    pub(crate) method_bodies: FxHashMap<Symbol, FnHandle<'a>>,
    /// Bare method name → the `method_bodies` keys ending in `.name`, built
    /// once at the end of `collect_function_info`. The name-only fallback in
    /// `collect_calls_in_expr` consults this instead of scanning every key
    /// per call site — that scan (with a `format!` per probe) was the single
    /// largest front-end cost on call-graph-heavy programs.
    pub(crate) method_name_index: FxHashMap<Symbol, Vec<Symbol>>,
    /// Free-function names reachable as a *value* (B-2026-08-23-7).
    ///
    /// The effect model is name-based: effects flow along call-graph edges
    /// keyed by function symbol. A function mentioned as a VALUE — `let f =
    /// save`, `v.push(save)`, `Holder { f: save }`, `fn get() { save }` —
    /// leaves that model entirely, so the callee's declared effects used to
    /// reach nobody and a `pub fn` could perform them with no declaration.
    ///
    /// The walker in `modbind_synth.rs` consults this at every identifier in
    /// value position and pushes a synthetic call edge, so the existing
    /// propagation carries the effect exactly as a direct call would. Holds
    /// `function_bodies` keys only: `method_bodies` is keyed `Type.method`,
    /// which a bare identifier can never name.
    pub(crate) fn_value_ref_syms: FxHashSet<Symbol>,
    /// Per-function function-as-value call edges (B-2026-08-23-7), computed
    /// once from `fn_value_ref_syms` and reused by both consumers. See
    /// `collect_fn_value_ref_calls_in_block` for why this is cached.
    pub(crate) fn_value_ref_calls: FxHashMap<Symbol, Vec<(Symbol, Span)>>,
    /// Functions that call polymorphic (`with _`) callees.
    pub(crate) calls_polymorphic: FxHashSet<Symbol>,
    /// Functions that explicitly declare `with _` (anonymous polymorphism)
    /// — distinct from `with E` (named) declarations. The viral rule fires
    /// only for `with _` callees: `with E` is resolved at the call site
    /// against concrete bindings, so it does not "leak" through callers
    /// that lack a `with _` of their own.
    pub(crate) fn_uses_with_underscore: FxHashSet<Symbol>,
    /// Per-function generic-parameter bounds index: function key (e.g.
    /// `"sort"` or `"Wrapper.default"`) → param name → bounds. Populated
    /// once before inference; consulted by `extract_trait_assoc_fn_keys`
    /// to redirect `T.method()` and bare `method()` calls to the matching
    /// `Trait.method` ceiling key.
    pub(crate) fn_bounds_index: FxHashMap<Symbol, FxHashMap<String, Vec<TraitBound>>>,
    /// Per-function effect-variable position index: function key → effect
    /// variable name → list of parameter indices whose `Fn(...) with E`
    /// type references that variable. Populated after `collect_function_info`;
    /// consulted by `compute_call_var_bindings`, which solves each variable
    /// at a call as the union of the function values bound to its positions
    /// (design.md § Effect variables, "Several values give the union of
    /// their sets"; B-2026-11-25-30).
    pub(crate) fn_effect_var_positions: FxHashMap<Symbol, FxHashMap<String, Vec<usize>>>,
    /// The parameter positions of each method whose function type names an
    /// effect variable its `impl` block declares (design.md § Effect
    /// variables). Those are solved per receiver value, not per call
    /// (`effect_vars.rs`).
    pub(crate) impl_effect_var_positions: FxHashMap<Symbol, FxHashMap<String, Vec<usize>>>,
    /// Method-call → resolved `Type.method` key, populated by the typechecker
    /// (`TypeCheckResult.method_callee_types`). Used by `MethodCall` arms in
    /// `collect_calls_in_expr` (function-reference arg propagation) and in
    /// `check_subtyping_in_expr_owned` (Fn-slot subtyping) to resolve the
    /// callee precisely instead of falling back to per-method-name heuristics.
    /// Empty when constructed via the unparameterised `new` family.
    pub(crate) method_callee_types: FxHashMap<SpanKey, Symbol>,
    /// See [`NodeTypeFacts::default_copy_spans`].
    pub(crate) default_copy_spans: FxHashSet<SpanKey>,
    pub(crate) copy_method_callees: FxHashMap<crate::ids::NodeId, Symbol>,
    /// See [`NodeTypeFacts::operator_calls`].
    pub(crate) operator_calls: FxHashMap<crate::ids::NodeId, Symbol>,
    /// See [`NodeTypeFacts::elem_impls`].
    pub(crate) elem_impls: FxHashMap<crate::ids::NodeId, std::sync::Arc<TypeImpls>>,
    pub(crate) elem_index: std::sync::Arc<ElemImplIndex>,
    /// See [`NodeTypeFacts::node_types`] and [`NodeTypeFacts::witness_types`].
    pub(crate) sig_types: FxHashMap<crate::ids::NodeId, std::sync::Arc<crate::typechecker::Type>>,
    pub(crate) witness_types: FxHashMap<SpanKey, crate::typechecker::Type>,
    /// The program's impls and traits, for the signature rule.
    pub(crate) sig: sig_bounds::SigIndex<'a>,
    /// Each operator expression the typechecker dispatched to a program impl
    /// (`TypeCheckResult.user_operator_calls`), by span, with its `Type.method`
    /// key. The lowering rewrites an operator only when its operands share a
    /// type, so `v * 2.0` on `impl Mul[f64] for V` (and `2.0 * c` on
    /// `impl Mul[Col] for f64`) stays a `Binary`, and this is what charges it
    /// the impl's effects (B-2026-10-29-51). A `?` that converts its error
    /// through a program `From` impl is here too, by the `?`'s span
    /// (B-2026-11-04-18). Empty when constructed via the unparameterised
    /// `new` family.
    pub(crate) user_operator_calls: FxHashMap<SpanKey, Symbol>,
    /// Each coercion to a `dyn` type, by the coerced expression's node
    /// ([`DynTables::coercions`]). Empty when constructed via the
    /// unparameterised `new` family.
    pub(crate) dyn_coercions: FxHashMap<crate::ids::NodeId, DynCoercion>,
    /// Each expression typed as a `dyn` value whose type writes a `with`
    /// clause, by node ([`DynTables::clauses`]).
    pub(crate) dyn_clauses: FxHashMap<crate::ids::NodeId, DynValue>,
    /// [`DynTables::unclaused`].
    pub(crate) dyn_unclaused: FxHashMap<crate::ids::NodeId, String>,
    /// The seeded key a call through a `dyn` value with a clause is charged:
    /// by the clause as written and the trait method's key.
    pub(crate) dyn_clause_keys: FxHashMap<(String, Symbol), Symbol>,
    /// Per trait method whose written clause is a ceiling (`Trait.method`),
    /// a seeded key holding that ceiling: a call through a bound has the
    /// clause's effects whatever the instance (design.md §12 Trait methods
    /// and generic calls, B-2026-11-06-29).
    pub(crate) bound_ceiling_keys: FxHashMap<Symbol, Symbol>,
    /// The coercions to a `dyn` type with a clause already checked against
    /// it, so each is reported once.
    pub(crate) dyn_clause_checked: FxHashSet<crate::ids::NodeId>,
    /// The non-escaping `dyn` parameters of each function, method and trait
    /// method (`dyn_effects.rs`).
    pub(crate) dyn_params: FxHashMap<Symbol, Vec<dyn_effects::DynParam>>,
    /// The identifiers that name a non-escaping `dyn` parameter: a call
    /// through one is charged to the callers (`dyn_effects.rs`).
    pub(crate) dyn_param_uses: FxHashSet<crate::ids::NodeId>,
    /// `(trait, type)` → the methods a `dyn` value of that type runs: the
    /// impl's own, and the defaults it does not override.
    pub(crate) dyn_impl_methods: FxHashMap<(String, String), Vec<Symbol>>,
    /// Each trait's direct supertraits.
    pub(crate) dyn_supertraits: FxHashMap<String, Vec<String>>,
    /// Per-call-site type-parameter substitutions, populated by the
    /// typechecker (`TypeCheckResult.call_type_subs`). Maps a call-expression
    /// span to a `param_name → resolved_type_name` table — concrete entries
    /// (`"Vec[i64]"`) come from the typechecker's solver. Round 10.3 step 7
    /// reads this to render a fully-monomorphized callee signature in E0404
    /// diagnostics, so the user sees `Fn(i64) -> ()` instead of `Fn(T) -> ()`
    /// when a generic call's effect-subtyping check fails. Empty when
    /// constructed via the unparameterised `new` family.
    pub(crate) call_type_subs: FxHashMap<SpanKey, FxHashMap<String, String>>,
    /// Each generic call's solved type arguments, keyed by the call
    /// expression's `NodeId` (`TypeCheckResult.node_call_subs`). Unlike
    /// `call_type_subs` it covers a method call's IMPL parameters
    /// (`svc.add(x)` on a `Service[Mem]` binds `S = Mem`) and keeps a type
    /// parameter distinct from a type of the same spelling. B-2026-10-15-21
    /// reads it to charge a call through a bound to the instance it is made
    /// at.
    pub(crate) node_call_subs:
        FxHashMap<crate::ids::NodeId, FxHashMap<String, crate::typechecker::Type>>,
    /// Expressions whose type is a type parameter, or a `ref` / `mut ref` to
    /// one (`s` in `s.save(1)` with `s: mut ref S`), keyed by `NodeId` and
    /// naming the parameter. Built from `TypeCheckResult.node_types` by
    /// [`crate::typeparam_value_nodes`].
    pub(crate) typeparam_nodes: FxHashMap<crate::ids::NodeId, String>,
    /// Expressions the typechecker typed as a primitive integer (or a `ref`
    /// to one), from [`crate::node_type_facts`]: an operator the lowering
    /// leaves in place (`x += 1`, a mixed-type `a + b`) is a `panics` atom
    /// when its operand is one of these (B-2026-11-04-29).
    pub(crate) int_nodes: FxHashSet<crate::ids::NodeId>,
    /// Expressions typed as a heap collection (`Vec`, `Map`, `Set`, …): a
    /// bare `[1, 2]` literal typed `Vec[i64]` allocates (B-2026-11-04-28).
    pub(crate) heap_nodes: FxHashSet<crate::ids::NodeId>,
    /// [`NodeTypeFacts::clone_allocs`] and [`NodeTypeFacts::cloned_allocs`].
    pub(crate) clone_alloc_nodes: FxHashSet<crate::ids::NodeId>,
    pub(crate) cloned_alloc_nodes: FxHashSet<crate::ids::NodeId>,
    /// [`NodeTypeFacts::clone_free`].
    pub(crate) clone_free_nodes: FxHashSet<crate::ids::NodeId>,
    /// [`NodeTypeFacts::net_buffers`].
    pub(crate) net_buffer_nodes: FxHashSet<crate::ids::NodeId>,
    /// [`NodeTypeFacts::pipe_buffers`].
    pub(crate) pipe_buffer_nodes: FxHashSet<crate::ids::NodeId>,
    /// [`NodeTypeFacts::plain`].
    pub(crate) plain_nodes: FxHashSet<crate::ids::NodeId>,
    /// See [`NodeTypeFacts::raw_ptr_calls`].
    pub(crate) raw_ptr_calls: FxHashSet<SpanKey>,
    /// B-2026-10-15-21: per function, the `(type parameter, method)` pairs its
    /// body calls through a bound whose trait method declares no effects,
    /// directly or through a generic callee instantiated at one of its own
    /// parameters. design.md § Generics charges such a call "the effects of
    /// the instance's method", so these are left out of the function's own
    /// effects and resolved at each call site from `node_call_subs`.
    pub(crate) bound_calls: FxHashMap<Symbol, FxHashSet<(String, Symbol)>>,
    /// Per function, the `(type parameter, trait)` pairs its body hands to
    /// a method with no body in the program that is bounded on the trait
    /// ([`BoundEvent::TraitParam`]): resolved at each call site like
    /// `bound_calls`.
    pub(crate) bound_traits: FxHashMap<Symbol, FxHashSet<(String, String)>>,
    /// Set only while `compute_bound_calls` walks a body: the bound-dispatch
    /// events that walk meets, in order.
    pub(crate) bound_events: std::cell::RefCell<Option<Vec<BoundEvent>>>,
    /// The program's trait names, for `fallback_can_reach`.
    pub(crate) trait_names: FxHashSet<String>,
    /// Which type implements which trait, for `fallback_can_reach`.
    pub(crate) trait_impls: TraitImpls,
    /// Phase 6 line 26 slice 8aa: per-call-site effect-variable
    /// substitutions, populated by `check_call_args_subtyping` from
    /// the existing `compute_call_var_bindings` output. Exposed via
    /// `EffectCheckResult.call_effect_subs` for downstream consumption
    /// (slice 8ab → codegen → slice 8y). See the
    /// `EffectCheckResult.call_effect_subs` doc-comment for the
    /// binding-model rationale.
    pub(crate) call_effect_subs: FxHashMap<SpanKey, HashMap<String, HashSet<Effect>>>,
    /// Per `let mut` module binding: its synthetic resource name and
    /// any modifying attributes. Populated once during `check()`
    /// setup; consumed by the call-collection walker in
    /// `modbind_synth.rs` to emit `__modbind_read.<NAME>` /
    /// `__modbind_write.<NAME>` synthetic call entries at every
    /// read/write site (design.md §1322 + §1330).
    pub(crate) modbind_let_mut: FxHashMap<Symbol, ModBindingInfo>,
    /// Per-`LazyLock[T]` MODULE binding: the initializer closure recorded at
    /// its `LazyLock.new(|| ...)` site, so a `X.get()` call site can be
    /// attributed the closure's effects (B-2026-08-26-16).
    ///
    /// design.md § Module-Level Bindings: "the effect system attributes the
    /// first-access initialization to the *calling* function, not to the
    /// module." The closure is stored at module scope and RUN at an
    /// arbitrary later call site, so the attribution has to travel from the
    /// binding to each `get()` caller — which is exactly what this map
    /// carries. It is the effect-checker twin of codegen's `lazy_var_inits`
    /// and the interpreter's `lazy_init_table`; all three exist because the
    /// same closure has to be found again from the binding's NAME.
    ///
    /// Only MODULE bindings are recorded. A local
    /// `let c: LazyLock[T] = LazyLock.new(|| ...)` needs no entry: its
    /// closure is a sub-expression of the enclosing function body, so the
    /// ordinary walk already descends into it and attributes it to that
    /// function (verified — the local form was never part of this defect).
    pub(crate) lazy_lock_inits: FxHashMap<Symbol, crate::ast::Expr>,
    /// Re-entrancy guard for the walk above. `let A = LazyLock.new(|| B.get())`
    /// paired with `let B = LazyLock.new(|| A.get())` is a cycle through the
    /// binding table that the AST itself does not contain, so the recursion
    /// needs a visited set that plain structural descent does not. `RefCell`
    /// because `collect_calls_in_expr` takes `&self`.
    pub(crate) lazy_lock_in_progress: std::cell::RefCell<rustc_hash::FxHashSet<Symbol>>,
    /// The extents a walk of a body meets where a provider is bound: each
    /// `with_provider[R](p, f)`'s `f`, and each `providers { R => p } in`
    /// body, with `R`. The call supplies `R` there, so `R` is not among the
    /// enclosing function's effects (core semantics §14.4, B-2026-11-17-14).
    /// `RefCell` because `collect_calls_in_expr` takes `&self`; filled while
    /// [`Self::body_calls`] walks one body.
    pub(crate) provider_regions: std::cell::RefCell<Vec<(Span, String)>>,
    /// See [`NodeTypeFacts::drops`].
    pub(crate) drop_nodes: FxHashMap<crate::ids::NodeId, Vec<String>>,
    /// See [`NodeTypeFacts::drops_by_type`].
    pub(crate) drops_by_type: FxHashMap<String, Vec<String>>,
    /// See [`NodeTypeFacts::flagged_fields`].
    pub(crate) flagged_fields: FxHashMap<String, FxHashSet<String>>,
    /// The `(type, method)` pairs of [`apart_impl_methods`]: each trait
    /// impl's method among them is keyed `Type.method#Trait`.
    pub(crate) apart_methods: FxHashSet<(String, String)>,
    /// Each struct's fields whose type holds a function type with an effect
    /// clause, as `(struct, field)`: a closure stored into one is not run
    /// (B-2026-11-19-22).
    pub(crate) clause_slots: FxHashSet<(String, String)>,
    /// See [`stores_beside_value_calls`].
    pub(crate) kept_stores: FxHashSet<crate::ids::NodeId>,
    /// Each `with E` method call on a receiver whose type spells the set,
    /// with the synthetic callee that holds the set (`stored_charges.rs`).
    pub(crate) spelled_call_charges: FxHashMap<crate::ids::NodeId, Symbol>,
    /// The function values stored on the way into a place whose type
    /// spells the set, which are not charged where named
    /// (`stored_charges.rs`).
    pub(crate) stored_fn_values: FxHashSet<crate::ids::NodeId>,
    /// `Trait.m(x)` calls, by span, with the trait as written: the call is
    /// charged that trait's impl when the type has `m` from more than one
    /// source (B-2026-11-19-14).
    pub(crate) ufcs_traits: FxHashMap<SpanKey, String>,
    /// See [`NodeTypeFacts::flag_objects`].
    pub(crate) flag_objects: FxHashMap<crate::ids::NodeId, String>,
    /// See [`NodeTypeFacts::fn_field_objects`].
    pub(crate) fn_field_objects: FxHashMap<crate::ids::NodeId, String>,
    /// Each call through an escaping function value, with the seeded key
    /// it is charged (`fn_values.rs`, B-2026-11-19-38).
    pub(crate) fn_value_calls: FxHashMap<crate::ids::NodeId, Symbol>,
    /// Per function, the `T.drop` bodies its own drops may run, each with
    /// the site: charged as calls (core semantics §12 default 3,
    /// B-2026-11-17-13). Built by `drop_edges` once the bodies are final.
    pub(crate) drop_calls: FxHashMap<Symbol, Vec<(Symbol, Span)>>,
    /// Names of refinement type aliases (`type Name = Base where <pred>`).
    /// Derived directly from the AST. Consulted by the `Cast` arm of
    /// `collect_calls_in_expr`: an `x as Refined` cast is a runtime
    /// predicate assertion that propagates `panics`, attributed to the
    /// synthetic `__builtin_refinement_assert` callee (phase-9 step 3).
    pub(crate) refinement_type_names: FxHashSet<Symbol>,
    pub(crate) errors: Vec<EffectError>,
}

impl<'a> EffectChecker<'a> {
    pub fn new(program: &'a Program) -> Self {
        Self::new_with_policy(program, PublicEffectsPolicy::default())
    }

    pub fn new_with_policy(program: &'a Program, policy: PublicEffectsPolicy) -> Self {
        Self::new_with_policy_and_profile(program, policy, CompileProfile::Default)
    }

    pub fn new_with_policy_and_profile(
        program: &'a Program,
        policy: PublicEffectsPolicy,
        profile: CompileProfile,
    ) -> Self {
        Self::new_with_policy_and_config(program, policy, ProfileConfig::with_profile(profile))
    }

    /// Construct with the full per-profile knob carrier. The path the
    /// `Pipeline` takes — `new_with_policy_and_profile` wraps a bare profile
    /// for callers that have no knobs.
    pub fn new_with_policy_and_config(
        program: &'a Program,
        policy: PublicEffectsPolicy,
        profile_config: ProfileConfig,
    ) -> Self {
        let interner = Interner::new();
        let syms = BuiltinSyms::new(&interner);
        // Bare stdlib method name → pre-seeded qualified keys. The
        // walker matches these conservatively by method name (no
        // receiver type info at collection time); see the seed-list
        // comments in `collect_calls_in_expr`'s history for the
        // per-entry rationale (over-approximation is acceptable, false
        // negatives are not).
        const STDLIB_METHOD_MAP: &[(&str, &str)] = &[
            ("push", "Vec.push"),
            ("push", "Arena.push"),
            ("intern", "Interner.intern"),
            ("extend_from_slice", "Vec.extend_from_slice"),
            ("push_back", "VecDeque.push_back"),
            ("push_front", "VecDeque.push_front"),
            ("pop_back", "VecDeque.pop_back"),
            ("pop_front", "VecDeque.pop_front"),
            ("push_str", "String.push_str"),
            ("insert", "Map.insert"),
            ("insert", "SortedSet.insert"),
            ("insert", "SortedMap.insert"),
            ("merge", "SortedMap.merge"),
            ("keys", "SortedMap.keys"),
            ("values", "SortedMap.values"),
            ("entries", "SortedMap.entries"),
            ("clone", "SortedMap.clone"),
            ("range", "SortedMap.range"),
            ("insert", "Set.insert"),
            ("try_insert", "Map.try_insert"),
            ("entry", "Map.entry"),
            ("extend", "Map.extend"),
            ("merge", "Map.merge"),
            ("keys", "Map.keys"),
            ("values", "Map.values"),
            ("entries", "Map.entries"),
            ("clone", "Map.clone"),
            ("clone", "Set.clone"),
            ("union", "Set.union"),
            ("intersection", "Set.intersection"),
            ("difference", "Set.difference"),
            ("send", "Sender.send"),
            ("recv", "Receiver.recv"),
            // B-2026-08-22-20 — `try_recv` needs the same method→qualified
            // routing as `recv`, or its `receives(Channel)` seed is unreachable.
            ("try_recv", "Receiver.try_recv"),
            ("recv_blocking", "Receiver.recv_blocking"),
            ("try_send", "Sender.try_send"),
            ("chunk_by", "Iterator.chunk_by"),
            ("chunks", "Iterator.chunks"),
            ("windows", "Iterator.windows"),
        ];
        let mut stdlib_method_seeds: FxHashMap<Symbol, Vec<Symbol>> = FxHashMap::default();
        for &(method_name, qualified) in STDLIB_METHOD_MAP {
            stdlib_method_seeds
                .entry(interner.intern(method_name))
                .or_default()
                .push(interner.intern(qualified));
        }
        let refinement_type_names = program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::TypeAlias(t) if t.refinement.is_some() => Some(interner.intern(&t.name)),
                // Combined `distinct type T = Base where pred`: the
                // `T(value)` constructor runs a runtime predicate
                // assertion, so the constructor call propagates `panics`
                // (same as a refinement `x as T` cast).
                Item::DistinctType(d) if d.refinement.is_some() => Some(interner.intern(&d.name)),
                _ => None,
            })
            .collect();
        EffectChecker {
            program,
            interner,
            syms,
            stdlib_method_seeds,
            public_effects_policy: policy,
            profile_config,
            expanded_groups: FxHashMap::default(),
            transparent_effects: FxHashSet::default(),
            declared_effects: FxHashMap::default(),
            inferred_effects: FxHashMap::default(),
            body_effects: FxHashMap::default(),
            fixpoint_chains: FxHashMap::default(),
            function_visibility: FxHashMap::default(),
            observability: FxHashSet::default(),
            function_spans: FxHashMap::default(),
            mutual_recursion_allow: FxHashSet::default(),
            channel_param_names: std::collections::HashSet::new(),
            self_is_channel_endpoint: false,
            self_class: None,
            root_param_positions: Vec::new(),
            last_value_roots: FxHashMap::default(),
            declared_value_roots: FxHashMap::default(),
            inferred_value_roots: FxHashMap::default(),
            call_shapes: Default::default(),
            uncharged_root_params: Vec::new(),
            class_root_params: Vec::new(),
            channel_root_params: Vec::new(),
            declared_roots: FxHashMap::default(),
            function_bodies: FxHashMap::default(),
            method_bodies: FxHashMap::default(),
            method_name_index: FxHashMap::default(),
            fn_value_ref_syms: FxHashSet::default(),
            fn_value_ref_calls: FxHashMap::default(),
            calls_polymorphic: FxHashSet::default(),
            fn_uses_with_underscore: FxHashSet::default(),
            fn_bounds_index: FxHashMap::default(),
            fn_effect_var_positions: FxHashMap::default(),
            impl_effect_var_positions: FxHashMap::default(),
            method_callee_types: FxHashMap::default(),
            default_copy_spans: FxHashSet::default(),
            copy_method_callees: FxHashMap::default(),
            operator_calls: FxHashMap::default(),
            elem_impls: FxHashMap::default(),
            elem_index: Default::default(),
            sig_types: FxHashMap::default(),
            witness_types: FxHashMap::default(),
            sig: Default::default(),
            user_operator_calls: FxHashMap::default(),
            dyn_coercions: FxHashMap::default(),
            dyn_clauses: FxHashMap::default(),
            dyn_unclaused: FxHashMap::default(),
            dyn_clause_keys: FxHashMap::default(),
            bound_ceiling_keys: FxHashMap::default(),
            dyn_clause_checked: FxHashSet::default(),
            dyn_params: FxHashMap::default(),
            dyn_param_uses: FxHashSet::default(),
            dyn_impl_methods: FxHashMap::default(),
            dyn_supertraits: FxHashMap::default(),
            call_type_subs: FxHashMap::default(),
            node_call_subs: FxHashMap::default(),
            typeparam_nodes: FxHashMap::default(),
            int_nodes: FxHashSet::default(),
            heap_nodes: FxHashSet::default(),
            clone_alloc_nodes: FxHashSet::default(),
            cloned_alloc_nodes: FxHashSet::default(),
            clone_free_nodes: FxHashSet::default(),
            net_buffer_nodes: FxHashSet::default(),
            pipe_buffer_nodes: FxHashSet::default(),
            plain_nodes: FxHashSet::default(),
            raw_ptr_calls: FxHashSet::default(),
            bound_calls: FxHashMap::default(),
            bound_traits: FxHashMap::default(),
            bound_events: std::cell::RefCell::new(None),
            trait_names: FxHashSet::default(),
            trait_impls: TraitImpls::default(),
            call_effect_subs: FxHashMap::default(),
            modbind_let_mut: FxHashMap::default(),
            lazy_lock_inits: FxHashMap::default(),
            lazy_lock_in_progress: std::cell::RefCell::new(rustc_hash::FxHashSet::default()),
            provider_regions: std::cell::RefCell::new(Vec::new()),
            drop_nodes: FxHashMap::default(),
            drops_by_type: FxHashMap::default(),
            flagged_fields: FxHashMap::default(),
            flag_objects: FxHashMap::default(),
            fn_field_objects: FxHashMap::default(),
            fn_value_calls: FxHashMap::default(),
            apart_methods: apart_impl_methods(program),
            clause_slots: clause_slots(program),
            kept_stores: stores_beside_value_calls(program, &clause_slots(program)),
            spelled_call_charges: FxHashMap::default(),
            stored_fn_values: FxHashSet::default(),
            ufcs_traits: FxHashMap::default(),
            drop_calls: FxHashMap::default(),
            refinement_type_names,
            errors: Vec::new(),
        }
    }

    /// The active compile profile (the `[package].profile` selector, or a
    /// per-target override). Reads through the [`ProfileConfig`] carrier.
    pub(crate) fn profile(&self) -> CompileProfile {
        self.profile_config.profile
    }

    /// The `public_effects` policy the function at `offset` is held to: its
    /// own package's, in a program of several packages.
    pub(crate) fn public_policy_at(&self, offset: usize) -> PublicEffectsPolicy {
        self.profile_config
            .package_effects
            .iter()
            .find(|p| (p.start..p.end).contains(&offset))
            .map_or(self.public_effects_policy, |p| p.policy)
    }

    /// The root package's public functions when it infers their effects
    /// ([`EffectCheckResult::inferred_public`]).
    fn inferred_public(&self) -> Vec<String> {
        if self.public_effects_policy != PublicEffectsPolicy::Inferred {
            return Vec::new();
        }
        let other_package = |offset: usize| {
            self.profile_config
                .package_effects
                .iter()
                .any(|p| (p.start..p.end).contains(&offset))
        };
        let mut names: Vec<String> = self
            .function_visibility
            .iter()
            .filter(|(sym, is_pub)| **is_pub && **sym != self.syms.main)
            .filter(|(sym, _)| {
                self.function_spans
                    .get(sym)
                    .is_some_and(|span| !other_package(span.offset))
            })
            .map(|(sym, _)| self.interner.resolve(*sym).to_string())
            .collect();
        names.sort();
        names
    }

    /// Whether `sym` is a public function or method of a package that
    /// infers its public effects: one written in the program, not a
    /// trait's method, whose clause the setting leaves alone, and not the
    /// library's.
    pub(crate) fn public_is_inferred(&self, sym: Symbol) -> bool {
        if self.public_effects_policy == PublicEffectsPolicy::Declared
            && self.profile_config.package_effects.is_empty()
        {
            return false;
        }
        self.public_policy_of(sym) == PublicEffectsPolicy::Inferred
            && self
                .function_bodies
                .get(&sym)
                .or_else(|| self.method_bodies.get(&sym))
                .is_some_and(|f| matches!(f, FnHandle::Ast(_)) && !f.stdlib_origin)
    }

    /// [`Self::public_policy_at`] for the function or method `sym`.
    pub(crate) fn public_policy_of(&self, sym: Symbol) -> PublicEffectsPolicy {
        match self.function_spans.get(&sym) {
            Some(span) => self.public_policy_at(span.offset),
            None => self.public_effects_policy,
        }
    }

    /// Override the per-profile knob carrier wholesale — the `Pipeline` path,
    /// which threads the manifest's parsed `[profile]` knobs in. Builds on the
    /// builder pattern of the `with_*` methods below.
    pub fn with_profile_config(mut self, profile_config: ProfileConfig) -> Self {
        self.profile_config = profile_config;
        self
    }

    /// Attach typechecker-resolved `MethodCall` callee keys so the `MethodCall`
    /// arms of effect collection / `with E` unification / Fn-slot subtyping
    /// can resolve to the precise `Type.method` (mirroring the precision the
    /// `Call` arms already get from `extract_callee_name`).
    pub fn with_method_callee_types(mut self, types: FxHashMap<SpanKey, String>) -> Self {
        self.method_callee_types = types
            .into_iter()
            .map(|(k, v)| (k, self.interner.intern(&v)))
            .collect();
        self
    }

    /// Attach the typechecker's per-call-site type-parameter substitution
    /// table so E0404 diagnostics on compound polymorphic calls can render
    /// the callee's signature with type variables fully resolved (Round 10.3
    /// step 7). Without these, an effect-subtyping failure inside a
    /// `f[T, with E]` call shows the slot type with `T` literally — leaving
    /// the user to mentally substitute. With them, the diagnostic carries the
    /// monomorphized form (`Fn(i64) -> ()` instead of `Fn(T) -> ()`).
    pub fn with_call_type_subs(
        mut self,
        subs: FxHashMap<SpanKey, FxHashMap<String, String>>,
    ) -> Self {
        self.call_type_subs = subs;
        self
    }

    /// Attach the typechecker's `NodeId`-keyed call substitutions and the
    /// expressions typed by a type parameter, so a call through a bound is charged
    /// the effects of the instance it is made at (B-2026-10-15-21). Without
    /// them every such call is charged every impl of the method, which is
    /// sound but loose.
    pub fn with_bound_dispatch_tables(
        mut self,
        node_call_subs: FxHashMap<crate::ids::NodeId, FxHashMap<String, crate::typechecker::Type>>,
        typeparam_nodes: FxHashMap<crate::ids::NodeId, String>,
    ) -> Self {
        self.node_call_subs = node_call_subs;
        self.typeparam_nodes = typeparam_nodes;
        self
    }

    /// Attach what the typechecker found about operand types
    /// ([`crate::node_type_facts`]).
    pub fn with_node_type_facts(mut self, facts: NodeTypeFacts) -> Self {
        self.int_nodes = facts.ints;
        self.heap_nodes = facts.heap;
        self.clone_alloc_nodes = facts.clone_allocs;
        self.cloned_alloc_nodes = facts.cloned_allocs;
        self.clone_free_nodes = facts.clone_free;
        self.net_buffer_nodes = facts.net_buffers;
        self.pipe_buffer_nodes = facts.pipe_buffers;
        self.plain_nodes = facts.plain;
        self.raw_ptr_calls = facts.raw_ptr_calls;
        self.drop_nodes = facts.drops;
        self.drops_by_type = facts.drops_by_type;
        self.flagged_fields = facts.flagged_fields;
        self.flag_objects = facts.flag_objects;
        self.fn_field_objects = facts.fn_field_objects;
        self.ufcs_traits = facts.ufcs_calls;
        self.default_copy_spans = facts.default_copy_spans;
        self.copy_method_callees = facts
            .copy_method_callees
            .into_iter()
            .map(|(node, callee)| (node, self.interner.intern(&callee)))
            .collect();
        self.elem_impls = facts.elem_impls;
        self.elem_index = facts.elem_index;
        self.sig_types = facts.node_types;
        self.witness_types = facts.witness_types;
        self.operator_calls = facts
            .operator_calls
            .into_iter()
            .map(|(node, callee)| (node, self.interner.intern(&callee)))
            .collect();
        self
    }

    /// Attach the typechecker's operator-to-impl table, so an operator the
    /// lowering leaves in place is charged the program impl it calls
    /// (B-2026-10-29-51).
    pub fn with_user_operator_calls(mut self, calls: FxHashMap<SpanKey, String>) -> Self {
        self.user_operator_calls = calls
            .into_iter()
            .map(|(k, v)| (k, self.interner.intern(&v)))
            .collect();
        self
    }

    /// Install what the typechecker found about `dyn` values
    /// ([`crate::dyn_tables`]).
    pub fn with_dyn_tables(mut self, tables: DynTables) -> Self {
        self.dyn_coercions = tables.coercions;
        self.dyn_clauses = tables.clauses;
        self.dyn_unclaused = tables.unclaused;
        self
    }

    /// Resolve the callee key for a `MethodCall` expression. Returns
    /// `None` when the typechecker did not populate an entry (e.g. tests that
    /// skip typecheck, builtin/intrinsic dispatch handled outside `infer_method_call`).
    /// A `Trait.m(x)` call of a method the type has from more than one
    /// source is the named trait's impl (design.md §9 Effects of an
    /// ambiguous call, B-2026-11-19-14).
    ///
    /// In a trait default body two impls inherit, each impl's copy of the
    /// call has its own callee (`self.step()` is `Loud.step` in one and
    /// `Quiet.step` in the other) and the span table holds the last impl's:
    /// the call's own node is read there, and a call with no entry of its
    /// own is unresolved (B-2026-11-23-7).
    fn resolve_method_callee_key(&self, call: &Expr) -> Option<Symbol> {
        let at = SpanKey::from_span(&call.span);
        let key = if self.default_copy_spans.contains(&at) {
            self.copy_method_callees.get(&call.id).copied()?
        } else {
            self.method_callee_types.get(&at).copied()?
        };
        if let Some(tr) = self.ufcs_traits.get(&at) {
            let text = self.interner.resolve(key).to_string();
            if let Some((ty, method)) = text.rsplit_once('.') {
                let apart = self.impl_method_key(ty, method, Some(tr));
                if apart != key && self.method_bodies.contains_key(&apart) {
                    return Some(apart);
                }
            }
        }
        Some(key)
    }

    /// The key of an impl's method `type_name.method`: `Type.method`, or
    /// `Type.method#Trait` for a trait impl's method the type also has from
    /// another source ([`apart_impl_methods`]), as MIR keys it.
    pub(crate) fn impl_method_key(
        &self,
        type_name: &str,
        method: &str,
        trait_name: Option<&str>,
    ) -> Symbol {
        match trait_name {
            Some(t)
                if self
                    .apart_methods
                    .iter()
                    .any(|(t, m)| t == type_name && m == method) =>
            {
                self.interner
                    .dotted_str(type_name, &format!("{method}#{t}"))
            }
            _ => self.interner.dotted_str(type_name, method),
        }
    }

    pub fn check(mut self) -> EffectCheckResult {
        // Value-rooted channel resources (B-2026-08-21-32): collect every
        // channel-endpoint parameter name in the program up front, so
        // `canonical_resource_name` can tell a value-rooted resource from an
        // imported one. Walks the same three signature shapes the resolver
        // pushes its frame around, so the two phases admit the same set.
        for item in &self.program.items {
            match item {
                crate::ast::Item::Function(f) => {
                    self.channel_param_names
                        .extend(crate::ast::channel_endpoint_param_names(&f.params));
                }
                crate::ast::Item::TraitDef(t) => {
                    for it in &t.items {
                        if let crate::ast::TraitItem::Method(m) = it {
                            self.channel_param_names
                                .extend(crate::ast::channel_endpoint_param_names(&m.params));
                        }
                    }
                }
                crate::ast::Item::ImplBlock(i) => {
                    for it in &i.items {
                        if let crate::ast::ImplItem::Method(m) = it {
                            self.channel_param_names
                                .extend(crate::ast::channel_endpoint_param_names(&m.params));
                        }
                    }
                }
                _ => {}
            }
        }
        // Seed built-in diverging functions with their known effects.
        // todo() and unreachable() always panic — any function calling them inherits panics.
        let builtin_span = Span {
            line: 0,
            column: 0,
            offset: 0,
            length: 0,
        };
        let panics_effect = Effect {
            verb: EffectVerbKind::Panics,
            resource: String::new(),
        };
        // The `panics` atoms of design.md §12 (Effect lattice):
        // unwrap/expect/panic/assert/assert_eq/assert_ne/todo/unreachable,
        // indexing, integer `/` and `%`, and integer arithmetic that may
        // overflow or shift out of range in checked mode (B-2026-11-04-29).
        for builtin in [
            "todo",
            "unreachable",
            "panic",
            "assert",
            "assert_eq",
            "assert_ne",
            "__builtin_index",
            "__builtin_unwrap",
            "__builtin_expect",
            "__builtin_div_rem",
            INT_OVERFLOW_KEY,
            // `x as Refined` runtime predicate assertion — panics when the
            // value fails the refinement predicate (phase-9 step 3).
            "__builtin_refinement_assert",
            // An access to a `shared` value's flagged field (B-2026-11-19-21).
            BORROW_FLAG_KEY,
            "process.exit",
        ] {
            let mut set = EffectSet::new();
            set.add(panics_effect.clone(), EffectOrigin::Direct(builtin_span));
            self.inferred_effects
                .insert(self.interner.intern(builtin), set);
        }

        // `f.trunc_to_<intN>()` traps (panics) on NaN / out-of-range — the
        // trapping float→int conversion form (phase-8 § "Saturating float→int",
        // slice 2; design.md § Numeric Semantics > as-cast semantics). It
        // carries `panics` by spec, so callers inherit it. Every `trunc_to_<target>` method name is
        // routed to this single key in `effectchecker/inference.rs`.
        {
            let mut set = EffectSet::new();
            set.add(panics_effect.clone(), EffectOrigin::Direct(builtin_span));
            self.inferred_effects
                .insert(self.interner.intern("float.trunc_to_int"), set);
        }

        // Seed effects for stdlib heap-allocating constructors and methods.
        // These are builtins — no AST body to infer from — so we seed
        // inferred_effects directly. Callers accumulate these effects through
        // the normal call-graph propagation.
        let alloc_heap = Effect {
            verb: EffectVerbKind::Allocates,
            resource: "Heap".to_string(),
        };
        let suspends_effect = Effect {
            verb: EffectVerbKind::Suspends,
            resource: String::new(),
        };
        // Path-call constructors: `Type.new()` form.
        for stdlib_fn in [
            "Vec.new",
            "Vec.with_capacity",
            "Vec.from_slice",
            "Vec.push",
            "Vec.extend_from_slice",
            // In-place reordering + element-removal methods — seeded both
            // because `allocates(Heap)` is accurate for the reorder family
            // (the runtime sort paths allocate index/scratch buffers and
            // `karac_vec_reverse` a tmp element; over-approximate for
            // pop/remove, matching the VecDeque precedent below) and so
            // `method_effects_imply_receiver_mutation` treats them as
            // receiver-mutating. Without these, `v.sort()` co-grouped with a
            // sibling read of `v` showed no data dependency and the DEFAULT
            // auto-par build raced the sort's permute-back against the read
            // (non-deterministic duplicated/lost elements), while `v.pop()` /
            // `v.remove(i)` followed by `v.len()` read a stale pre-mutation
            // {ptr,len,cap} branch-capture copy 100% deterministically
            // (B-2026-07-02-8; same class as B-2026-06-20-16). The mutation
            // gate matches on the `.{method}` name suffix, so these
            // `Vec.`-qualified seeds also serialize `Map.remove` /
            // `Set.remove` / VecDeque `.pop()`.
            "Vec.sort",
            "Vec.sort_by",
            "Vec.sort_by_key",
            "Vec.reverse",
            "Vec.pop",
            "Vec.remove",
            // In-place mutators that carry NO resource-effect verb of their own
            // (`clear` frees the buffer + resets the header; `fill`/`swap`
            // overwrite/exchange elements; `swap_remove` pops via a
            // last-element swap) but DO mutate the receiver — so they must be
            // seeded here or `method_effects_imply_receiver_mutation` sees them
            // as read-only and the DEFAULT auto-par build races them. This is
            // the residual B-2026-07-02-8 flagged: `clear` co-grouped with a
            // sibling read of the same Vec (a second Vec in `main` gives the
            // auto-parallelizer an independent group to hoist the read into)
            // read a stale pre-clear {ptr,len,cap} branch-capture copy AND the
            // scope-exit cleanup then freed the already-freed buffer — a
            // DOUBLE-FREE at -O2 (B-2026-07-14-17). `allocates(Heap)` is a
            // conservative non-pure MUTATION marker here (not a literal alloc
            // claim), matching the over-approximate pop/remove seeds above. The
            // `.clear` suffix match also serializes `Map.clear` / `Set.clear`.
            "Vec.clear",
            "Vec.truncate",
            // B-2026-08-25-20 — the reserve family reallocates the buffer, so
            // it moves `data` and rewrites `cap`. That is exactly the
            // stale-branch-capture hazard the `Vec.clear` note above describes,
            // and it is WORSE here: a co-grouped sibling read would hold a
            // {ptr,len,cap} copy whose `ptr` the realloc has already freed.
            // Seeding both names is what makes the auto-parallelizer serialize
            // them (`method_effects_imply_receiver_mutation`).
            "Vec.reserve",
            "Vec.reserve_exact",
            // `resize` rewrites `len` (and reallocates when it grows);
            // `append` rewrites `len`, may reallocate, and FREES the source's
            // buffer. Both are exactly the standing B-2026-07-14-17 rule: an
            // unseeded in-place mutator reads as read-only to
            // `method_effects_imply_receiver_mutation`, and the auto-par gate
            // then races it against a sibling read of the same binding. Landing
            // these two WITHOUT the seed was measured, not theorized — an
            // `a.append(b)` later in the body made an EARLIER `v[4]` read on an
            // unrelated Vec panic with `vec index out of bounds` at -O2,
            // because the analyzer had co-grouped the statements around a stale
            // branch-capture header.
            "Vec.resize",
            "Vec.append",
            "Vec.fill",
            "Vec.swap",
            "Vec.swap_remove",
            // `Option.take()` / `Option.get_or_insert(v)` (B-2026-07-14-6) —
            // both write back into the receiver's place (`take` nulls it,
            // `get_or_insert` fills a `None`). Same conservative non-pure
            // mutation-marker seed as the in-place Vec mutators above (the
            // B-2026-07-14-17 standing rule: every builtin in-place mutator
            // must be seeded or the auto-par gate silently races it).
            "Option.take",
            "Option.get_or_insert",
            // `replace` writes its receiver the same way (B-2026-11-07-16).
            "Option.replace",
            // `VecDeque[T]`'s mutating method surface — seeded as
            // `allocates(Heap)` so the auto-parallelizer's
            // `method_effects_imply_receiver_mutation` lookup
            // (`src/concurrency.rs`) treats them as receiver-mutating.
            // Without these, a `q.push_back(x)` co-grouped with a sibling
            // `q.len()` reads would race on the per-branch captured copy
            // of `q`'s `{ptr, len, cap}` struct, dropping the update on
            // join. `push_back` itself can also realloc (matching
            // `Vec.push`), so the allocates verb is the accurate seed.
            "VecDeque.new",
            "VecDeque.push_back",
            "VecDeque.push_front",
            "VecDeque.pop_back",
            "VecDeque.pop_front",
            "String.new",
            "String.push_str",
            // B-2026-08-26-22 — a reallocating hint still MOVES the buffer, so
            // a co-grouped sibling read would hold a freed `ptr`. Same standing
            // rule (B-2026-07-14-17) that `Vec.reserve` is seeded under.
            "String.reserve",
            // B-2026-08-26-22 — a rehash moves every entry, so a co-grouped
            // sibling read of the same map would be reading a freed table.
            "Map.reserve",
            "Set.reserve",
            "Map.new",
            "Map.with_capacity",
            "Map.insert",
            "Map.try_insert",
            "Map.entry",
            "Map.clone",
            "Map.from_iter",
            "Map.extend",
            "Map.merge",
            "Map.keys",
            "Map.values",
            "Map.entries",
            "SortedSet.new",
            "SortedSet.insert",
            "SortedMap.new",
            "SortedMap.insert",
            "SortedMap.clone",
            "SortedMap.merge",
            "SortedMap.keys",
            "SortedMap.values",
            "SortedMap.entries",
            "SortedMap.range",
            "Set.new",
            "Set.with_capacity",
            "Set.insert",
            "Set.clone",
            "Set.from_iter",
            "Set.union",
            "Set.intersection",
            "Set.difference",
            // `Arena[T]` bulk-allocation primitive (v70 graduation):
            // `new` allocates the backing vec, `push` bump-allocates an
            // element (and can realloc the vec), so both carry the
            // `allocates(Heap)` substrate effect — matching the
            // `Vec.new` / `Vec.push` seeds above.
            "Arena.new",
            "Arena.push",
            // `Interner` dedup string-handle primitive (v70 graduation):
            // `new` allocates the (Vec, HashMap) pair; `intern` allocates
            // on a fresh mint (and grows the dedup index). Conservatively
            // seeded `allocates(Heap)` — the checker can't tell a dedup
            // hit (pure) from a fresh mint statically; over-approximation
            // is acceptable, false negatives are not.
            "Interner.new",
            "Interner.intern",
            "Channel.new",
            "Sender.send",
            // B-2026-08-22-21 — `try_send` allocates the same queue blob
            // `send` does when it succeeds, and design.md:6084 declares it
            // `allocates(Heap)` alongside `sends(tx)`. Seeded unconditionally:
            // the checker cannot tell a landed send from a rejected one
            // statically, and over-approximating is the sound direction.
            "Sender.try_send",
            "Iterator.chunk_by",
            "Iterator.chunks",
            "Iterator.windows",
            // Fallible-allocation companions (phase-8-stdlib-floor item 2)
            // carry the same `allocates(Heap)` effect as their panicking
            // counterparts. The static constructor forms are keyed by their
            // fully-qualified `Type.try_<base>` name (reached through the
            // `Call` branch's `{seg0}.{seg1}` lookup); the instance forms route
            // to `TRY_ALLOC_EFFECT_KEY` from the `MethodCall` walker below.
            "Vec.try_with_capacity",
            "VecDeque.try_with_capacity",
            "String.try_with_capacity",
            "Vec.try_from_slice",
            // B-2026-08-26-27 — the constructor companion needs the same seed
            // its instance siblings got in B-2026-08-26-26, and for the same
            // reason: unseeded, the auto-parallelizer hoists a `?`-consumed
            // call into a worker function, where the early return's
            // `ret {i64, i64}` fails module verification. Measured the moment
            // `try_from_iter` landed — its ASAN fixture failed with exactly
            // that message before this line existed.
            "Vec.try_from_iter",
            // B-2026-08-26-26 — the MUTATING instance companions need their
            // FULLY-QUALIFIED names here, not just the shared
            // `TRY_ALLOC_EFFECT_KEY` below.
            //
            // `method_effects_imply_receiver_mutation` (concurrency/reads.rs)
            // matches a seed key by `key == method || key.ends_with(".<method>")`.
            // `__builtin_try_alloc` ends with neither, so every `try_*` instance
            // call read as NON-mutating to the auto-parallelizer even though the
            // shared key gave it an `allocates(Heap)` effect for the effect
            // checker's own purposes. The analyzer then hoisted a `v.try_push(x)?`
            // into a parallel worker function — and a worker returns void, so the
            // `?` early-return's `ret {i64, i64}` failed module verification:
            // `karac build` died on a program `--interp` runs correctly.
            //
            // Measured on clean HEAD before this fix, so it predates the
            // `try_resize`/`try_append` arms that surfaced it: two `v.try_push(1)?`
            // calls plus ONE unrelated second `Vec` binding is the whole repro —
            // the second binding is what gives the analyzer an independent group
            // to hoist.
            //
            // Suffix matching makes these name-based rather than type-based, so
            // one key per METHOD NAME covers every receiver type (`Vec.try_insert`
            // also answers for `Map`/`Set`/`SortedSet`). `try_clone` is
            // deliberately absent: it allocates but does not mutate its receiver,
            // and seeding it would over-serialize every clone for nothing.
            "Vec.try_push",
            "Vec.try_insert",
            "Vec.try_extend",
            "Vec.try_extend_from_slice",
            "Vec.try_reserve",
            "Vec.try_reserve_exact",
            "Vec.try_resize",
            "Vec.try_append",
            "Map.try_reserve",
            "String.try_push_str",
            "VecDeque.try_push_back",
            "VecDeque.try_push_front",
            crate::fallible_alloc::TRY_ALLOC_EFFECT_KEY,
            // B-2026-11-04-28: what `#[no_effect(allocates(Heap))]` must see
            // (design.md §12 Default-permitted effects): a filled `Vec`, a
            // `String + Str` concatenation, and the constructs with no call
            // to charge (`HEAP_ALLOC_KEY`).
            "Vec.filled",
            "String.add",
            HEAP_ALLOC_KEY,
        ] {
            let mut set = EffectSet::new();
            set.add(alloc_heap.clone(), EffectOrigin::Direct(builtin_span));
            self.inferred_effects
                .insert(self.interner.intern(stdlib_fn), set);
        }

        // B-2026-08-22-20 — the CHANNEL COMMUNICATION effects. design.md:6070
        // declares `send` with `sends(tx)` and the `recv` family with
        // `receives(rx)`, but the compiler seeded `Sender.send` with
        // `allocates(Heap)` only and `Receiver.recv` with `suspends` only. The
        // single `sends`/`receives` construction anywhere in the compiler was
        // the `sends(Network)` block below, so a real `tx.send(v)` produced no
        // channel effect at all and the whole channel surface was invisible to
        // conflict analysis, `karac explain` and `query effects` — exactly the
        // hole that block's comment describes for the network surface and
        // fixes there, never fixed for channels.
        //
        // RESOURCE IS THE COLLAPSED `Channel`, not the per-value identity the
        // spec writes, and deliberately so: a user-declared `with sends(tx)`
        // ALREADY canonicalizes to `sends(Channel)` today (verified via
        // `query effects`), so seeding the same name makes the builtin call
        // and the hand-declared wrapper agree instead of inventing a second
        // spelling. Per-value identity is B-2026-08-21-52 and lands for both
        // at once; the collapse is the SOUND direction meanwhile, since one
        // shared resource makes two channel-touching tasks always conflict —
        // over-reporting, never under-reporting.
        //
        // MERGED into the existing entries rather than inserted over them: the
        // seed above already owns `send`, and `insert` would drop
        // `send`'s `allocates(Heap)` on the floor.
        //
        // `try_send` / `recv_blocking` are spec'd at :6070 but do not exist as
        // methods yet ("no method 'try_send' on type 'Sender'"), so they are
        // not seeded — a missing method is a different gap from a missing
        // effect, and seeding a name nothing resolves to would be inert.
        {
            let sends_channel = Effect {
                verb: EffectVerbKind::Sends,
                resource: "Channel".to_string(),
            };
            let receives_channel = Effect {
                verb: EffectVerbKind::Receives,
                resource: "Channel".to_string(),
            };
            for (fn_name, effect) in [
                ("Sender.send", &sends_channel),
                ("Sender.try_send", &sends_channel),
                ("Receiver.recv", &receives_channel),
                // A receiver iterator's `next` is a `recv`; its library body
                // is not checked (B-2026-12-02-226).
                ("ReceiverIter.next", &receives_channel),
                // Asking whether every sender is gone observes the channel and
                // waits for nothing (review-thread ruling 2026-12-02,
                // B-2026-12-03-2). Seeded rather than written as a clause:
                // a library clause naming `Channel` resolves to a program's
                // own trait `Channel` when it declares one.
                ("Receiver.__closed", &receives_channel),
                ("Receiver.recv_blocking", &receives_channel),
                ("Receiver.try_recv", &receives_channel),
            ] {
                let key = self.interner.intern(fn_name);
                let set = self.inferred_effects.entry(key).or_default();
                set.add(effect.clone(), EffectOrigin::Direct(builtin_span));
                // On the channel the receiver is an end of: a caller's own
                // channel is not among its effects (design.md § Value-rooted
                // resources).
                self.inferred_value_roots
                    .entry(key)
                    .or_default()
                    .insert(effect.clone(), vec![0]);
            }
            // B-2026-08-22-21 — `recv_blocking` additionally carries `blocks`.
            // `recv` gets `suspends` below (core-semantics §11.8,
            // B-2026-11-27-10).
            {
                let blocks_effect = Effect {
                    verb: EffectVerbKind::Blocks,
                    resource: String::new(),
                };
                let key = self.interner.intern("Receiver.recv_blocking");
                let set = self.inferred_effects.entry(key).or_default();
                set.add(blocks_effect, EffectOrigin::Direct(builtin_span));
            }
        }
        // `std.time::sleep_ms(ms)` suspends — the leaf timer-park primitive
        // (auto-par divergence slice A2a-2.2). Like the network surface
        // above, the baked-stdlib `with suspends` clause in
        // `runtime/stdlib/time.kara` is documentation; this seed is the
        // propagation mechanism that surfaces `suspends` to callers'
        // inferred sets (so the auto-par conflict model and `query
        // concurrency` both see it). Free-function key — the bare name.
        {
            let mut set = EffectSet::new();
            set.add(suspends_effect.clone(), EffectOrigin::Direct(builtin_span));
            self.inferred_effects
                .insert(self.interner.intern("sleep_ms"), set.clone());
            self.inferred_effects
                .insert(self.interner.intern("__sleep_ns"), set);
        }
        // `volatile_read` / `volatile_write` MMIO intrinsics — like the
        // `sleep_ms` seed above, the baked `with reads(Hardware)` /
        // `with writes(Hardware)` clauses in `runtime/stdlib/intrinsics.kara`
        // are documentation; these seeds are the propagation mechanism that
        // surfaces the `Hardware` effect to callers' inferred sets. So a
        // function touching a device register must declare it, and the
        // conflict model serializes concurrent MMIO (`writes(Hardware)`
        // conflicts with any other read/write of `Hardware`). Free-function
        // keys — the bare names.
        {
            let mut set = EffectSet::new();
            set.add(
                Effect {
                    verb: EffectVerbKind::Reads,
                    resource: "Hardware".to_string(),
                },
                EffectOrigin::Direct(builtin_span),
            );
            self.inferred_effects
                .insert(self.interner.intern("volatile_read"), set);
        }
        {
            let mut set = EffectSet::new();
            set.add(
                Effect {
                    verb: EffectVerbKind::Writes,
                    resource: "Hardware".to_string(),
                },
                EffectOrigin::Direct(builtin_span),
            );
            self.inferred_effects
                .insert(self.interner.intern("volatile_write"), set);
        }
        // `critical_section.acquire()` — disabling interrupts mutates hardware
        // interrupt-enable state, so it performs `writes(Hardware)` (design.md
        // § Critical sections). Like the `volatile_*` seeds above, this is the
        // propagation mechanism that surfaces the effect to callers' inferred
        // sets (the baked `with writes(Hardware)` note in
        // `critical_section.kara` is documentation). Keyed by the dotted
        // namespace form the `MethodCall` walker emits (inference.rs), so a
        // public fn opening a critical section must declare `writes(Hardware)`
        // and two such fns conflict under auto-concurrency analysis.
        {
            let mut set = EffectSet::new();
            set.add(
                Effect {
                    verb: EffectVerbKind::Writes,
                    resource: "Hardware".to_string(),
                },
                EffectOrigin::Direct(builtin_span),
            );
            self.inferred_effects
                .insert(self.interner.intern("critical_section.acquire"), set);
        }
        // Network surface (`std.http` + `std.tcp` + `std.tls` + WebSocket):
        // every method that performs network I/O carries sends(Network) +
        // receives(Network). Seeding the qualified key is the only path that
        // propagates these effects to callers' inferred sets — baked-stdlib
        // `with` clauses (declared on `Server.serve` / `TlsStream.read` /
        // `WebSocket.recv_text` / etc.) are NOT consumed for propagation
        // (mirrors the File.* hand-seeding rationale below), so those
        // declarations in `runtime/stdlib/{http,tcp,tls,ws}.kara` are
        // documentation, not the propagation mechanism. Instance methods
        // (`Client.get` / `TlsStream.read` / `WebSocket.send_text` / …) reach
        // this seed through the typechecker's precise `method_callee_types`
        // resolution in `collect_calls_in_expr`'s `MethodCall` arm; the
        // static calls (`Server.*`, `TcpStream.connect`, `WebSocket.accept` /
        // `accept_tls`) resolve by qualified path directly (like `File.open`).
        // Without these, the whole network surface is invisible to
        // network-effect conflict analysis, `karac explain` / `query effects`,
        // and the effect-routed task-parking transform (phase-6 line 17),
        // which keys off `sends(Network)`/`receives(Network)`. The seed list
        // is the set of methods that declare `with sends(Network)
        // receives(Network)` in stdlib (bind/from_fd are local — no network
        // round-trip — and are intentionally excluded).
        {
            let sends_network = Effect {
                verb: EffectVerbKind::Sends,
                resource: "Network".to_string(),
            };
            let receives_network = Effect {
                verb: EffectVerbKind::Receives,
                resource: "Network".to_string(),
            };
            // io.md § Effects: a read is a receive and a write is a send
            // (`conn.read(mut buf)` has `receives(conn)`); opening a
            // connection, a request and a server do both (B-2026-11-25-35:
            // every entry here carried both until then).
            #[derive(Clone, Copy)]
            enum Dir {
                Both,
                Receives,
                Sends,
            }
            for (fn_name, dir) in [
                // std.http client + server
                ("Client.get", Dir::Both),
                ("Client.post", Dir::Both),
                ("RequestBuilder.send", Dir::Both),
                ("Server.serve", Dir::Both),
                ("Server.serve_tls", Dir::Both),
                ("Server.serve_static", Dir::Both),
                // std.tcp
                ("TcpListener.accept", Dir::Receives),
                ("TcpStream.connect", Dir::Both),
                ("TcpStream.read", Dir::Receives),
                ("TcpStream.write", Dir::Sends),
                ("TcpStream.write_all", Dir::Sends),
                ("TcpStream.read_to_end", Dir::Receives),
                // std.tls
                ("TlsListener.accept", Dir::Receives),
                ("TlsStream.read", Dir::Receives),
                ("TlsStream.write", Dir::Sends),
                ("TlsStream.write_all", Dir::Sends),
                ("TlsStream.read_to_end", Dir::Receives),
                // A buffer over a connection (B-2026-11-10-14): the
                // `MethodCall` arm keys a call on one this way.
                ("BufReader[TcpStream].read_line", Dir::Receives),
                ("BufReader[TcpStream].read_to_string", Dir::Receives),
                ("BufReader[TcpStream].read", Dir::Receives),
                ("BufReader[TcpStream].read_exact", Dir::Receives),
                ("BufReader[TcpStream].lines", Dir::Receives),
                ("BufReader[TcpStream].fill_buf", Dir::Receives),
                ("BufWriter[TcpStream].write", Dir::Sends),
                ("BufWriter[TcpStream].write_all", Dir::Sends),
                ("BufWriter[TcpStream].flush", Dir::Sends),
                // WebSocket: the handshake answers the request and a
                // receive answers pings, so both send too (io.md: `recv` has
                // `receives(self) sends(self)`).
                ("WebSocket.accept", Dir::Both),
                ("WebSocket.accept_tls", Dir::Both),
                ("WebSocket.recv_text", Dir::Both),
                ("WebSocket.send_text", Dir::Sends),
                ("WebSocket.recv_binary", Dir::Both),
                ("WebSocket.send_binary", Dir::Sends),
                ("WebSocket.send_text_masked", Dir::Sends),
                ("WebSocket.send_binary_masked", Dir::Sends),
            ] {
                let mut set = EffectSet::new();
                if matches!(dir, Dir::Both | Dir::Sends) {
                    set.add(sends_network.clone(), EffectOrigin::Direct(builtin_span));
                }
                if matches!(dir, Dir::Both | Dir::Receives) {
                    set.add(receives_network.clone(), EffectOrigin::Direct(builtin_span));
                }
                self.inferred_effects
                    .insert(self.interner.intern(fn_name), set);
            }
        }

        // `Env.set(name, value)` / `env.set(name, value)`: writes(Env). The
        // POSIX `setenv` shape mutates the process environment block, so a
        // public caller must declare `writes(Env)` to forward the effect.
        // Both the capitalized (baked-stdlib `impl Env { fn set }`) and
        // lowercase (`env.functions.insert("env.set", …)`) keys are seeded
        // so either dispatch path picks up the effect.
        {
            let writes_env = Effect {
                verb: EffectVerbKind::Writes,
                resource: "Env".to_string(),
            };
            for fn_name in ["Env.set", "env.set"] {
                let mut set = EffectSet::new();
                set.add(writes_env.clone(), EffectOrigin::Direct(builtin_span));
                self.inferred_effects
                    .insert(self.interner.intern(fn_name), set);
            }
        }

        // Phase 8 `File` handle slice F1: stateful file I/O methods.
        // `File.open` / `File.read` carry `reads(FileSystem)`; `File.create`
        // / `File.append` / `File.write` / `File.flush` carry
        // `writes(FileSystem)`. The baked stdlib `with reads(FileSystem)`
        // / `with writes(FileSystem)` clauses on `impl File { ... }` in
        // `runtime/stdlib/io.kara` would naturally propagate through
        // `collect_declared_effects`, but the path-keyed lookup that the
        // effect-inference walker performs for free-function and instance-
        // method calls reads from `inferred_effects` (the post-inference
        // table); without an explicit seed here, the walker sees the
        // method call as a no-effect builtin. Mirror of the Env.set / Map
        // / Channel hand-seeding patterns above.
        {
            let reads_fs = Effect {
                verb: EffectVerbKind::Reads,
                resource: "FileSystem".to_string(),
            };
            let writes_fs = Effect {
                verb: EffectVerbKind::Writes,
                resource: "FileSystem".to_string(),
            };
            for fn_name in ["File.open", "File.read"] {
                let mut set = EffectSet::new();
                set.add(reads_fs.clone(), EffectOrigin::Direct(builtin_span));
                self.inferred_effects
                    .insert(self.interner.intern(fn_name), set);
            }
            for fn_name in [
                "File.create",
                "File.append",
                "File.write",
                "File.flush",
                "File.sync_all",
                "File.sync_data",
                "File.set_len",
            ] {
                let mut set = EffectSet::new();
                set.add(writes_fs.clone(), EffectOrigin::Direct(builtin_span));
                self.inferred_effects
                    .insert(self.interner.intern(fn_name), set);
            }
            // `OpenOptions.open` reads or writes as its run-time options
            // say, so it has both (B-2026-10-15-28).
            let mut set = EffectSet::new();
            set.add(reads_fs.clone(), EffectOrigin::Direct(builtin_span));
            set.add(writes_fs.clone(), EffectOrigin::Direct(builtin_span));
            self.inferred_effects
                .insert(self.interner.intern("OpenOptions.open"), set);
            // Phase 8 `BufReader[R]` slice: the buffered read methods carry
            // `reads(FileSystem)` (the v1 concrete binding for `R = File`).
            // Constructors `BufReader.new` / `.with_capacity` wrap an
            // already-open handle and perform no observable read, so they
            // seed no effect. Same bridge-the-`with`-clause-into-inference
            // rationale as the `File.*` block above.
            for fn_name in [
                "BufReader.read_line",
                "BufReader.read_to_string",
                "BufReader.read",
                // `lines()` carries `reads(FileSystem)` too: the per-line
                // reads happen during iteration (no method-call site of their
                // own), so the effect is attributed at the `lines()` call.
                "BufReader.lines",
                // `fill_buf()` refills the internal buffer from the underlying
                // reader, so it reads. (`consume()` only advances the buffer
                // cursor — no I/O — and is intentionally absent here.)
                "BufReader.fill_buf",
            ] {
                let mut set = EffectSet::new();
                set.add(reads_fs.clone(), EffectOrigin::Direct(builtin_span));
                self.inferred_effects
                    .insert(self.interner.intern(fn_name), set);
            }
            // Phase 8 `BufWriter[W]` slice (Write-side peer of `BufReader`):
            // the buffered write methods carry `writes(FileSystem)` (the v1
            // concrete binding for `W = File`). Constructors `BufWriter.new`
            // / `.with_capacity` wrap an already-open handle and perform no
            // observable write, so they seed no effect. Same
            // bridge-the-`with`-clause-into-inference rationale as the
            // `File.*` / `BufReader.*` blocks above.
            for fn_name in ["BufWriter.write", "BufWriter.write_all", "BufWriter.flush"] {
                let mut set = EffectSet::new();
                set.add(writes_fs.clone(), EffectOrigin::Direct(builtin_span));
                self.inferred_effects
                    .insert(self.interner.intern(fn_name), set);
            }
            // Phase 11 DataFrame CSV leg: `df.write_csv(path)` writes the
            // serialized table to disk — `writes(FileSystem)`; the
            // `DataFrame.read_csv(path)` inverse parses a file —
            // `reads(FileSystem)`. Same bridge-the-`with`-clause-into-
            // inference seeding as `File.*` / `BufWriter.*` above (the
            // declared clauses on the `#[compiler_builtin]` stubs in
            // dataframe.kara don't reach the walker's path-keyed lookup on
            // their own).
            {
                let mut set = EffectSet::new();
                set.add(writes_fs.clone(), EffectOrigin::Direct(builtin_span));
                self.inferred_effects
                    .insert(self.interner.intern("DataFrame.write_csv"), set);
                let mut rset = EffectSet::new();
                rset.add(reads_fs.clone(), EffectOrigin::Direct(builtin_span));
                self.inferred_effects
                    .insert(self.interner.intern("DataFrame.read_csv"), rset);
            }
            // Phase 8 `Stdin.lines()` slice: the stdin line iterator carries
            // `writes(Stdin), blocks` (core-semantics §14.10: a read advances
            // the stream; design.md § "Source effects flow through
            // adaptors"). Like `BufReader.lines`, the per-line reads happen
            // during for-loop iteration (no call site of their own), so the
            // effect must be attributed statically at the `lines()` call rather
            // than left to runtime tracking — otherwise a function iterating
            // `stdin.lines()` would not infer `writes(Stdin)`. `blocks` because a
            // stdin read parks the OS thread until input (or EOF) arrives.
            {
                let mut set = EffectSet::new();
                set.add(
                    Effect {
                        verb: EffectVerbKind::Writes,
                        resource: "Stdin".to_string(),
                    },
                    EffectOrigin::Direct(builtin_span),
                );
                set.add(
                    Effect {
                        verb: EffectVerbKind::Blocks,
                        resource: String::new(),
                    },
                    EffectOrigin::Direct(builtin_span),
                );
                self.inferred_effects
                    .insert(self.interner.intern("Stdin.lines"), set);
            }
        }

        // Built-in primitive resource effects (B-2026-08-23-8). design.md
        // § Built-in Primitive Resources defines these as the primitives every
        // user-defined resource is built on, and § Nondeterminism as an
        // Explicit Resource makes propagation a language-level commitment:
        // "There is no unmarked path by which nondeterminism can enter a
        // function body." Until this seed existed, stdout / stdin / stderr /
        // env-reads / clock / random / the free `fs` functions contributed
        // NOTHING to any effect set, so a `pub fn` that did I/O needed no
        // declaration while the identical shape over a user-defined resource
        // was correctly refused.
        //
        // Seeded here for the same reason `File.*` and `Env.set` are: the
        // baked-stdlib `with` clauses on these `#[compiler_builtin]` stubs are
        // NOT consumed for propagation — the walker's path-keyed lookup reads
        // `inferred_effects` — so those clauses are documentation and this is
        // the mechanism.
        //
        // Both key forms are seeded per builtin: the BARE free-function name
        // (`println`, reached through `extract_callee_name` exactly as `panic`
        // / `todo` are) and the QUALIFIED resource method (`Stdout.println`,
        // reached from `Stdout.println(..)` directly and from the lowercase
        // `stdout.println(..)` alias via the ambient map in `inference.rs`).
        {
            let mut seed = |name: &str, effects: &[Effect]| {
                let mut set = EffectSet::new();
                for e in effects {
                    set.add(e.clone(), EffectOrigin::Direct(builtin_span));
                }
                self.inferred_effects
                    .insert(self.interner.intern(name), set);
            };
            let w = |r: &str| Effect {
                verb: EffectVerbKind::Writes,
                resource: r.to_string(),
            };
            let r = |res: &str| Effect {
                verb: EffectVerbKind::Reads,
                resource: res.to_string(),
            };
            let blocks = Effect {
                verb: EffectVerbKind::Blocks,
                resource: String::new(),
            };

            // Console. `flush` writes too — it is the syscall that actually
            // drains the buffer.
            for name in [
                "println",
                "print",
                "Stdout.println",
                "Stdout.print",
                "Stdout.flush",
            ] {
                seed(name, &[w("Stdout")]);
            }
            for name in [
                "eprint",
                "eprintln",
                "Stderr.println",
                "Stderr.print",
                "Stderr.flush",
            ] {
                seed(name, &[w("Stderr")]);
            }

            // Stdin. A read advances the stream, so it writes, as a draw
            // writes `RandomSource` (core-semantics §14.10). `blocks` for
            // the same reason `Stdin.lines` carries it: the read parks the
            // OS thread until input or EOF arrives.
            for name in ["Stdin.read_line", "Stdin.read_to_string"] {
                seed(name, &[w("Stdin"), blocks.clone()]);
            }

            // Env reads. `Env.set` is seeded `writes(Env)` above; these are the
            // read half design.md § Nondeterminism names explicitly ("`env.args()`
            // and `env.var()` are `reads(Env)`"), including the § Entry Point
            // claim that `env.args()` propagates into `main()` automatically.
            for name in ["Env.args", "Env.var", "Env.temp_dir"] {
                seed(name, &[r("Env")]);
            }

            // The other two blessed nondeterminism resources. A draw advances
            // the source, so it writes (core-semantics §14.7), as the MIR
            // effect pass charges it (B-2026-10-21-21).
            // All three clock reads: `monotonic_ns` and `wall_ns` were
            // charged nothing (B-2026-12-02-225).
            for name in ["Clock.now", "Clock.monotonic_ns", "Clock.wall_ns"] {
                seed(name, &[r("Clock")]);
            }
            seed("RandomSource.next_u64", &[w("RandomSource")]);

            // Free `fs` functions. The stateful `File.*` / `BufReader.*` /
            // `BufWriter.*` handles are already seeded above; these are the
            // one-shot module-level forms, which were not.
            for name in ["FileSystem.read_to_string", "FileSystem.read_lines"] {
                seed(name, &[r("FileSystem")]);
            }
            seed("FileSystem.write", &[w("FileSystem")]);
            // The rest of the `fs` surface (library/io.md § Files). Their baked
            // `with` clauses are documentation like the ones above, so until
            // they were seeded a `pub fn` calling `fs.exists(p)` needed no
            // declaration at all (B-2026-10-21-62).
            for name in [
                "FileSystem.exists",
                "FileSystem.metadata",
                "FileSystem.read_dir",
                "FileSystem.read_bytes",
                "FileSystem.read_link",
                "FileSystem.symlink_metadata",
                "File.seek",
                "File.metadata",
            ] {
                seed(name, &[r("FileSystem")]);
            }
            for name in [
                "FileSystem.create_dir",
                "FileSystem.create_dir_all",
                "FileSystem.remove_file",
                "FileSystem.remove_dir",
                "FileSystem.remove_dir_all",
                "FileSystem.rename",
                "FileSystem.write_bytes",
                "FileSystem.symlink",
                "FileSystem.set_permissions",
                "FileSystem.set_modified",
            ] {
                seed(name, &[w("FileSystem")]);
            }
            seed("FileSystem.copy", &[r("FileSystem"), w("FileSystem")]);
        }

        // The I/O natives that return a new `String` or `Vec`, or grow the
        // one they are given, allocate, so they carry `allocates(Heap)` beside
        // their resource effects: without it `#[no_effect(allocates(Heap))]`
        // accepted a function that reads a file (B-2026-11-25-33). design.md § Default-permitted
        // effects: `allocates(Heap)` is inferred and shown, never required.
        {
            let alloc_heap = Effect {
                verb: EffectVerbKind::Allocates,
                resource: "Heap".to_string(),
            };
            for name in [
                "Stdin.read_line",
                "Stdin.read_to_string",
                "Env.args",
                "Env.var",
                "Env.temp_dir",
                "FileSystem.read_to_string",
                "FileSystem.read_lines",
                "FileSystem.read_dir",
                "FileSystem.read_bytes",
                "FileSystem.read_link",
                "Stdin.lines",
                "BufReader.read_line",
                "BufReader.read_to_string",
                "BufReader.lines",
                "BufReader[TcpStream].read_line",
                "BufReader[TcpStream].read_to_string",
                "BufReader[TcpStream].lines",
                "TcpStream.read_to_end",
                "TlsStream.read_to_end",
                "WebSocket.recv_text",
                "WebSocket.recv_binary",
                "Client.get",
                "Client.post",
                "RequestBuilder.send",
            ] {
                let key = self.interner.intern(name);
                if let Some(set) = self.inferred_effects.get_mut(&key) {
                    set.add(alloc_heap.clone(), EffectOrigin::Direct(builtin_span));
                }
            }
        }

        // The wait effect of every operation that may wait (B-2026-10-21-62,
        // B-2026-10-21-70, B-2026-11-27-10). core-semantics §11.8: a call
        // that waits on a channel (`send`, `recv`), a join, a held `Mutex`
        // or a socket (`accept`, `connect`, `read`, `write`, UDP `send` and
        // `recv`, the HTTP client's request) suspends its task and carries
        // `suspends`; every other waiting call (file I/O, an `extern` call,
        // a process wait) blocks its worker and carries `blocks`. Unlike
        // `allocates(Heap)` and `panics`, neither is default-permitted, so a
        // `pub fn` that reads a file or a socket says so; a declared `blocks`
        // admits `suspends` (`declared_admits`), so declaring `blocks` still
        // covers a socket wait. The verb is added to every seed above that
        // carries a `FileSystem` (`blocks`) or `Network` (`suspends`) effect
        // rather than listed again; the seeds without one (constructors,
        // `BufReader.new`) touch nothing. `try_send` and `try_recv` never
        // wait and get neither. `TaskGroup.spawn` waits for a slot under the
        // group's limit, which frees only when a sibling task finishes, so
        // that wait suspends too; binding a listener, `shutdown_write` and a
        // UDP `connect` wait on no peer and carry neither (review rulings,
        // B-2026-11-27-72).
        {
            let blocks = Effect {
                verb: EffectVerbKind::Blocks,
                resource: String::new(),
            };
            let resource_seeds = |inferred: &FxHashMap<Symbol, EffectSet>, resource: &str| {
                inferred
                    .iter()
                    .filter(|(_, set)| {
                        set.effects.iter().any(|t| {
                            matches!(
                                t.effect.verb,
                                EffectVerbKind::Reads
                                    | EffectVerbKind::Writes
                                    | EffectVerbKind::Sends
                                    | EffectVerbKind::Receives
                            ) && t.effect.resource == resource
                        })
                    })
                    .map(|(k, _)| *k)
                    .collect::<Vec<Symbol>>()
            };
            let blocking = resource_seeds(&self.inferred_effects, "FileSystem");
            let mut suspending = resource_seeds(&self.inferred_effects, "Network");
            for name in [
                "Sender.send",
                "Receiver.recv",
                "ReceiverIter.next",
                "TaskHandle.join",
                "TaskGroup.spawn",
                "IsolatingGroup.spawn",
            ] {
                suspending.push(self.interner.intern(name));
            }
            for key in blocking {
                let set = self.inferred_effects.entry(key).or_default();
                set.add(blocks.clone(), EffectOrigin::Direct(builtin_span));
            }
            for key in suspending {
                let set = self.inferred_effects.entry(key).or_default();
                set.add(suspends_effect.clone(), EffectOrigin::Direct(builtin_span));
            }
            // A buffer over a child's pipe has the pipe's effects: it
            // receives from or sends on the pipe, rooted at the buffer as the
            // pipe's own are at the pipe (`receives(self)` in process.kara),
            // and suspends where they do; a read that builds a `String`
            // allocates (B-2026-11-27-76).
            let heap = Effect {
                verb: EffectVerbKind::Allocates,
                resource: "Heap".to_string(),
            };
            for (name, allocates) in [
                ("BufReader[ChildStdout].read_line", true),
                ("BufReader[ChildStdout].read_to_string", true),
                ("BufReader[ChildStdout].lines", true),
                ("BufReader[ChildStdout].read", false),
                ("BufReader[ChildStdout].read_exact", false),
                ("BufReader[ChildStdout].fill_buf", false),
                ("BufWriter[ChildStdin].write", false),
                ("BufWriter[ChildStdin].write_all", false),
                ("BufWriter[ChildStdin].flush", false),
            ] {
                let key = self.interner.intern(name);
                let pipe = Effect {
                    verb: if name.starts_with("BufReader") {
                        EffectVerbKind::Receives
                    } else {
                        EffectVerbKind::Sends
                    },
                    resource: "ChildPipe".to_string(),
                };
                let set = self.inferred_effects.entry(key).or_default();
                set.add(pipe.clone(), EffectOrigin::Direct(builtin_span));
                set.add(suspends_effect.clone(), EffectOrigin::Direct(builtin_span));
                if allocates {
                    set.add(heap.clone(), EffectOrigin::Direct(builtin_span));
                }
                self.inferred_value_roots
                    .entry(key)
                    .or_default()
                    .insert(pipe, vec![0]);
            }
        }

        // Stdlib conversion traits (`From`, `Into`, `TryFrom`, `TryInto`) are
        // registered as trait names only by the typechecker — they have no
        // AST `TraitDef`, so `collect_declared_effects` skips them. Seed
        // `with _` ceilings here so user impls may carry effects: per-method
        // narrowing under a `Polymorphic` ceiling is a no-op (see
        // `verify_impl_trait_ceilings`), and `.into()` / `.try_into()` will
        // route effects through the resolved `From` / `TryFrom` impl.
        for (trait_name, method) in [
            ("From", "from"),
            ("Into", "into"),
            ("TryFrom", "try_from"),
            ("TryInto", "try_into"),
        ] {
            let key = self.interner.dotted_str(trait_name, method);
            self.declared_effects
                .insert(key, DeclaredEffects::Polymorphic);
            self.function_visibility.insert(key, true);
            self.function_spans.insert(key, builtin_span);
            self.fn_uses_with_underscore.insert(key);
        }

        // Module-level `let mut` synthetic per-binding resources
        // (design.md §1322). Collect the bindings, then seed
        // `inferred_effects` with the `__modbind_read.<NAME>` /
        // `__modbind_write.<NAME>` synthetic keys so the call-graph
        // propagation pass picks up the synthetic effect at every
        // read / write site emitted by the body walker.
        self.collect_module_let_mut_bindings();
        self.collect_lazy_lock_inits();
        self.seed_modbind_synth_effects(&builtin_span);

        // Phase A: Collect declarations
        self.collect_transparent_effects();
        self.expand_effect_groups();
        self.collect_declared_effects();
        // Seed the effects contributed by `R.method(...)` for every
        // `effect resource R: Trait` declaration: the verb derived
        // from the trait method's receiver mode (design.md § Resource
        // call desugaring: `mut ref self` / owned `self` → writes(R),
        // `ref self` → reads(R)) unioned with the method's declared
        // effect ceiling. Without this, the inference walker sees
        // `Audit.log(msg)` as a call to the unknown key `"Audit.log"`
        // and contributes no effect. Must run after
        // `collect_declared_effects` (the union reads the parsed
        // `Trait.method` ceiling, with groups expanded and the
        // trait-level fallback applied) but before
        // `apply_unimpled_private_trait_rule` (the unimpled override
        // to `with _` is about not trusting absent impls; the clause's
        // stated effects still bind dispatch call sites).
        self.seed_resource_trait_dispatch_effects(&builtin_span);
        self.apply_unimpled_private_trait_rule();
        self.collect_function_info();
        self.fn_bounds_index = self.build_fn_bounds_index();
        self.sig = self.build_sig_index();
        self.fn_effect_var_positions = self.build_fn_effect_var_positions();
        self.impl_effect_var_positions = self.build_impl_effect_var_positions();
        self.compute_spelled_call_charges();
        self.compute_stored_fn_values();
        self.compute_bound_calls();
        self.compute_dyn_tables();
        self.compute_fn_value_calls();

        // Phase B: Infer and verify
        self.infer_effects();
        self.compute_body_effects();
        self.infer_private_trait_ceilings();
        // Before any diagnostic lists a function's effects.
        self.inferred_effects.values_mut().for_each(EffectSet::sort);
        self.check_contract_purity();
        self.check_const_initializer_effects();
        self.verify_declarations();
        self.verify_written_declarations();
        self.verify_extern_cunwind_requires_unwind_profile();
        self.verify_extern_export_no_suspends();
        self.verify_pub_fn_no_synthetic_resource();
        self.verify_impl_trait_ceilings();
        self.verify_impl_trait_return_ceilings();
        self.verify_drop_bodies_are_panics_free();
        self.verify_trait_default_bodies();
        // One every-effect finding per function and call (B-2026-11-14-33):
        // the set holds five verbs on `*`, and a finding per verb repeats the
        // same advice five times.
        let mut seen: FxHashSet<(usize, String)> = FxHashSet::default();
        self.errors.retain(|e| {
            let Some(at) = e.message.find(EVERY_EFFECT_MARK) else {
                return true;
            };
            let via = e.message[..at].rsplit(" (via ").next().unwrap_or("");
            if seen.iter().any(|(o, v)| *o == e.span.offset && v == via) {
                false
            } else {
                seen.insert((e.span.offset, via.to_string()));
                true
            }
        });
        self.check_call_site_subtyping();
        self.check_remaining_dyn_coercions();
        self.check_profile_compat();
        self.check_no_effect();
        self.check_modbind_par_conflicts();
        self.check_captured_local_par_writes();
        // Phase-10: effect-driven target gating — reachable-from-entry
        // host-resource availability for the current target.
        self.check_target_gate();
        // FE-4: GPU effect enforcement — reject panics / allocates(Heap) /
        // sends / receives / host-I/O reachable from any `#[gpu]` root.
        self.check_gpu_effect_gate();

        // Phase C: Detect mutual recursion groups and build resolution traces
        let mutual_recursion_groups = self.detect_mutual_recursion_groups();
        self.emit_mutual_recursion_notes(&mutual_recursion_groups);
        // `pure_loop_in_par` runs HERE, after inference has settled, because
        // its boundary test reads the same resolved effect sets that
        // `build_callee_effectful_table` will later hand codegen. Running it
        // earlier would classify a not-yet-inferred callee as unknown, and
        // unknown counts as a boundary, so the lint would go quiet exactly on
        // the programs it exists for.
        self.emit_pure_loop_in_par_warnings();
        let unused_effects = self.find_unused_effects();
        // One order for every reader of the result: each set by its
        // effects' text, the diagnostics by where they point. The passes
        // above walk hash tables, so their own order moves with the
        // tables' layout (B-2026-11-23-9). The sort is stable: two
        // diagnostics at one place keep the order their pass gave them.
        self.inferred_effects.values_mut().for_each(EffectSet::sort);
        self.errors
            .sort_by_key(|e| (e.span.line, e.span.column, e.span.offset));
        let inferred_public = self.inferred_public();

        // Internal working tables are Symbol-keyed (name-interning spike
        // stage 3); the public result stays String-keyed std HashMap, so
        // resolve once here — the only symbol→String materialization in
        // the whole phase.
        let EffectChecker {
            interner,
            inferred_effects,
            body_effects,
            fixpoint_chains,
            declared_roots,
            declared_effects,
            expanded_groups,
            transparent_effects,
            function_visibility,
            public_effects_policy,
            errors,
            call_effect_subs,
            ..
        } = self;
        EffectCheckResult {
            inferred_effects: inferred_effects
                .into_iter()
                .map(|(k, v)| (interner.resolve(k).to_string(), v))
                .collect(),
            body_effects: body_effects
                .into_iter()
                .map(|(k, mut v)| {
                    v.sort();
                    (interner.resolve(k).to_string(), v)
                })
                .collect(),
            declared_roots: declared_roots.into_iter().collect(),
            fixpoint_chains: fixpoint_chains
                .into_iter()
                .map(|(k, (group, steps))| {
                    let mut group: Vec<String> = group
                        .iter()
                        .map(|&g| interner.resolve(g).to_string())
                        .collect();
                    group.sort();
                    (
                        interner.resolve(k).to_string(),
                        FixpointChain { group, steps },
                    )
                })
                .collect(),
            declared_effects: declared_effects
                .into_iter()
                .map(|(k, v)| (interner.resolve(k).to_string(), v))
                .collect(),
            expanded_groups: expanded_groups.into_iter().collect(),
            transparent_effects: transparent_effects.into_iter().collect(),
            mutual_recursion_groups,
            function_visibility: function_visibility
                .into_iter()
                .map(|(k, v)| (interner.resolve(k).to_string(), v))
                .collect(),
            public_effects_policy,
            errors,
            queries: Vec::new(),
            call_effect_subs,
            unused_effects,
            inferred_public,
        }
    }

    // ── Phase A: Collection ─────────────────────────────────────

    fn collect_transparent_effects(&mut self) {
        for item in &self.program.items {
            if let Item::EffectVerbDecl(t) = item {
                if t.is_transparent {
                    self.transparent_effects.insert(t.verb_name.clone());
                }
            }
        }
    }

    fn expand_effect_groups(&mut self) {
        // First, collect all group declarations
        let mut group_decls: HashMap<String, &EffectGroupDecl> = HashMap::new();
        for item in &self.program.items {
            if let Item::EffectGroup(g) = item {
                group_decls.insert(g.name.clone(), g);
            }
        }

        // Expand each group (with cycle detection)
        let names: Vec<String> = group_decls.keys().cloned().collect();
        for name in &names {
            if !self.expanded_groups.contains_key(name) {
                let mut visited = HashSet::new();
                self.expand_group(name, &group_decls, &mut visited);
            }
        }
    }

    fn expand_group(
        &mut self,
        name: &str,
        decls: &HashMap<String, &EffectGroupDecl>,
        visited: &mut HashSet<String>,
    ) {
        if self.expanded_groups.contains_key(name) {
            return;
        }
        if visited.contains(name) {
            // Circular reference
            if let Some(decl) = decls.get(name) {
                self.errors.push(EffectError {
                    message: format!("circular effect group reference: '{}'", name),
                    span: decl.span,
                    kind: EffectErrorKind::CircularEffectGroup,
                    subtype_trace: None,
                    replacement: None,
                    undeclared: None,
                    help: None,
                });
            }
            self.expanded_groups
                .insert(name.to_string(), EffectSet::new());
            return;
        }
        visited.insert(name.to_string());

        let mut result = EffectSet::new();
        if let Some(decl) = decls.get(name) {
            for term in &decl.body {
                match term {
                    EffectGroupTerm::Verb(verb) => {
                        // B-2026-08-05-18: a RESOURCE-LESS verb (`panics`,
                        // `blocks`, `suspends`) carries an EMPTY resource list,
                        // so the `for` below never fires and the verb is
                        // silently dropped. Same defect the declared-effect
                        // path already fixed (see the `resources.is_empty()`
                        // arm in `collect_declared_effects`); this is the
                        // sibling site that never got it. The empty-string
                        // resource is the canonical representation — it is what
                        // inference produces, so the two sides compare equal.
                        if verb.resources.is_empty() {
                            result.add(
                                Effect {
                                    verb: verb.kind.clone(),
                                    resource: String::new(),
                                },
                                EffectOrigin::Direct(verb.span),
                            );
                        }
                        for resource in &verb.resources {
                            let res_name = self.canonical_resource_name(&resource.path);
                            result.add(
                                Effect {
                                    verb: verb.kind.clone(),
                                    resource: res_name,
                                },
                                EffectOrigin::Direct(verb.span),
                            );
                        }
                    }
                    EffectGroupTerm::GroupRef(ref_name) => {
                        if !decls.contains_key(ref_name) {
                            self.errors.push(EffectError {
                                message: format!(
                                    "undefined effect group: '{}' referenced by group '{}'",
                                    ref_name, name
                                ),
                                span: decl.span,
                                kind: EffectErrorKind::UndefinedEffectGroup,
                                subtype_trace: None,
                                replacement: None,
                                undeclared: None,
                                help: None,
                            });
                            continue;
                        }
                        // Recursively expand referenced group
                        self.expand_group(ref_name, decls, visited);
                        if let Some(sub_group) = self.expanded_groups.get(ref_name) {
                            for traced in &sub_group.effects {
                                result.add(traced.effect.clone(), traced.origin.clone());
                            }
                        }
                    }
                }
            }
        }
        self.expanded_groups.insert(name.to_string(), result);
    }

    /// Keep what the signature just parsed roots, under `key`.
    fn take_value_roots(&mut self, key: Symbol) {
        let roots = std::mem::take(&mut self.last_value_roots);
        if roots.is_empty() {
            self.declared_value_roots.remove(&key);
        } else {
            self.declared_value_roots.insert(key, roots);
        }
    }

    fn collect_declared_effects(&mut self) {
        let items: &[Item] = &self.program.items;
        for item in items {
            match item {
                Item::Function(f) => {
                    let decl = self.parse_signature_effects(&f.effects, &f.params, None);
                    let sym = self.interner.intern(&f.name);
                    self.take_value_roots(sym);
                    if effects_contain_with_underscore(&f.effects) {
                        self.fn_uses_with_underscore.insert(sym);
                    }
                    self.declared_effects.insert(sym, decl);
                    self.function_visibility.insert(sym, f.is_pub);
                    self.function_spans.insert(sym, f.span);
                    if f.stdlib_origin && f.attributes.iter().any(|a| a.is_bare("observability")) {
                        self.observability.insert(sym);
                    }
                    if fn_allows_mutual_recursion_note(&f.attributes) {
                        self.mutual_recursion_allow.insert(sym);
                    }
                }
                Item::ExternFunction(e) => self.register_extern_function_effects(e, &[]),
                Item::ExternBlock(b) => {
                    for it in &b.items {
                        match it {
                            ExternItem::Function(e) => {
                                self.register_extern_function_effects(e, &b.attributes);
                            }
                            // Opaque foreign type declarations carry no
                            // effects — they are type definitions, not
                            // operations. Per design.md § Opaque Foreign
                            // Types > Effect integration.
                            ExternItem::OpaqueType(_) => {}
                        }
                    }
                }
                Item::ImplBlock(imp) => {
                    let type_name = match &imp.target_type.kind {
                        TypeKind::Path(p) => p.segments.last().cloned().unwrap_or_default(),
                        // A trait impl for a tuple, keyed by the tuple as
                        // written: `(i64, i64).show` (B-2026-11-21-30).
                        TypeKind::Tuple(_) if imp.trait_name.is_some() => {
                            crate::formatter::render_type_expr(&imp.target_type)
                        }
                        // And for a raw pointer: `*mut i64.show` (B-2026-11-21-81).
                        TypeKind::Pointer { .. } if imp.trait_name.is_some() => {
                            crate::formatter::render_type_expr(&imp.target_type)
                        }
                        _ => continue,
                    };
                    for item in &imp.items {
                        let method = match item {
                            ImplItem::Method(m) => m,
                            ImplItem::AssocType(_) => continue,
                        };
                        let key =
                            self.impl_method_key(&type_name, &method.name, impl_trait_name(imp));
                        let decl = self.parse_signature_effects(
                            &method.effects,
                            &method.params,
                            Some(&type_name),
                        );
                        self.take_value_roots(key);
                        if effects_contain_with_underscore(&method.effects) {
                            self.fn_uses_with_underscore.insert(key);
                        }
                        self.declared_effects.insert(key, decl);
                        self.function_visibility.insert(key, method.is_pub);
                        self.function_spans.insert(key, method.span);
                        if method.stdlib_origin
                            && method.attributes.iter().any(|a| a.is_bare("observability"))
                        {
                            self.observability.insert(key);
                        }
                        // A method's group member is named `Type.method`, so
                        // the allow is recorded under that key (B-2026-10-20-28).
                        if fn_allows_mutual_recursion_note(&method.attributes) {
                            self.mutual_recursion_allow.insert(key);
                        }
                    }
                }
                Item::TraitDef(t) => {
                    // Parse the trait-level default effect ceiling (step 3).
                    let trait_ceiling = self.parse_effect_list(&t.trait_effects);
                    for item in &t.items {
                        let method = match item {
                            TraitItem::Method(m) => m,
                            TraitItem::AssocType(_) => continue,
                        };
                        // Method-level `with` fully overrides the trait-level default; no union.
                        let decl = if method.effects.is_some() {
                            self.parse_signature_effects(&method.effects, &method.params, None)
                        } else {
                            trait_ceiling.clone()
                        };
                        let key = self.interner.dotted_str(&t.name, &method.name);
                        let with_underscore_source = if method.effects.is_some() {
                            &method.effects
                        } else {
                            &t.trait_effects
                        };
                        if effects_contain_with_underscore(with_underscore_source) {
                            self.fn_uses_with_underscore.insert(key);
                        }
                        self.declared_effects.insert(key, decl);
                        // Trait methods inherit trait visibility for the purpose of
                        // public-declaration verification.
                        self.function_visibility.insert(key, t.is_pub);
                        self.function_spans.insert(key, method.span);
                        if fn_allows_mutual_recursion_note(&method.attributes) {
                            self.mutual_recursion_allow.insert(key);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// `parse_effect_list` for a signature: `params` and the receiver's type
    /// head (`self_type`, for an `impl` method) say which value-rooted
    /// resources the clause names.
    pub(crate) fn parse_signature_effects(
        &mut self,
        effects: &Option<EffectList>,
        params: &[Param],
        self_type: Option<&str>,
    ) -> DeclaredEffects {
        let channel = crate::ast::channel_endpoint_param_names(params);
        self.class_root_params = crate::ast::handle_class_param_names(params);
        self.channel_root_params = channel.clone();
        self.uncharged_root_params = crate::ast::value_root_param_names(params)
            .into_iter()
            .filter(|p| !channel.contains(p))
            .filter(|p| !self.class_root_params.iter().any(|(c, _)| c == p))
            .collect();
        self.self_is_channel_endpoint =
            self_type.is_some_and(|t| crate::ast::CHANNEL_ENDPOINT_TYPE_HEADS.contains(&t));
        self.self_class = self_type.and_then(crate::ast::handle_class_of);
        self.root_param_positions = params
            .iter()
            .enumerate()
            .filter_map(|(i, p)| Some((p.name()?.to_string(), i as u32 + 1)))
            .collect();
        self.last_value_roots.clear();
        let decl = self.parse_effect_list(effects);
        // An effect the clause also names unrooted is the caller's anyway.
        self.last_value_roots
            .retain(|_, positions| !positions.contains(&inference::UNROOTED));
        self.root_param_positions.clear();
        self.self_class = None;
        self.uncharged_root_params.clear();
        self.class_root_params.clear();
        self.channel_root_params.clear();
        self.self_is_channel_endpoint = false;
        decl
    }

    /// Remember that the clause verb at `span` named `effect` through the
    /// parameter `root` (B-2026-11-25-35).
    fn record_declared_root(&mut self, span: Span, effect: &Effect, root: Option<&str>) {
        let Some(root) = root else {
            return;
        };
        let roots = self
            .declared_roots
            .entry((span.offset, effect.clone()))
            .or_default();
        if !roots.iter().any(|r| r == root) {
            roots.push(root.to_string());
        }
    }

    /// Remember that the signature's clause roots `effect` at `root` (the
    /// receiver or a parameter), or names it unrooted (`root` `None`), when
    /// it is an effect on a channel or a child's pipe: see
    /// [`Self::declared_value_roots`].
    fn note_value_root(&mut self, effect: &Effect, root: Option<&str>) {
        if !inference::is_value_class(&effect.resource) {
            return;
        }
        let position = match root {
            Some("self") => 0,
            Some(r) => self
                .root_param_positions
                .iter()
                .find(|(p, _)| p == r)
                .map_or(inference::UNROOTED, |&(_, i)| i),
            None => inference::UNROOTED,
        };
        let positions = self.last_value_roots.entry(effect.clone()).or_default();
        if !positions.contains(&position) {
            positions.push(position);
        }
    }

    fn parse_effect_list(&mut self, effects: &Option<EffectList>) -> DeclaredEffects {
        let effects = match effects {
            Some(e) => e,
            None => return DeclaredEffects::None,
        };

        let mut result = EffectSet::new();
        let mut is_polymorphic = false;
        for item in &effects.items {
            match item {
                EffectItem::Verb(verb) => {
                    // Bare verbs (`blocks`, `suspends`, `panics`) carry no
                    // resource list — the empty-resource Effect mirrors how
                    // the extern-ABI defaults register `blocks`. Before this
                    // arm existed (phase-10 `host fn` slice), a bare verb in
                    // ANY `with` clause was silently dropped: `pub fn f()
                    // with blocks { <blocking body> }` was rejected as
                    // undeclared, and callers of a declared-`blocks`
                    // signature with a non-blocking (stub) body never
                    // inherited the effect at all.
                    if verb.resources.is_empty() {
                        result.add(
                            Effect {
                                verb: verb.kind.clone(),
                                resource: String::new(),
                            },
                            EffectOrigin::Direct(verb.span),
                        );
                    }
                    for resource in &verb.resources {
                        // A resource rooted at the receiver (B-2026-10-31-4) or
                        // at a parameter (B-2026-10-31-9). On a channel
                        // endpoint it is the channel, collapsed like a channel
                        // parameter. On any other type it is a value this
                        // checker has no key for: values are keyed by the MIR
                        // effect pass, which infers them from the body
                        // (`src/mir/effects.rs`), and this checker charges no
                        // effect for acting on a value the caller passes, as it
                        // charges none for writing through `mut ref self`. So
                        // the clause states it and callers inherit nothing.
                        let root = resource.path.first().map(String::as_str);
                        if root.is_some_and(|r| self.uncharged_root_params.iter().any(|p| p == r)) {
                            continue;
                        }
                        // A file or a connection parameter: the class this
                        // checker charges the body's operations on it to
                        // (B-2026-11-25-35).
                        if let Some(&(_, class)) =
                            root.and_then(|r| self.class_root_params.iter().find(|(p, _)| p == r))
                        {
                            let effect = Effect {
                                verb: verb.kind.clone(),
                                resource: class.to_string(),
                            };
                            self.record_declared_root(verb.span, &effect, root);
                            self.note_value_root(&effect, root);
                            result.add(effect, EffectOrigin::Direct(verb.span));
                            continue;
                        }
                        // A handle's own clause: `receives(self)` on a
                        // `ChildStdout` method is its class, as a parameter
                        // of the type would be.
                        if let (Some("self"), Some(class)) = (root, self.self_class) {
                            let effect = Effect {
                                verb: verb.kind.clone(),
                                resource: class.to_string(),
                            };
                            self.note_value_root(&effect, root);
                            result.add(effect, EffectOrigin::Direct(verb.span));
                            continue;
                        }
                        if root == Some("self") {
                            if self.self_is_channel_endpoint {
                                let effect = Effect {
                                    verb: verb.kind.clone(),
                                    resource: crate::ast::CHANNEL_RESOURCE_CANONICAL.to_string(),
                                };
                                self.note_value_root(&effect, root);
                                result.add(effect, EffectOrigin::Direct(verb.span));
                            }
                            continue;
                        }
                        let res_name = self.canonical_resource_name(&resource.path);
                        let effect = Effect {
                            verb: verb.kind.clone(),
                            resource: res_name,
                        };
                        if root.is_some_and(|r| self.channel_root_params.iter().any(|p| p == r)) {
                            self.record_declared_root(verb.span, &effect, root);
                            self.note_value_root(&effect, root);
                        } else {
                            self.note_value_root(&effect, None);
                        }
                        result.add(effect, EffectOrigin::Direct(verb.span));
                    }
                }
                EffectItem::Group(name) => {
                    if let Some(group) = self.expanded_groups.get(name) {
                        for traced in &group.effects {
                            result.add(traced.effect.clone(), traced.origin.clone());
                        }
                    } else {
                        self.errors.push(EffectError {
                            message: format!(
                                "unknown effect '{}': a `with` clause names verbs on \
                                 resources, such as `reads(Db)`, and effect groups are not \
                                 in 0.8{}",
                                name,
                                if name == "exits" {
                                    // B-2026-11-25-71: a scheduled effect, not a typo.
                                    "; `exits` is deferred (docs/deferred.md § Process \
                                     Exit as an Effect (`exits`))"
                                } else {
                                    ""
                                }
                            ),
                            span: effects.span,
                            kind: EffectErrorKind::UndefinedEffectGroup,
                            subtype_trace: None,
                            replacement: None,
                            undeclared: None,
                            help: Some(format!(
                                "write out the effects `{name}` stands for, each as a verb on \
                                 a resource: `with reads(Db) writes(Log)`"
                            )),
                        });
                    }
                }
                EffectItem::Polymorphic | EffectItem::Variable(_) => {
                    // `with _` and `with E` both make the function effect-polymorphic.
                    // The variable name is available via GenericParams.effect_params
                    // for future SCC unification; here we just mark the function polymorphic.
                    is_polymorphic = true;
                }
            }
        }
        if is_polymorphic {
            if result.is_empty() {
                DeclaredEffects::Polymorphic
            } else {
                DeclaredEffects::PolymorphicWithFixed(result)
            }
        } else {
            DeclaredEffects::Explicit(result)
        }
    }

    /// For every private trait that has no visible `impl Trait for Type` block in
    /// the current program, override all its method ceilings to
    /// `DeclaredEffects::Polymorphic` (unbound / `with _`).
    ///
    /// Rationale: a private trait with no impls has no inference data — we cannot
    /// verify that any future impl will stay within a narrower declared ceiling, so
    /// we treat it as opaque (`with _`). Callers through such a trait propagate
    /// `with _` the same way as an effect-opaque public trait, ensuring they do not
    /// silently drop effects from impls that arrive later.
    ///
    /// Design ref: `docs/design.md § Trait Coherence and Effects`
    /// ("Private-trait SCC inference: unimpled = unbound ceiling").
    fn apply_unimpled_private_trait_rule(&mut self) {
        // Collect all trait names that have at least one ImplBlock.
        let implemented_traits: HashSet<String> = self
            .program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::ImplBlock(imp) => imp
                    .trait_name
                    .as_ref()
                    .map(|p| p.segments.last().cloned().unwrap_or_default()),
                _ => None,
            })
            .collect();

        let items: &[Item] = &self.program.items;
        for item in items {
            let t = match item {
                Item::TraitDef(t) => t,
                _ => continue,
            };
            if t.is_pub {
                continue; // Public traits always use declared-ceiling rules.
            }
            if implemented_traits.contains(&t.name) {
                continue; // Has at least one impl — normal ceiling rules apply.
            }
            // Private trait with no visible impls: override all method ceilings to unbound.
            // A WRITTEN clause stays: a default body is checked against it
            // (design.md §12 Trait methods; B-2026-11-04-27).
            for trait_item in &t.items {
                let m = match trait_item {
                    TraitItem::Method(m) => m,
                    TraitItem::AssocType(_) => continue,
                };
                if m.effects.is_some() || t.trait_effects.is_some() {
                    continue;
                }
                let key = self.interner.dotted_str(&t.name, &m.name);
                self.declared_effects
                    .insert(key, DeclaredEffects::Polymorphic);
                // Unimpled private traits are treated as opaque `with _`,
                // not `with E` — callers must propagate the polymorphic
                // marker via the viral rule.
                self.fn_uses_with_underscore.insert(key);
            }
        }
    }

    fn collect_function_info(&mut self) {
        // Copy the `&'a Program` out of `self` so the handles borrow the
        // PROGRAM's lifetime, not this method's `&self` borrow.
        let program: &'a Program = self.program;
        let items: &'a [Item] = &program.items;
        for item in items {
            match item {
                Item::Function(f) => {
                    let sym = self.interner.intern(&f.name);
                    self.function_bodies.insert(sym, FnHandle::Ast(f));
                    // Seed inferred effects from declarations.
                    // Functions that declare effects are trusted — their bodies
                    // may contain effectful calls we can't trace (e.g., FFI, stdlib).
                    if let Some(DeclaredEffects::Explicit(ref set)) =
                        self.declared_effects.get(&sym)
                    {
                        self.inferred_effects.insert(sym, set.clone());
                        if let Some(roots) = self.declared_value_roots.get(&sym) {
                            self.inferred_value_roots.insert(sym, roots.clone());
                        }
                    }
                }
                Item::ImplBlock(imp) => {
                    let type_name = match &imp.target_type.kind {
                        TypeKind::Path(p) => p.segments.last().cloned().unwrap_or_default(),
                        // A trait impl for a tuple, keyed by the tuple as
                        // written: `(i64, i64).show` (B-2026-11-21-30).
                        TypeKind::Tuple(_) if imp.trait_name.is_some() => {
                            crate::formatter::render_type_expr(&imp.target_type)
                        }
                        // And for a raw pointer: `*mut i64.show` (B-2026-11-21-81).
                        TypeKind::Pointer { .. } if imp.trait_name.is_some() => {
                            crate::formatter::render_type_expr(&imp.target_type)
                        }
                        _ => continue,
                    };
                    let type_sym = self.interner.intern(&type_name);
                    for item in &imp.items {
                        let method = match item {
                            ImplItem::Method(m) => m,
                            ImplItem::AssocType(_) => continue,
                        };
                        let bare = self.interner.intern(&method.name);
                        let key = match impl_trait_name(imp) {
                            Some(tr) => self.impl_method_key(&type_name, &method.name, Some(tr)),
                            None => self.interner.dotted(type_sym, bare),
                        };
                        if self
                            .method_bodies
                            .insert(key, FnHandle::Ast(method))
                            .is_none()
                        {
                            self.method_name_index.entry(bare).or_default().push(key);
                        }
                        if let Some(DeclaredEffects::Explicit(ref set)) =
                            self.declared_effects.get(&key)
                        {
                            self.inferred_effects.insert(key, set.clone());
                            if let Some(roots) = self.declared_value_roots.get(&key) {
                                self.inferred_value_roots.insert(key, roots.clone());
                            }
                        }
                    }
                }
                Item::TraitDef(t) => {
                    for item in &t.items {
                        let m = match item {
                            TraitItem::Method(m) => m,
                            TraitItem::AssocType(_) => continue,
                        };
                        let body = match &m.body {
                            Some(b) => b.clone(),
                            None => continue,
                        };
                        let bare = self.interner.intern(&m.name);
                        let key = self.interner.dotted_str(&t.name, &m.name);
                        // Synthesise a Function so the SCC inference loop can walk the body.
                        // We intentionally do NOT seed inferred_effects from the declared
                        // ceiling here — the body's inferred effects must stand on their own
                        // so verify_trait_default_bodies can detect violations.
                        let stub = Function {
                            span: m.span,
                            attributes: Vec::new(),
                            doc_comment: None,
                            is_pub: t.is_pub,
                            is_private: t.is_private,
                            is_unsafe: false,
                            is_comptime: false,
                            name: m.name.clone(),
                            generic_params: m.generic_params.clone(),
                            params: m.params.clone(),
                            self_param: m.self_param.clone(),
                            // Trait methods carry no `frozen` receiver (stage 2.7 is impl-only).
                            self_is_frozen: false,
                            self_is_own: m.self_is_own,
                            self_span: None,
                            return_type: m.return_type.clone(),
                            effects: m.effects.clone(),
                            requires: m.requires.clone(),
                            ensures: m.ensures.clone(),
                            where_clause: m.where_clause.clone(),
                            body,
                            stdlib_origin: t.stdlib_origin,
                            deprecation: None,
                            unstable: None,
                            is_track_caller: false,
                            is_gpu: false,
                            inline_hint: None,
                            is_cold: false,
                            lint_overrides: Vec::new(),
                            profile_compat: Vec::new(),
                            no_effect: Vec::new(),
                            abi: None,
                        };
                        if self
                            .method_bodies
                            .insert(key, FnHandle::Stub(Rc::new(stub)))
                            .is_none()
                        {
                            self.method_name_index.entry(bare).or_default().push(key);
                        }
                    }
                }
                _ => {}
            }
        }
        // `method_bodies` and the bare-name index (built alongside each
        // insert above, first-insert-wins to mirror the old build over
        // the final key set) are complete from here on — nothing inserts
        // after this pass.

        // Function-as-value mention table (B-2026-08-23-7). Built here
        // because `function_bodies` is final at this point, and the walker
        // that consults it needs a membership test, not the bodies.
        self.fn_value_ref_syms = self.function_bodies.keys().copied().collect();
        if !self.fn_value_ref_syms.is_empty() {
            let handles: Vec<(Symbol, FnHandle<'a>)> = self
                .function_bodies
                .iter()
                .chain(self.method_bodies.iter())
                .map(|(&n, f)| (n, f.clone()))
                .collect();
            for (name, f) in handles {
                let params = self.function_param_names(&f);
                let edges = self.collect_fn_value_ref_calls_in_block(&f.body, &params);
                if !edges.is_empty() {
                    self.fn_value_ref_calls.insert(name, edges);
                }
            }
        }
        self.build_drop_calls();
    }

    fn is_transparent_verb(&self, verb: &EffectVerbKind) -> bool {
        let verb_str = verb_name(verb);
        self.transparent_effects.contains(&verb_str)
    }

    /// `allocates(Heap)` and `panics` are default-permitted (design.md §
    /// Default-permitted effects): inferred and shown, but a public function
    /// never has to declare them, and a function-type slot is not constrained
    /// by them. `allocates(Heap)` is also not *writable* in a source effect
    /// clause (the resolver has no `Heap` resource symbol), so a public
    /// function that allocates through a stdlib constructor while carrying an
    /// explicit `with` clause could otherwise never satisfy the
    /// declared-vs-performed check.
    ///
    /// A profile that forbids one of them takes the permit away: `embedded`
    /// forbids `allocates(Heap)` and `kernel` forbids both, and that rejection
    /// is owned by [`check_profile_compat`]. `panics` was missing here until
    /// B-2026-10-21-54, so a `pub fn` that indexed a `Vec` was refused for
    /// having no `with panics`.
    fn is_default_permitted_effect(&self, effect: &Effect) -> bool {
        let substrate = match effect.verb {
            EffectVerbKind::Allocates => effect.resource == "Heap",
            EffectVerbKind::Panics => true,
            _ => false,
        };
        substrate && !self.profile().forbids_effect(effect)
    }

    /// Resolve an `EffectList` from a function-type parameter annotation to a set of Effects.
    /// Used by the call-site subtyping check to get the slot's declared effect set (B).
    ///
    /// `var_bindings` supplies per-call resolutions for `EffectItem::Variable(E)`
    /// so that `Fn(...) with E` slots can be checked against concrete sets
    /// rather than treated as `[pure]`. Pass `None` to get the legacy behavior
    /// (Variable contributes nothing to the slot set).
    /// The resource identity a verb's resource path denotes.
    ///
    /// B-2026-08-21-32 — a bare single-segment name that is NOT a declared
    /// `effect resource` is a VALUE-ROOTED channel resource (`with sends(tx)`
    /// on a `tx: Sender[T]` parameter). The resolver has already rejected
    /// every other reading of a bare name by this point, so reaching here with
    /// one means the channel-endpoint arm accepted it.
    ///
    /// It collapses to one identity for every channel — see
    /// [`crate::ast::CHANNEL_RESOURCE_CANONICAL`] for why that is the SOUND
    /// direction and keying on the parameter name would not be.
    fn canonical_resource_name(&self, path: &[String]) -> String {
        let joined = path.join(".");
        if path.len() != 1 {
            return joined;
        }
        let declared = self
            .program
            .items
            .iter()
            .any(|i| matches!(i, crate::ast::Item::EffectResource(r) if r.name == joined));
        // The test is MEMBERSHIP IN THE PROGRAM'S CHANNEL-ENDPOINT PARAMETER
        // NAMES, not "absent from the local resource declarations".
        //
        // The looser rule was tried and is wrong: an IMPORTED resource
        // (`std.web.Display` and friends) is equally absent from this
        // program's `Item::EffectResource` list, so treating absence as
        // "value-rooted" silently rewrote every imported resource to
        // `Channel` — and the target gate keys on the resource NAME it is
        // handed, so eight violations it exists to catch went green
        // (`check_targets_*`, `wasm_*_gate_violation_aborts`,
        // `run_raii_across_yield_violation_aborts`). Measured, not
        // hypothesised.
        //
        // A declared resource still wins, so a program declaring its own
        // `Channel` keeps that identity — and merges with this one, which is
        // the conservative direction.
        if !declared && self.channel_param_names.contains(&joined) {
            crate::ast::CHANNEL_RESOURCE_CANONICAL.to_string()
        } else {
            joined
        }
    }

    fn resolve_effect_list_to_set(
        &self,
        list: &EffectList,
        var_bindings: Option<&HashMap<String, HashSet<Effect>>>,
    ) -> HashSet<Effect> {
        let mut result = HashSet::new();
        for item in &list.items {
            match item {
                EffectItem::Verb(verb) => {
                    // B-2026-08-05-18: a RESOURCE-LESS verb (`panics`,
                    // `blocks`, `suspends`) has an EMPTY resource list, so the
                    // `for` below never fires and the verb was dropped from the
                    // slot — `Fn(..) with panics` resolved to the EMPTY set and
                    // every effectful argument was rejected against a slot the
                    // diagnostic then printed as `[pure]`. That made the whole
                    // higher-order surface unusable with any callee that
                    // panics, which is nearly all of them (indexing panics).
                    // Same defect as the declared-effect path's
                    // `resources.is_empty()` arm; this site never got it.
                    if verb.resources.is_empty() {
                        result.insert(Effect {
                            verb: verb.kind.clone(),
                            resource: String::new(),
                        });
                    }
                    for resource in &verb.resources {
                        result.insert(Effect {
                            verb: verb.kind.clone(),
                            resource: self.canonical_resource_name(&resource.path),
                        });
                    }
                }
                EffectItem::Group(name) => {
                    if let Some(group) = self.expanded_groups.get(name) {
                        result.extend(group.effect_set());
                    }
                }
                EffectItem::Polymorphic => {}
                EffectItem::Variable(name) => {
                    if let Some(bindings) = var_bindings {
                        if let Some(set) = bindings.get(name) {
                            result.extend(set.iter().cloned());
                        }
                    }
                }
            }
        }
        result
    }

    /// Compute per-call bindings for the callee's named effect variables.
    /// For each `E` in `fn_effect_var_positions[callee]`, the binding is the
    /// union of `get_arg_effects(arg)` (excluding transparent verbs) over
    /// every parameter position that references `E`. This is used by the
    /// Fn-slot subtyping check to resolve `with E` slots to concrete sets.
    /// Positions that disagree are not an error: several values at one use
    /// give the union of their sets (design.md § Effect variables).
    fn compute_call_var_bindings(
        &self,
        callee_name: Symbol,
        args: &[CallArg],
    ) -> HashMap<String, HashSet<Effect>> {
        let mut bindings: HashMap<String, HashSet<Effect>> = HashMap::new();
        let positions = match self.fn_effect_var_positions.get(&callee_name) {
            Some(p) => p,
            None => return bindings,
        };
        for (var_name, indices) in positions {
            let mut set: HashSet<Effect> = HashSet::new();
            for &idx in indices {
                let Some(arg) = args.get(idx) else { continue };
                let arg_effects = self.get_arg_effects(&arg.value);
                for te in &arg_effects.effects {
                    if !self.is_transparent_verb(&te.effect.verb) {
                        set.insert(te.effect.clone());
                    }
                }
            }
            bindings.insert(var_name.clone(), set);
        }
        bindings
    }

    /// Get the effect set of a function argument expression.
    ///
    /// - Named function reference (`Identifier`): looks up via `get_callee_effects`
    ///   (respects the inference firewall for public functions).
    /// - Closure literal: collects calls in the closure body and unions their effects.
    /// - Anything else (literals, field accesses, etc.): treated as pure.
    fn get_arg_effects(&self, arg: &Expr) -> EffectSet {
        // A value coerced to `dyn` here brings its methods' effects, as a
        // function value brings its own (design.md § `dyn Trait`).
        if let Some(keys) = self.coerced_methods(arg) {
            let mut result = EffectSet::new();
            for key in keys {
                for e in self.callee_effect_sets(key).iter() {
                    result.add(
                        e.clone(),
                        EffectOrigin::Callee {
                            fn_name: self.interner.resolve(key).to_string(),
                            span: arg.span,
                        },
                    );
                }
            }
            return result;
        }
        match &arg.kind {
            ExprKind::Identifier(name) => {
                let mut result = EffectSet::new();
                if let Some(sym) = self.interner.get(name) {
                    for e in self.callee_effect_sets(sym).iter() {
                        result.add(e.clone(), EffectOrigin::Direct(arg.span));
                    }
                }
                result
            }
            // A library or impl function named by its path, `fs.read_to_string`
            // or `File.open`, brings its effects (B-2026-12-03-49).
            ExprKind::Path { segments, .. } if segments.len() == 2 => {
                let mut result = EffectSet::new();
                if let Some(key) = self.fn_value_key(&segments[0], &segments[1]) {
                    for e in self.callee_effect_sets(key).iter() {
                        result.add(e.clone(), EffectOrigin::Direct(arg.span));
                    }
                }
                result
            }
            ExprKind::FieldAccess { object, field } => {
                let mut result = EffectSet::new();
                if let ExprKind::Identifier(m) = &object.kind {
                    if let Some(key) = self.fn_value_key(m, field) {
                        for e in self.callee_effect_sets(key).iter() {
                            result.add(e.clone(), EffectOrigin::Direct(arg.span));
                        }
                    }
                }
                result
            }
            ExprKind::Closure { body, .. } => {
                let mut calls = Vec::new();
                let empty_bounds: FxHashMap<String, Vec<TraitBound>> = FxHashMap::default();
                self.collect_calls_in_expr(body, &mut calls, &empty_bounds);
                let mut result = EffectSet::new();
                for (callee, span) in calls {
                    for e in self.callee_effect_sets(callee).iter() {
                        result.add(
                            e.clone(),
                            EffectOrigin::Callee {
                                fn_name: self.interner.resolve(callee).to_string(),
                                span,
                            },
                        );
                    }
                }
                result
            }
            _ => EffectSet::new(),
        }
    }

    /// Whether the effect was contributed through a typeparam-bound trait
    /// dispatch where the trait method itself is polymorphic. Concretely:
    /// the origin is an impl method `X.method`, and the verifying function
    /// has a generic param bounded by a trait that declares `method` with
    /// `with _` or `with E`. The effect routed through `T → Trait.method`
    /// (polymorphic in T), so it is part of E by transitivity and must
    /// not be flagged as a concrete body leak.
    ///
    /// Counter-cases (intentionally NOT skipped):
    ///   - Origin is a polymorphic callee (e.g., a private `with E` helper
    ///     that leaks). The leak still propagates concretely; the verifying
    ///     function is leaking by transitivity.
    ///   - Origin is a `with _` callee whose body has its own concrete leak
    ///     (`with _` permits this in the callee, but the effect surfaces
    ///     concretely in the caller's inferred set).
    fn effect_came_via_polymorphic_callee(&self, te: &TracedEffect, verifying_fn: Symbol) -> bool {
        let EffectOrigin::Callee { fn_name, .. } = &te.origin else {
            return false;
        };
        let Some((_, method_name)) = fn_name.split_once('.') else {
            return false;
        };
        let Some(bounds_map) = self.fn_bounds_index.get(&verifying_fn) else {
            return false;
        };
        for bounds in bounds_map.values() {
            for b in bounds {
                let Some(trait_name) = b.path.last() else {
                    continue;
                };
                // Non-inserting probe: an unknown Trait.method pair proves
                // no `declared_effects` entry (its keys are dotted-minted).
                let trait_is_poly = self
                    .interner
                    .get_dotted(trait_name, method_name)
                    .and_then(|key| self.declared_effects.get(&key))
                    .is_some_and(|decl| {
                        matches!(
                            decl,
                            DeclaredEffects::Polymorphic | DeclaredEffects::PolymorphicWithFixed(_)
                        )
                    });
                if trait_is_poly {
                    return true;
                }
            }
        }
        false
    }

    fn format_effect_origin(&self, fn_name: Symbol, effect: &Effect) -> String {
        if let Some(inferred_set) = self.inferred_effects.get(&fn_name) {
            for traced in &inferred_set.effects {
                if traced.effect == *effect {
                    match &traced.origin {
                        EffectOrigin::Direct(_) => return String::new(),
                        // A callee with every effect: its `blocks` too, which
                        // has no resource, names the call, not the internal
                        // key (B-2026-11-24-23).
                        EffectOrigin::Callee {
                            fn_name: callee,
                            span,
                        } if effect.resource == EVERY_RESOURCE
                            || callee == fn_values::FN_EVERY_KEY
                            || callee.starts_with("__dyn_every.") =>
                        {
                            return every_effect_origin(callee, span.line);
                        }
                        EffectOrigin::Callee {
                            fn_name: callee,
                            span,
                        } => {
                            if let Some(clause) = callee
                                .strip_prefix(fn_values::FN_CLAUSE_PREFIX)
                                .and_then(|c| c.strip_suffix(']'))
                            {
                                return format!(
                                    " (via a call at line {} through a function value `with {clause}`)",
                                    span.line
                                );
                            }
                            return format!(" (via call to '{}' at line {})", callee, span.line);
                        }
                    }
                }
            }
        }
        String::new()
    }

    // ── Conflict Detection (public API) ─────────────────────────

    /// Find conflicts between two effect sets.
    pub fn find_conflicts(
        a: &EffectSet,
        b: &EffectSet,
        transparent: &HashSet<String>,
    ) -> Vec<Conflict> {
        let mut conflicts = Vec::new();

        for ea in &a.effects {
            // Skip transparent effects
            let verb_a_name = verb_name(&ea.effect.verb);
            if transparent.contains(&verb_a_name) {
                continue;
            }

            for eb in &b.effects {
                let verb_b_name = verb_name(&eb.effect.verb);
                if transparent.contains(&verb_b_name) {
                    continue;
                }

                // Only check same resource
                if ea.effect.resource != eb.effect.resource {
                    continue;
                }

                // Apply conflict rules
                if effects_conflict(&ea.effect.verb, &eb.effect.verb) {
                    conflicts.push(Conflict {
                        effect_a: ea.effect.clone(),
                        effect_b: eb.effect.clone(),
                        resource: ea.effect.resource.clone(),
                    });
                }
            }
        }
        conflicts
    }
}

// ── Helpers ─────────────────────────────────────────────────────

/// True if the supplied effect declaration contains at least one
/// `EffectItem::Polymorphic` (i.e. an explicit `with _`). This is the
/// distinguishing axis for the viral rule: `with _` is opaque and
/// propagates to callers, whereas `with E` is named and resolves at the
/// call site.
pub(crate) fn effects_contain_with_underscore(effects: &Option<EffectList>) -> bool {
    let Some(list) = effects else {
        return false;
    };
    list.items
        .iter()
        .any(|item| matches!(item, EffectItem::Polymorphic))
}

/// Walk a type expression and collect every effect-variable name that
/// appears in any nested `FnType`'s `effect_spec`. Includes nested Fn
/// types (e.g., `Fn(i64) -> Fn() with E`) and effect lists with mixed
/// items (`with reads(R), E` records `E`).
pub(crate) fn effect_var_names_in_type(ty: &TypeExpr) -> Vec<String> {
    let mut out = Vec::new();
    collect_effect_var_names_in_type(ty, &mut out);
    out
}

fn collect_effect_var_names_in_type(ty: &TypeExpr, out: &mut Vec<String>) {
    match &ty.kind {
        TypeKind::FnType {
            params,
            return_type,
            effect_spec,
            is_once: _,
            own_params: _,
        } => {
            if let Some(EffectSpec::Specific(list)) = effect_spec {
                for item in &list.items {
                    if let EffectItem::Variable(name) = item {
                        if !out.contains(name) {
                            out.push(name.clone());
                        }
                    }
                }
            }
            for p in params {
                collect_effect_var_names_in_type(p, out);
            }
            if let Some(rt) = return_type {
                collect_effect_var_names_in_type(rt, out);
            }
        }
        TypeKind::Tuple(elems) => {
            for e in elems {
                collect_effect_var_names_in_type(e, out);
            }
        }
        TypeKind::Array { element, .. } => {
            collect_effect_var_names_in_type(element, out);
        }
        // `dyn Trait with E` (design.md § `dyn Trait`): solved from the
        // values coerced into it, as a function type's variable is.
        TypeKind::Dyn {
            effects: Some(list),
            ..
        } => {
            for item in &list.items {
                if let EffectItem::Variable(name) = item {
                    if !out.contains(name) {
                        out.push(name.clone());
                    }
                }
            }
        }
        TypeKind::Pointer { inner, .. }
        | TypeKind::Ref(inner)
        | TypeKind::MutRef(inner)
        | TypeKind::MutSlice(inner)
        | TypeKind::Weak(inner)
        | TypeKind::Frozen(inner) => {
            collect_effect_var_names_in_type(inner, out);
        }
        // `impl Trait` slice 1 stub: the type-expression carries an
        // optional `use_effects` `with` clause (the existential's
        // method-use ceiling per design.md § Effect surface) and its
        // generic args may themselves contain nested `FnType`s. Walk
        // both surfaces so any effect variables they declare flow into
        // the enclosing function's analysis. Full effect-checker
        // integration for `impl Trait` ships with Phase 8 (see the
        // parent epic at phase-5-diagnostics.md line 391).
        TypeKind::ImplTrait {
            args, use_effects, ..
        } => {
            if let Some(list) = use_effects {
                for item in &list.items {
                    if let EffectItem::Variable(name) = item {
                        if !out.contains(name) {
                            out.push(name.clone());
                        }
                    }
                }
            }
            for arg in args {
                if let GenericArg::Type(t) = arg {
                    collect_effect_var_names_in_type(t, out);
                }
            }
        }
        // `dyn Trait` slice 5: no `with` clause is parsed on the
        // surface today (per-method effect contracts live on the
        // trait declaration, Phase 8). Walk generic args for nested
        // `FnType` effect vars.
        TypeKind::Dyn { args, effects, .. } => {
            if let Some(list) = effects {
                for item in &list.items {
                    if let EffectItem::Variable(name) = item {
                        if !out.contains(name) {
                            out.push(name.clone());
                        }
                    }
                }
            }
            for arg in args {
                if let GenericArg::Type(t) = arg {
                    collect_effect_var_names_in_type(t, out);
                }
            }
        }
        TypeKind::Path(_) | TypeKind::Unit | TypeKind::Error => {}
    }
}

pub(crate) fn verb_name(verb: &EffectVerbKind) -> String {
    match verb {
        EffectVerbKind::Reads => "reads".to_string(),
        EffectVerbKind::Writes => "writes".to_string(),
        EffectVerbKind::Sends => "sends".to_string(),
        EffectVerbKind::Receives => "receives".to_string(),
        EffectVerbKind::Allocates => "allocates".to_string(),
        EffectVerbKind::Panics => "panics".to_string(),
        EffectVerbKind::Blocks => "blocks".to_string(),
        EffectVerbKind::Suspends => "suspends".to_string(),
        EffectVerbKind::UserDefined(name) => name.clone(),
    }
}

/// Render a callee's signature with type-parameter substitutions applied
/// (Round 10.3 step 7). Used in E0404 diagnostics for compound polymorphic
/// calls so the user sees `Fn(i64) -> ()` instead of `Fn(T) -> ()`.
///
/// `type_subs` is `param_name → resolved_type_name` from the typechecker;
/// `var_bindings` resolves named effect variables (`with E`) to concrete sets.
pub(crate) fn format_monomorphized_signature(
    callee_name: &str,
    params: &[Param],
    return_type: Option<&TypeExpr>,
    type_subs: &FxHashMap<String, String>,
    var_bindings: &HashMap<String, HashSet<Effect>>,
) -> String {
    let mut s = String::new();
    s.push_str(callee_name);
    s.push('(');
    for (i, p) in params.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        format_type_expr_with_subs(&p.ty, type_subs, var_bindings, &mut s);
    }
    s.push(')');
    if let Some(rt) = return_type {
        s.push_str(" -> ");
        format_type_expr_with_subs(rt, type_subs, var_bindings, &mut s);
    }
    s
}

/// Recursively render a `TypeExpr` to string, substituting any single-segment
/// `Path(["T"])` whose name matches a key in `type_subs`. `FnType` effect
/// specs are resolved against `var_bindings` so `with E` becomes the concrete
/// set bound at the call site.
fn format_type_expr_with_subs(
    ty: &TypeExpr,
    type_subs: &FxHashMap<String, String>,
    var_bindings: &HashMap<String, HashSet<Effect>>,
    out: &mut String,
) {
    match &ty.kind {
        TypeKind::Path(p) => {
            // Single-segment path matching a substitution key → resolved name.
            // Multi-segment paths (e.g. `T.Item`) likewise resolve when the
            // first segment matches; the rest is appended verbatim since the
            // typechecker already resolved associated-type projections in step 2.
            if p.segments.len() == 1 {
                if let Some(resolved) = type_subs.get(&p.segments[0]) {
                    out.push_str(resolved);
                    return;
                }
            }
            if p.segments.len() > 1 {
                if let Some(resolved) = type_subs.get(&p.segments[0]) {
                    out.push_str(resolved);
                    for seg in &p.segments[1..] {
                        out.push('.');
                        out.push_str(seg);
                    }
                    if let Some(args) = &p.generic_args {
                        format_generic_args(args, type_subs, var_bindings, out);
                    }
                    return;
                }
            }
            out.push_str(&p.segments.join("."));
            if let Some(args) = &p.generic_args {
                format_generic_args(args, type_subs, var_bindings, out);
            }
        }
        TypeKind::Tuple(types) => {
            out.push('(');
            for (i, t) in types.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_type_expr_with_subs(t, type_subs, var_bindings, out);
            }
            out.push(')');
        }
        TypeKind::Array { element, .. } => {
            // Size is a const expression; render as `Array[T]` to avoid
            // pulling in the expression formatter just for diagnostics.
            out.push_str("Array[");
            format_type_expr_with_subs(element, type_subs, var_bindings, out);
            out.push(']');
        }
        TypeKind::Pointer { is_mut, inner } => {
            out.push_str(if *is_mut { "*mut " } else { "*" });
            format_type_expr_with_subs(inner, type_subs, var_bindings, out);
        }
        TypeKind::FnType {
            params,
            return_type,
            effect_spec,
            is_once,
            own_params: _,
        } => {
            out.push_str(if *is_once { "OnceFn(" } else { "Fn(" });
            for (i, p) in params.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_type_expr_with_subs(p, type_subs, var_bindings, out);
            }
            out.push(')');
            if let Some(rt) = return_type {
                out.push_str(" -> ");
                format_type_expr_with_subs(rt, type_subs, var_bindings, out);
            }
            match effect_spec {
                Some(EffectSpec::Polymorphic) => out.push_str(" with _"),
                Some(EffectSpec::Specific(list)) => {
                    let resolved = resolve_effect_list_for_render(list, var_bindings);
                    out.push_str(" with [");
                    out.push_str(&resolved.join(", "));
                    out.push(']');
                }
                None => {}
            }
        }
        TypeKind::Frozen(inner) => {
            out.push_str("frozen ");
            format_type_expr_with_subs(inner, type_subs, var_bindings, out);
        }
        TypeKind::Ref(inner) => {
            out.push_str("ref ");
            format_type_expr_with_subs(inner, type_subs, var_bindings, out);
        }
        TypeKind::MutRef(inner) => {
            out.push_str("mut ref ");
            format_type_expr_with_subs(inner, type_subs, var_bindings, out);
        }
        TypeKind::MutSlice(element) => {
            out.push_str("mut Slice[");
            format_type_expr_with_subs(element, type_subs, var_bindings, out);
            out.push(']');
        }
        TypeKind::Weak(inner) => {
            out.push_str("weak ");
            format_type_expr_with_subs(inner, type_subs, var_bindings, out);
        }
        // `impl Trait` slice 1 stub: render the surface form for
        // diagnostics. Full effect-substitution semantics ship with
        // Phase 8 (see phase-5-diagnostics.md line 391); for slice 1 we
        // emit the trait path, generic args, and any `use_effects`
        // `with` clause verbatim so the diagnostic surface stays
        // legible.
        TypeKind::ImplTrait {
            trait_path,
            args,
            use_effects,
            ..
        } => {
            out.push_str("impl ");
            out.push_str(&trait_path.segments.join("."));
            if !args.is_empty() {
                format_generic_args(args, type_subs, var_bindings, out);
            }
            if let Some(list) = use_effects {
                let resolved = resolve_effect_list_for_render(list, var_bindings);
                out.push_str(" with [");
                out.push_str(&resolved.join(", "));
                out.push(']');
            }
        }
        // `dyn Trait` slice 5 — render the surface form for diagnostics
        // (mirrors the `impl Trait` arm above). Per-method effect
        // substitution lands with Phase 8's dyn-Trait effect checking.
        TypeKind::Dyn {
            trait_path,
            args,
            effects,
            cross_task,
            ..
        } => {
            out.push_str("dyn ");
            out.push_str(&trait_path.segments.join("."));
            if !args.is_empty() {
                format_generic_args(args, type_subs, var_bindings, out);
            }
            if *cross_task {
                out.push_str(" + CrossTask");
            }
            if let Some(list) = effects {
                let resolved = resolve_effect_list_for_render(list, var_bindings);
                out.push_str(" with [");
                out.push_str(&resolved.join(", "));
                out.push(']');
            }
        }
        TypeKind::Unit => out.push_str("()"),
        TypeKind::Error => out.push_str("/* error */"),
    }
}

fn format_generic_args(
    args: &[GenericArg],
    type_subs: &FxHashMap<String, String>,
    var_bindings: &HashMap<String, HashSet<Effect>>,
    out: &mut String,
) {
    out.push('[');
    for (i, a) in args.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        match a {
            GenericArg::Type(t) => format_type_expr_with_subs(t, type_subs, var_bindings, out),
            GenericArg::Const(_) => out.push_str("/* const */"),
            GenericArg::Shape(_) => out.push_str("/* shape */"),
        }
    }
    out.push(']');
}

/// Render an `EffectList` as a sorted vector of `verb(resource)` strings,
/// resolving any `Variable(E)` items via `var_bindings`. Pure / unresolved
/// produces an empty vector (the slot prints as `with []`).
pub(crate) fn resolve_effect_list_for_render(
    list: &EffectList,
    var_bindings: &HashMap<String, HashSet<Effect>>,
) -> Vec<String> {
    let mut effects: Vec<String> = Vec::new();
    for item in &list.items {
        match item {
            EffectItem::Verb(verb) => {
                // B-2026-08-05-18, rendering half: without this a resource-less
                // verb is invisible in the rendered slot, so a diagnostic about
                // a `with panics` slot printed it as empty — which is exactly
                // what made the underlying drop look like "the clause is
                // ignored" rather than "one verb kind is missing".
                if verb.resources.is_empty() {
                    effects.push(format!("{}()", verb_name(&verb.kind)));
                }
                for resource in &verb.resources {
                    effects.push(format!(
                        "{}({})",
                        verb_name(&verb.kind),
                        resource.path.join(".")
                    ));
                }
            }
            EffectItem::Group(name) => effects.push(format!("({name})")),
            EffectItem::Polymorphic => effects.push("_".to_string()),
            EffectItem::Variable(name) => {
                if let Some(set) = var_bindings.get(name) {
                    for e in set {
                        effects.push(e.to_string());
                    }
                } else {
                    // Unbound variable — render the variable name itself.
                    effects.push(name.clone());
                }
            }
        }
    }
    effects.sort();
    effects.dedup();
    effects
}

/// Tarjan's algorithm for finding strongly connected components.
/// Returns SCCs in reverse topological order; each SCC is a Vec of function
/// name symbols. Node visit order and SCC member order both sort by the
/// resolved name text — `Symbol` ordering is mint order, so sorting the
/// symbols themselves would change the (deliberately alphabetical)
/// deterministic processing order the String-keyed version had.
pub(crate) fn tarjan_scc(
    nodes: &FxHashSet<Symbol>,
    graph: &FxHashMap<Symbol, Vec<(Symbol, Span)>>,
    interner: &Interner,
) -> Vec<Vec<Symbol>> {
    struct TarjanState {
        index_counter: usize,
        stack: Vec<Symbol>,
        on_stack: FxHashSet<Symbol>,
        index: FxHashMap<Symbol, usize>,
        lowlink: FxHashMap<Symbol, usize>,
        result: Vec<Vec<Symbol>>,
    }

    fn strongconnect(
        v: Symbol,
        graph: &FxHashMap<Symbol, Vec<(Symbol, Span)>>,
        interner: &Interner,
        state: &mut TarjanState,
    ) {
        let idx = state.index_counter;
        state.index_counter += 1;
        state.index.insert(v, idx);
        state.lowlink.insert(v, idx);
        state.stack.push(v);
        state.on_stack.insert(v);

        if let Some(edges) = graph.get(&v) {
            for &(w, _) in edges {
                if !state.index.contains_key(&w) {
                    strongconnect(w, graph, interner, state);
                    let w_low = state.lowlink[&w];
                    let v_low = state.lowlink[&v];
                    if w_low < v_low {
                        state.lowlink.insert(v, w_low);
                    }
                } else if state.on_stack.contains(&w) {
                    let w_idx = state.index[&w];
                    let v_low = state.lowlink[&v];
                    if w_idx < v_low {
                        state.lowlink.insert(v, w_idx);
                    }
                }
            }
        }

        if state.lowlink[&v] == state.index[&v] {
            let mut scc = Vec::new();
            loop {
                let w = state.stack.pop().unwrap();
                state.on_stack.remove(&w);
                scc.push(w);
                if w == v {
                    break;
                }
            }
            scc.sort_by_cached_key(|s| interner.resolve(*s)); // deterministic ordering
            state.result.push(scc);
        }
    }

    let mut state = TarjanState {
        index_counter: 0,
        stack: Vec::new(),
        on_stack: FxHashSet::default(),
        index: FxHashMap::default(),
        lowlink: FxHashMap::default(),
        result: Vec::new(),
    };

    // Process nodes in sorted (resolved-name) order for determinism
    let mut sorted_nodes: Vec<Symbol> = nodes.iter().copied().collect();
    sorted_nodes.sort_by_cached_key(|s| interner.resolve(*s));

    for node in sorted_nodes {
        if !state.index.contains_key(&node) {
            strongconnect(node, graph, interner, &mut state);
        }
    }

    state.result
}

/// Check if two effect verbs on the SAME resource conflict.
pub(crate) fn effects_conflict(a: &EffectVerbKind, b: &EffectVerbKind) -> bool {
    use EffectVerbKind::*;
    match (a, b) {
        // reads + reads = safe
        (Reads, Reads) => false,
        // reads + writes = conflict
        (Reads, Writes) | (Writes, Reads) => true,
        // writes + writes = conflict
        (Writes, Writes) => true,
        // sends + sends = safe
        (Sends, Sends) => false,
        // sends + receives = safe (full-duplex I/O semantics)
        (Sends, Receives) | (Receives, Sends) => false,
        // receives + receives = safe
        (Receives, Receives) => false,
        // All other combinations: safe (allocates, panics are informational;
        // cross-category like reads+sends are independent concerns)
        _ => false,
    }
}

/// The resource a `with_provider[R](p, f)` call binds, with the extent of
/// `f`, where the call supplies `R` (core semantics §14.4).
pub(crate) fn with_provider_extent(callee: &Expr, args: &[CallArg]) -> Option<(String, Span)> {
    let ExprKind::Index { object, index } = &callee.kind else {
        return None;
    };
    let named = match &object.kind {
        ExprKind::Identifier(n) => n == "with_provider",
        ExprKind::Path { segments, .. } => segments.as_slice() == ["with_provider"],
        _ => false,
    };
    if !named || args.len() != 2 {
        return None;
    }
    let resource = match &index.kind {
        ExprKind::Identifier(n) => n.clone(),
        ExprKind::Path { segments, .. } => segments.last()?.clone(),
        _ => return None,
    };
    Some((resource, args[1].value.span))
}
