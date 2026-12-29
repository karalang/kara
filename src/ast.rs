// src/ast.rs

//! Abstract Syntax Tree definitions for the Kāra language.
//! Every node carries a `Span` for source location tracking.

use crate::token::Span;

/// Three-level visibility per `design.md § Three-level visibility`.
/// Items carry `is_pub: bool` and `is_private: bool`; this enum is the
/// single-value view used by the resolver / typechecker when enforcing
/// cross-module access rules (CR-24 slice 6). Exactly one of the two
/// bools may be true; both false means `Default` (project-internal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    /// Marked `pub` — visible to end users and all project files.
    Pub,
    /// No visibility keyword — project-internal (visible to all files in
    /// the package, not to external consumers).
    Default,
    /// Marked `private` — visible only within the same directory.
    Private,
}

impl Visibility {
    /// Build a Visibility from the two transitional booleans. Callers that
    /// violate the "at most one true" invariant get `Pub` as the safe fallback
    /// — parser validation should have rejected the combination earlier.
    pub fn from_flags(is_pub: bool, is_private: bool) -> Self {
        if is_pub {
            Visibility::Pub
        } else if is_private {
            Visibility::Private
        } else {
            Visibility::Default
        }
    }

    pub fn is_pub(self) -> bool {
        matches!(self, Visibility::Pub)
    }

    pub fn is_private(self) -> bool {
        matches!(self, Visibility::Private)
    }
}

// ── Program ──────────────────────────────────────────────────────

/// Side-table populated by `lowering::lower_program` from the typechecker's
/// `TypeCheckResult.question_conversions`. Maps each `?` expression's span
/// (offset, length as a `(usize, usize)` tuple) to the fully-qualified name
/// of the target error type when a `From`-based conversion must run before
/// propagation. Used by codegen to emit `Target.from(e)` ahead of the early
/// return; see `src/codegen.rs:compile_question`.
pub type QuestionConversionTable = std::collections::HashMap<(usize, usize), String>;

/// Side-table populated by `lowering::lower_program` from the typechecker's
/// `TypeCheckResult.question_ok_payload_types`. Maps each `?` expression's span
/// to the UNWRAPPED Ok/Some payload `TypeExpr`. Codegen's
/// `reconstruct_question_ok_payload` reads it to rebuild a multi-word Ok payload
/// of any shape — including a genuine nested `Option[T]`/`Result[T,E]` payload
/// that the span-colliding `enum_inst_type_exprs` recording can't distinguish
/// from a mistakenly recorded wrapper (B-2026-07-13-19).
pub type QuestionOkPayloadTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Side-table populated by the cli pipeline from `EffectCheckResult`. Maps
/// each callable's canonical name (free fn `name`, assoc/method `Type.method`)
/// to whether its inferred or declared effects include any of the four
/// "side-effect-bearing" verbs — `reads`, `writes`, `sends`, `receives`.
/// Read by codegen at par-branch call sites: a callee marked `false` skips
/// the cooperative cancel-check atomic load; absent or `true` callees fall
/// back to the conservative "always fire" behavior. See design.md
/// § Effect-boundary cooperative cancellation.
pub type CalleeEffectfulTable = std::collections::HashMap<String, bool>;

/// Side-table populated by the cli pipeline from `EffectCheckResult`. Maps
/// each callable's canonical name to whether its effect set carries a
/// `sends(Network)` or `receives(Network)` verb-resource pair — the only
/// effects that route through the network event loop's non-blocking
/// park-and-yield path at v1. Other suspending effects (`Receiver.recv` via
/// `suspends`, custom user `suspends`, future channel waits) stay
/// thread-blocking and are NOT marked. Consumed by the state-machine
/// transform codegen (phase 6 line 26) to identify which functions need
/// the transform, and by codegen at network-effect call sites (phase 6
/// line 17 sub-item 6) to identify which call boundaries lower to "register
/// fd + park + yield" instead of a synchronous call. `Polymorphic` and
/// `PolymorphicWithFixed` declared-effect callees are conservatively marked
/// `true` because a monomorphization may bind their effect parameter to a
/// network-bearing effect; the transform itself reads the resolved
/// monomorphized effect set when deciding to apply.
pub type CalleeNetworkYieldEffectTable = std::collections::HashMap<String, bool>;

/// Side-table mirroring `EffectCheckResult.call_effect_subs` (slice 8aa).
/// Maps a call-expression's `(offset, length)` span key to a per-call-site
/// effect-variable substitution: each entry binds an effect-variable name
/// (the `E` in `with E`) to the set of `(verb, resource)` effects resolved
/// by `compute_call_var_bindings` at that call site. Empty inner set
/// indicates `E` resolved to ⊥ (no effect-bearing Fn-arg slots); absence of
/// an outer entry indicates the call site has no polymorphic-effect
/// callee. Slice 8ab (entry 35) populates this from the effectchecker's
/// `call_effect_subs` field; slice 8y (entry 32) consumes it to gate
/// state-machine emission on whether the resolved per-call effects
/// include any network-yield verb.
///
/// Encoded as a plain `(usize, usize)` key pair (offset + length) so the
/// table stays inkwell-free, matching `MethodCalleeTypesTable`'s
/// discipline (codegen containment invariant). Inner `EffectKey` carries
/// the verb's discriminant index + resource name so it round-trips
/// through codegen without dragging the `Effect` struct's lifetime
/// parameters.
pub type CallEffectSubsTable =
    std::collections::HashMap<(usize, usize), std::collections::HashMap<String, Vec<EffectKey>>>;

/// Plain-data encoding of an `Effect` for cross-phase tables. Mirrors
/// `karac::effectchecker::Effect` but omits the lifetime / `TracedEffect`
/// wrapper so it can be cloned into AST-side tables without dragging
/// effect-checker internals into the codegen layer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EffectKey {
    /// Effect verb's display name (`"reads"`, `"writes"`, `"sends"`,
    /// `"receives"`, `"allocates"`, `"panics"`, `"blocks"`, `"suspends"`).
    pub verb: String,
    /// Resource name (`""` for execution verbs that take no resource).
    pub resource: String,
}

/// Phase 6 line 26 slice 8y: set of callee names whose declared
/// effects are `DeclaredEffects::Polymorphic` only — purely `with E`
/// (or `with _`) with no static fixed portion. Used by codegen's
/// per-mono state-machine gating to decide whether
/// `CallEffectSubsTable` alone is authoritative for the call's
/// resolved-effect classification. See
/// `Program.callee_purely_polymorphic_effects` for the full
/// rationale.
pub type CalleePurelyPolymorphicEffectsSet = std::collections::HashSet<String>;

/// One yield-point entry within a network-boundary function: the call site
/// where execution suspends pending I/O readiness, paired with the
/// resolved callee key (`Identifier(name) → name`, two-segment
/// `Type.method` Path → joined, `MethodCall` resolved via
/// `TypeCheckResult.method_callee_types`). The state-machine transform
/// (phase 6 line 26) consumes the per-function vector to size the state
/// struct (one tag per yield point), and the codegen lowering pass
/// consumes the per-yield-point callee key to identify which network
/// runtime FFI helper to call at each yield site.
#[derive(Debug, Clone)]
pub struct YieldPoint {
    /// Resolved callee key — same shape as `CalleeNetworkYieldEffectTable`
    /// keys (`name`, `Type.method`). The state-machine transform looks
    /// this up to determine the parking convention at the call boundary.
    pub callee: String,
    /// Span of the call expression (the `MethodCall` or `Call` node, not
    /// the callee identifier). Used to thread debugger metadata through
    /// the state-machine transform — `WaitTarget.NetworkIo` per the
    /// debugger contract carries this span so `list_tasks()` can show
    /// the source-level yield site, identical to a thread-blocking
    /// syscall's stack frame.
    pub span: Span,
    /// V1 conservative over-approximation of the locals that the
    /// state-machine transform must preserve across this suspension —
    /// every binding lexically in scope at the yield site (function
    /// parameters + every `let` / `let-else` / `for`-loop / pattern
    /// binding introduced earlier in source order that hasn't gone out
    /// of scope). Names are listed in introduction order — params first
    /// (left-to-right), then per-block let-binding sequence. The
    /// captures-union packed-across-non-overlapping-live-ranges
    /// optimization (per design.md § State-Machine Transform) is a later
    /// refinement; v1 codegen packs every entry unconditionally.
    /// Closures are NOT descended into during the walk — a yield point
    /// inside a closure body is the closure's own state machine, not
    /// the enclosing function's. Empty when slice 3 hasn't run (e.g.
    /// before phase 6 line 26 slice 3's pipeline pass).
    pub captured_locals: Vec<String>,
}

/// Side-table populated by the cli pipeline after `EffectCheckResult` and
/// `CalleeNetworkYieldEffectTable` are available. Maps each
/// network-boundary function's canonical name to the ordered list of
/// yield points within its body (in source-traversal order). Functions
/// without any yield-point calls — even network-boundary ones reaching the
/// classification through their own emitted `sends(Network)` /
/// `receives(Network)` effect at the FFI primitive layer rather than via
/// a sub-call — have no entry. Consumed by:
///   - the state-machine transform codegen (phase 6 line 26) — one state
///     per entry sizes the function's poll-function switch arm count;
///   - the live-range pass that computes the captured-locals union per
///     yield point — needs the yield-point spans to define the
///     suspension-boundary set.
pub type YieldPointsTable = std::collections::HashMap<String, Vec<YieldPoint>>;

/// One field in a network-boundary function's state struct: a binding
/// from the function body (parameter, `let`, pattern binding) that the
/// state-machine transform must preserve across at least one of the
/// function's yield points. Slice 4 of phase 6 line 26: the v1 layout
/// is the union of every yield point's captured-locals set, in
/// source-introduction order, with no overlap optimization.
#[derive(Debug, Clone)]
pub struct StateStructField {
    /// Source-level binding name (matches the names in
    /// `YieldPoint.captured_locals`).
    pub name: String,
    /// Surface type name as recorded by the typechecker's
    /// `pattern_binding_types` map at this binding's pattern span.
    /// `None` when the typechecker did not record a name there: at v1
    /// this covers primitive-typed bindings (`i64`/`bool`/`u8`/...),
    /// anonymous-tuple shapes the recorder skips, and bindings whose
    /// pattern span was not threaded into `pattern_binding_types`
    /// (e.g. `let-uninit` and slice-pattern rest bindings — neither
    /// passes through `bind_pattern_types`). Codegen consults this
    /// name plus the sibling `pattern_binding_inner_types` table to
    /// materialize the LLVM shape; `None` entries fall through to the
    /// existing primitive-sizing path.
    pub type_name: Option<String>,
}

/// State-struct layout synthesized per network-boundary function. The
/// `fields` list is the union of every yield point's captured-locals
/// set within the function body, in source-introduction order
/// (parameters first left-to-right, then per-block let-binding sequence;
/// the first occurrence of a name across yield points fixes its
/// position). Slice 4 of phase 6 line 26 produces this conservative
/// over-approximation layout; a later slice may refine to per-yield
/// non-overlapping live ranges per design.md § State-Machine Transform.
#[derive(Debug, Clone)]
pub struct StateStructLayout {
    pub fields: Vec<StateStructField>,
}

/// Side-table populated by the cli pipeline after `Program.yield_points`
/// is built. Maps each network-boundary function with at least one
/// concrete yield point in its body to a `StateStructLayout`. Functions
/// classified network-boundary by Polymorphic declared-effect candidacy
/// without any actual sub-call yield points (FFI-primitive-emitting
/// shape) have no entry — matches `YieldPointsTable`'s presence rule.
/// Consumed by the state-machine transform codegen to size and lower
/// the state struct one-per-function-instantiation.
pub type StateStructLayoutTable = std::collections::HashMap<String, StateStructLayout>;

/// Side-table populated by the lowering pass from the typechecker's
/// `expr_types` map. Maps each `MethodCall` expression's span to the
/// canonical `Type.method` callee key — the same shape used in
/// `CalleeEffectfulTable`. Codegen consults this table at method-call
/// sites in par branches so the cooperative cancel-check narrowing
/// applies to instance methods, not just free-function / `Type.assoc`
/// calls.
pub type MethodCalleeTypesTable = std::collections::HashMap<(usize, usize), String>;

/// B-2026-08-13-8. For a method call whose `(type-head, method)` pair has more
/// than one non-generic impl, the RESOLVED impl's qualified dispatch type
/// segment (`Vec[i64]`, `Map[String, i64]`) — the string that replaces the head
/// name in that call's `Type.method` dispatch key.
///
/// Keyed by `(MethodCall span, method name)` rather than by span alone. The
/// parser sets `MethodCall.span == receiver.span`, so in `recv.inner().outer()`
/// both links share one span; the sibling tables live with that by re-checking
/// the method segment after the fact, but this one carries the method name IN
/// the key so an inner link can never be read as the outer call's answer.
///
/// Empty for every program with no colliding impl group, which is nearly all of
/// them — the qualified name is minted only where the head name has stopped
/// being an identity.
pub type MethodImplDispatchTable = std::collections::HashMap<((usize, usize), String), String>;

/// Side-table populated by the lowering pass from the typechecker's
/// `optional_chain_lowering` map. Maps each `?.` expression's span to the
/// pair `(payload, member)`: the receiver `Option`'s inner `T`, and the type
/// the projected member has BEFORE flattening.
///
/// B-2026-08-17-28 — codegen lowers `a?.f` to the `match` it stands for and
/// needs both. The payload types the synthesized `Some(<binding>)` pattern;
/// the member type decides the arm body, since `?.` FLATTENS an already-
/// `Option` member (`a?.city` is `Option[City]`, not `Option[Option[City]]`)
/// and wraps anything else. Neither is recoverable from the LLVM types alone.
pub type OptionalChainLoweringTable =
    std::collections::HashMap<((usize, usize), String), (TypeExpr, TypeExpr)>;

/// Side-table populated by the lowering pass from the typechecker's
/// `method_unwrap_inner_types` map. Maps each `unwrap`/`expect`/`is_*`
/// `MethodCall` expression's span to the inner `T` (for `Option[T]`) or
/// success-`T` (for `Result[T, E]`) `TypeExpr`. Codegen consults this
/// table in the `compile_method_call` arm for those methods to know
/// the LLVM shape of the value to reconstitute from the Option/Result
/// payload words.
pub type MethodUnwrapInnerTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Side-table populated by the lowering pass from the typechecker's
/// `temp_recv_elem_types` map. Maps each fresh-temp `Vec`/`VecDeque` receiver
/// read-method (`get`/`first`/`last`/`get_unchecked`/`contains`) `MethodCall`
/// span to the receiver's scalar element `TypeExpr`. Codegen consults it to
/// materialize the temp + register the element type before re-dispatching
/// through `compile_vec_method` (general-owned-temp-tracking spike, slice 3b).
pub type TempRecvElemTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// The runtime discriminant surface of ONE C-LIKE (payload-free) enum.
/// Populated by the typechecker (`TypeCheckResult::enum_discriminants`) and
/// forwarded here by the lowering pass so codegen can read it. B-2026-08-21-10;
/// see the typechecker field's doc for why the values are folded once rather
/// than per backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumDiscriminants {
    /// The EFFECTIVE repr type name — the declared `#[repr(intN)]` head, or
    /// the spec's conservative `u32` when none is declared.
    pub repr: String,
    /// Whether `repr` came from an actual `#[repr(intN)]` declaration rather
    /// than the default. The two are otherwise indistinguishable for a
    /// `#[repr(u32)]` enum, and the distinction is load-bearing: design.md
    /// § Enum Discriminant Runtime Surface withholds the auto-generated
    /// `TryFrom[intN]` from enums without a declared `#[repr]`, because their
    /// compiler-chosen discriminant space is not stable across versions
    /// (B-2026-08-21-26). `.discriminant()` is NOT gated on this — the spec
    /// grants it to every C-like enum and only notes the weaker guarantee.
    pub repr_declared: bool,
    /// Declared `#[repr(C)]`: the tag is C's `int` (design.md §15).
    pub repr_c: bool,
    /// `(variant name, declared value)` in declaration order.
    pub values: Vec<(String, i64)>,
}

/// Every C-like enum's discriminant surface, keyed by enum name.
pub type EnumDiscriminantTable = std::collections::HashMap<String, EnumDiscriminants>;

/// Side-table populated by the lowering pass from the typechecker's
/// `index_recv_vec_types` map. Maps the span of an `Index` RECEIVER that is a
/// `Vec`/`VecDeque`-returning `MethodCall` (`v.clone()[1]`,
/// `nums[1..3].to_vec()[0]`) to the receiver's whole `Vec[T]` `TypeExpr`.
/// Codegen consults it to materialize the nameless temporary into a synth Vec
/// local and lower the index through the identifier-keyed path
/// (B-2026-08-14-38).
pub type IndexRecvVecTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Side-table populated by the lowering pass from the typechecker's
/// `iter_terminal_elem_types` map. Maps each numeric `Iterator.sum()` /
/// `Iterator.reduce(f)` terminal `MethodCall` span to the yielded element
/// `TypeExpr`. Codegen seeds the fused loop's accumulator with a width-correct
/// `(0 as <elem>)` zero (B-2026-07-11-19).
pub type IterTerminalElemTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Side-table populated by the lowering pass from the typechecker's
/// `iter_terminal_acc_types` map. Maps each `Iterator.fold(init, f)` terminal
/// `MethodCall` span to the accumulator `TypeExpr`. Codegen stamps it as the
/// type annotation on the synthetic accumulator `let`, so a heap accumulator
/// registers as a tracked `String`/`Vec` and its move-machinery fires
/// (B-2026-07-13-18).
pub type IterTerminalAccTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Sibling of `TempRecvElemTypesTable` for `Map`/`Set` fresh-temp receivers
/// (`make_map().get(k)`, `make_set().contains(x)`): `MethodCall` span → the
/// receiver's whole `Map[K, V]` / `Set[T]` `TypeExpr`. Codegen materializes the
/// handle, registers K/V (or elem) for the redispatch through
/// `compile_map_method` / `compile_set_method`, and drop-tracks the handle
/// (`FreeMapHandle`) (general-owned-temp-tracking spike, slice 3d).
pub type TempRecvMapSetTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Side-table populated by the lowering pass from the typechecker's
/// `channel_elem_types` map. Maps each `Sender.send` / `Receiver.recv` /
/// `Receiver.try_recv` `MethodCall` expression's span to the channel
/// element `T` `TypeExpr`. Codegen consults it in the channel-op arm of
/// `compile_method_call` to size the type-erased `karac_runtime_channel_*`
/// transfer (`elem_size`) and to shape the `recv`/`try_recv` out slot. The
/// element type is statically known at each op site (the typed receiver)
/// but NOT at `Channel.new()`, so it travels per call site, not on the
/// channel handle.
pub type ChannelElemTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Set by the lowering pass from `TypeCheckResult.stats_elem_types`. Maps a
/// `Stats.<fn>(xs, …)` Call span to the slice's element `TypeExpr` (`i64` or
/// `f64` — S5, the non-f64 element axis). Codegen reads it to pick the
/// reduction's element LLVM type; a missing entry defaults to `f64`.
pub type StatsElemTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Set by the lowering pass from `TypeCheckResult.gpu_dispatch_wgsl`. Maps a
/// `gpu.dispatch(kernel, buffer)` kernel-argument span to the WGSL compute
/// shader the typechecker generated from the `#[gpu]` kernel (spike slice-0c).
/// Codegen reads it to bake the shader constant and call the runtime GPU
/// dispatch symbol; the `ast`-importing `gpu_wgsl` emitter runs in the
/// typechecker so `codegen.rs` stays free of AST-shape lowering (the
/// codegen-containment invariant).
pub type GpuDispatchWgslTable = std::collections::HashMap<(usize, usize), String>;

/// Set by the lowering pass from `TypeCheckResult.gpu_resident_field`. Maps a
/// `gpu.<reduce>(buf.field)` argument span to `(struct name, field name)` —
/// the marker that this reduction reads a buffer already RESIDENT on the
/// device rather than a host `Vec` (GPU-SLIP-4b-3).
///
/// A NAME, not a physical offset, on purpose: resolving `field` to its
/// `(group, stride, offset)` needs the `SoaLayout` for the struct, which is
/// codegen state. Codegen is also where the identical descriptors are already
/// computed for `gpu.upload` and the resident `gpu.dispatch`, so keeping the
/// resolution there keeps ONE layout authority rather than two that can drift
/// — a buffer uploaded under one grouping and reduced under another would
/// silently read the wrong field.
pub type GpuResidentFieldTable = std::collections::HashMap<(usize, usize), (String, String, bool)>;

/// Set by the lowering pass from `TypeCheckResult.gpu_reduce_int_elems`. Maps
/// a `gpu.<reduce>(buffer)` BUFFER-argument span to its INTEGER element
/// spelling (`"i32"` / `"u32"`); float buffers have no entry.
///
/// Codegen cannot re-derive this: a `Vec`'s data pointer is opaque at the LLVM
/// level, so nothing in the emitted types distinguishes `Vec[i32]` from
/// `Vec[u32]` from `Vec[f32]` at the call site. It decides two things that are
/// not performance questions:
///
///  * WHICH runtime entry point — the integer one can TRAP on overflow, so a
///    float buffer routed to it (or vice versa) is the wrong ABI outright;
///  * whether the 32-bit result ZERO- or SIGN-extends into Kāra's i64 carrier.
///    A `u32` at or above 2^31 sign-extends to a negative i64, which is a
///    plausible wrong number rather than a crash — precisely the failure mode
///    this family exists to avoid.
///
/// The spelling rather than a bool because the second decision needs three
/// states, and because a future `i64`/`u64` element would slot in without
/// re-shaping the table.
pub type GpuReduceIntElemsTable = std::collections::HashMap<(usize, usize), String>;

/// `TaskHandle[T].join()` MethodCall span → the result type `T`. Lets codegen
/// size the join out-slot and the cross-task result memcpy for a non-scalar
/// `T` (a `Vec`/`String`/struct return from `spawn`); without it the join
/// defaults to reading `i64`-shaped bytes and a heap return comes back as
/// garbage. Same `(offset, length)` keying as [`ChannelElemTypesTable`].
pub type TaskJoinReturnTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Side-table populated by the lowering pass from `TypeCheckResult.expr_types`:
/// for every expression whose Kāra type is a borrow (`ref T` / `mut ref T`),
/// the inner `T` as a `TypeExpr`. Lets codegen learn that a call result
/// (free-fn or method) is a borrow — keyed by the expression's span — so it
/// binds the result as a ref-local (deref on use) instead of as a value.
/// The method-ref half of B-2026-06-07-5 (free-fn calls use
/// `fn_ref_return_inner`; method calls have no static name to key, so they
/// route through this span table). Empty unless the lowering pass ran.
pub type RefReturnInnerTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Side-table populated by the lowering pass from `TypeCheckResult.expr_types`:
/// for every expression whose Kāra type is a built-in `Option[T]` /
/// `Result[T, E]`, the full `Option`/`Result` `TypeExpr` keyed by the
/// expression's span `(offset, length)`. Lets codegen render an Option/Result
/// *call result* (`f"{cache.get(1)}"`, `println(opt_fn())`) via its concrete
/// per-payload Display fn — the variable case keys off `var_option_payload_te`
/// / `var_result_payload_te` (populated at the `let` binding), but a bare call
/// expression has no variable name, so it needs a span-addressed lookup. The
/// call-result half of B-2026-07-08-9; codegen splits the payload and applies
/// the same inline-displayable guard the variable case does. Empty unless the
/// lowering pass ran.
pub type DisplayOptionResultTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Side-table populated by the lowering pass from `TypeCheckResult.expr_types`:
/// the full anonymous-tuple `TypeExpr` of every tuple-typed expression, keyed
/// by span. Lets codegen render a WHOLE tuple value in an f-string / `println`
/// (`f"{t}"` where `t: (i64, i64)`) via `emit_tuple_display_fn`, matching the
/// interpreter's `(a, b)` format — the last codegen-vs-interpreter Display
/// divergence (B-2026-07-18-14). Span-keyed so it covers both a tuple variable
/// and a tuple call-result uniformly. Empty unless the lowering pass ran.
pub type DisplayTupleTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Set by the lowering pass from `TypeCheckResult.expr_types`: the full
/// `TypeExpr` of every expression whose type is a GENERIC user enum
/// (`MyOpt[i64]`), keyed by span.
///
/// Codegen renders a user enum through a Display fn synthesized from the
/// enum's DECLARATION, which for a generic enum carries bare type parameters;
/// B-2026-08-19-28 made that synthesizer take the concrete arguments, and this
/// is how the DIRECT `println(e)` / `f"{e}"` / `e.to_string()` spellings supply
/// them. Without it those panicked the compiler with `type_name 'T' not yet
/// supported` (B-2026-08-19-30). Span-keyed so a binding and a call result are
/// handled uniformly, exactly as the Option/Result and tuple tables are.
///
/// `Option` / `Result` are excluded — they have their own dedicated table and
/// renderer — as are non-generic enums, which never needed substitution.
pub type DisplayGenericEnumTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Span → ELEMENT `TypeExpr` of every `Vec[T]`-typed expression. Lets codegen
/// render a Vec that has no variable name to key on — a fresh literal
/// (`println(vec![1, 2])`), a call result (`println(t.shape())`) — through the
/// same per-element Display fn the identifier path uses. The variable case is
/// name-addressed (`var_elem_type_exprs`, set at the `let` binding); this is
/// its span-addressed sibling, exactly as `display_option_result_types` is for
/// `var_option_payload_te` (B-2026-07-28-12).
pub type DisplayVecTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Span → the WHOLE `Array[T, N]` `TypeExpr` of every array-typed expression.
/// The array sibling of [`DisplayVecTypesTable`], carrying the full type rather
/// than the element alone because an array's identity includes its extent and
/// the renderer needs both.
///
/// Codegen had no depth-0 array Display at all, and the failure was silent:
/// `f"{a}"` on an `Array[i64, 3]` printed `1` (the first element) and
/// `println(a)` printed nothing, while an `Array[String, 2]` printed its first
/// element's raw data POINTER. The nested spellings panicked the compiler
/// instead, which is the loud half of the same gap (B-2026-08-31-19).
pub type DisplayArrayTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// The `Slice[T]` sibling of [`DisplayVecTypesTable`], carrying the ELEMENT
/// type — a slice's length is a runtime field, so unlike the array table there
/// is no extent to forward. Lets a depth-0 `f"{s}"` / `println(s)` render a
/// slice instead of refusing (B-2026-08-31-25). Mutability is not recorded:
/// `Slice[T]` and `mut Slice[T]` render identically.
pub type DisplaySliceTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;
/// B-2026-08-14-31 — the `(key, value)` `TypeExpr`s of every `Map`-family
/// expression, keyed by span, so a non-identifier Map renders like a bound one
/// instead of falling through to the value-kind arms and printing its control
/// pointer. The `Set` sibling is [`DisplayVecTypesTable`]-shaped (one element
/// type) and reuses that alias.
pub type DisplayMapTypesTable = std::collections::HashMap<(usize, usize), (TypeExpr, TypeExpr)>;

/// Side-table populated by the lowering pass from `TypeCheckResult.expr_types`:
/// for every expression whose Kāra type is a function type (`Fn(...)` /
/// `OnceFn(...)`), maps its span `(offset, length)` to the equivalent `FnType`
/// `TypeExpr`. Lets codegen recover a first-class fn value's signature from the
/// expression alone — e.g. an un-annotated `let g = h.f;` / `let g = v[0];`
/// reading a `Fn(..)`-typed struct field or `Vec` element — so the binding can
/// be registered in `closure_fn_types` for indirect calls (B-2026-06-21-3).
pub type FnValueTypedExprsTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Side-table populated by the lowering pass from
/// `TypeCheckResult.call_type_subs`: for every generic call site, maps the
/// call expression's span `(offset, length)` to the resolved
/// `{ formal-generic-param-name -> concrete-type-name }` substitution the
/// typechecker inferred (e.g. `head(a)` where `a: Vec[i64]` records
/// `{ "T" -> "i64" }`). Codegen's `compile_generic_call` consumes this to
/// bind type params the LLVM-type-based `infer_type_args` can't recover —
/// notably a container element type (`ref Vec[T]`), whose `{ptr,len,cap}`
/// LLVM shape is element-erased, so two element-type instantiations would
/// otherwise collide into one monomorph (B-2026-07-02-41). The concrete
/// name is resolved through the active `type_subst` at the call site, so a
/// nested generic call inside a monomorph (`"T"`) flattens to the outer
/// binding.
pub type CallTypeSubsTable =
    std::collections::HashMap<(usize, usize), std::collections::HashMap<String, String>>;

/// Element-aware sibling of [`CallTypeSubsTable`]: the FULL resolved
/// `TypeExpr` each generic param was bound to at a call site, where
/// `call_type_subs` keeps only a NAME.
///
/// The name channel is lossy in two different ways and both are observable.
/// A nested-generic concrete reduces to its HEAD (`T = Vec[i64]` records
/// `"Vec"`, element dropped), and a NAMELESS type argument records nothing at
/// all (`T = Array[i64, 2]`, `Slice[i64]`, a tuple). So a monomorph body that
/// resolves `T` symbolically saw either half a type or none — which is what
/// left an `Option[T]` payload unrenderable inside `fn f[T: Display](x:
/// Option[T])` while every concrete spelling of the same `Option` rendered
/// fine (B-2026-08-31-39).
///
/// Built from the same solver solutions as `call_type_subs`, via
/// `type_to_type_expr`. A solution that is itself a bare type PARAM is
/// deliberately omitted: it names no type, and the name channel already
/// flattens those through the caller's active substitution.
pub type CallTypeSubsTeTable =
    std::collections::HashMap<(usize, usize), std::collections::HashMap<String, TypeExpr>>;

/// Side-table populated by the lowering pass from the typechecker's
/// `pattern_binding_types` map. Maps each pattern-binding's span (offset,
/// length) to the canonical surface type name (e.g. `"MyError"`). Used by
/// codegen at match-arm bind sites: when binding a tuple-variant payload
/// to a name whose surface type is a struct, codegen reconstitutes the
/// struct value from the i64 payload word so subsequent `.field` access
/// dispatches through the right struct shape.
pub type PatternBindingTypesTable = std::collections::HashMap<(usize, usize), String>;

/// Sibling to `PatternBindingTypesTable`: maps each pattern-binding's span
/// `(offset, length)` to the inner element `TypeExpr` for `Vec[T]` /
/// `Slice[T]` bindings only. Populated by the lowering pass from the
/// typechecker's `pattern_binding_inner_types` map. Consumed by codegen at
/// `bind_pattern_values` to register `vec_elem_types` / `slice_elem_types`
/// under the binding's variable name, so direct method dispatch on a
/// pattern-bound collection payload (`xs.len()` / `xs[0]` / `xs.push(...)`)
/// routes through the right element-typed path. PB sibling slice
/// (2026-05-09).
pub type PatternBindingInnerTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Side-table populated by the lowering pass from the typechecker's
/// `expr_types` map: for every expression that produces a heap-owning
/// *temporary* — a `Vec`/`VecDeque`/`String`, a `Map`/`Set` handle, or a
/// shared-struct RC box — maps `(span.offset, span.length)` to that
/// expression's surface `TypeExpr`. Codegen's `materialize_owned_temp`
/// keys this by span to reconstruct the scope-exit cleanup for an
/// *unnamed* temporary: the element type that closes the `Vec` nested-heap
/// leak, the key/val classification a `Map` handle needs, or the heap
/// layout an RC box needs — none of which is recoverable from the LLVM
/// value alone (a `Map` handle and an RC box are both plain pointers).
/// Mirrors the existing TypeExpr-valued hint tables (e.g.
/// [`PatternBindingInnerTypesTable`]) so codegen stays free of a full
/// `TypeCheckResult` dependency (codegen containment, CLAUDE.md). See
/// `docs/spikes/general-owned-temp-tracking.md` (slice 2).
pub type OwnedTempDropsTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Side-table populated by the lowering pass from the typechecker's
/// `expr_types` map: for every expression whose Kāra type is a raw pointer
/// (`Type::Pointer { inner, .. }` — `*const T` / `*mut T`), maps
/// `(span.offset, span.length)` to the pointee's surface `TypeExpr`. Codegen's
/// unary-deref arm keys this by the *operand* span to decide whether `*p` must
/// emit a real `load` of the pointee (raw pointer — the operand value is the
/// address itself) versus the no-op pass-through that already suffices for
/// `ref T` / `mut ref T` (whose `load_variable` two-step deref has already
/// produced the inner value). A missing entry degrades to the pass-through
/// path, which stays correct for references. Mirrors the other TypeExpr-valued
/// hint tables (e.g. [`OwnedTempDropsTable`]) so codegen stays free of a full
/// `TypeCheckResult` dependency (codegen containment, CLAUDE.md).
pub type RawPointerPointeeTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Side-table populated by the lowering pass from the typechecker's
/// `expr_types` map: for every expression whose Kāra type is a *generic*
/// `Named` type instantiation (`Type::Named { name, args }` with non-empty
/// `args` — e.g. `Option[String]`, `Result[i64, AllocError]`), maps
/// `(span.offset, span.length)` to that expression's fully-instantiated
/// surface `TypeExpr`. Codegen's heap-payload enum `==` consumer
/// (`compile_enum_eq`) keys this by operand span to recover the concrete
/// type argument a generic enum's variant payload was instantiated with —
/// the bare `var_type_names` entry is only `"Option"`, losing the `[String]`
/// that decides whether the `Some` payload compares by content (String/Vec)
/// or by word (scalar). A missing entry simply degrades to the word-wise
/// path (sound for scalar/unit enums); it never introduces a miscompile.
/// Mirrors the other TypeExpr-valued hint tables (e.g.
/// [`OwnedTempDropsTable`]) so codegen stays free of a full
/// `TypeCheckResult` dependency (codegen containment, CLAUDE.md).
pub type EnumInstTypeExprsTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Side-table populated by the lowering pass from the typechecker's
/// `expr_types` map: the set of `(span.offset, span.length)` keys for every
/// expression whose Kāra type is `String`. Codegen consults this to
/// distinguish `String` from `Vec[T]` and other 3-word `{ptr, len, cap}`
/// types — they share the LLVM struct shape, so the value alone isn't
/// enough. First consumer: `emit_sort_by_key_inline_thunk` dispatches to a
/// `karac_string_cmp` arm when the key body's span lives in this set.
/// Reusable for any other codegen path that needs the same disambiguation
/// without taking a full `TypeCheckResult` dependency.
pub type StringTypedExprsTable = std::collections::HashSet<(usize, usize)>;

/// Spans of every expression whose typechecked type is `Iterator[..]`.
/// Codegen uses this as the SOUND gate for materializing a `let it =
/// <chain>` iterator binding (B-2026-07-11-19): only an expression the
/// typechecker actually typed `Iterator` is inlined, so an `.iter()` that
/// returns a real collection (`Column.iter() -> Vec[Option[T]]`, the eager
/// `chars()`/`bytes()` materializations) is never mis-intercepted. Sibling of
/// `StringTypedExprsTable`; same key shape.
pub type IteratorTypedExprsTable = std::collections::HashSet<(usize, usize)>;

/// Plain-data record describing a `Tensor[T, Shape]`-typed expression for
/// codegen (phase-11 numerical stdlib). `elem` is the element type as an
/// AST `TypeExpr` (codegen lowers it via `llvm_type_for_type_expr`);
/// `dims` has one entry per static-rank dim — `Some(n)` when the dim is a
/// concrete literal in the type (codegen may fold strides / elide bounds
/// checks), `None` when it is `?` / a dim param / an unresolved dim
/// metavariable (codegen reads the dim from the tensor value's header at
/// runtime — the header is always authoritative). Plain data only: the
/// codegen-containment invariant (CLAUDE.md § Architecture) forbids LLVM
/// types in upstream-phase outputs.
#[derive(Debug, Clone)]
pub struct TensorTypeInfo {
    pub elem: TypeExpr,
    pub dims: Vec<Option<i64>>,
}

/// Side-table populated by the lowering pass from the typechecker's
/// `expr_types` map: for every expression whose Kāra type is
/// `Tensor[T, Shape]` with a statically-known rank (a concrete
/// `Type::Shape` carrying no `...` splice), maps `(span.offset,
/// span.length)` to its [`TensorTypeInfo`]. Codegen consumes this to
/// learn a tensor expression's element type and static dims — at
/// `Tensor.from(...)` construction sites, let-binding registration for
/// unannotated tensor bindings, and indexing on non-identifier
/// receivers. Splice-bearing / bare-param shapes are deliberately
/// absent: their rank isn't statically known, and the only operations
/// the typechecker admits on them (`shape()` / `rank()`) read the
/// tensor value's runtime header instead.
pub type TensorTypedExprsTable = std::collections::HashMap<(usize, usize), TensorTypeInfo>;

/// Plain-data element type of a `Column[T]`-typed expression (phase-11
/// data-science stdlib, Arrow commitment Q5). The codegen-containment
/// invariant (CLAUDE.md § Architecture) forbids LLVM types in
/// upstream-phase outputs, so this carries the element `TypeExpr` only;
/// codegen lowers it to an LLVM type at consumption sites. `Column` is
/// always 1-D with a runtime length, so there is no shape/dims payload
/// (unlike [`TensorTypeInfo`]).
#[derive(Debug, Clone)]
pub struct ColumnTypeInfo {
    pub elem: TypeExpr,
}

/// Side-table populated by the lowering pass from the typechecker's
/// `expr_types` map: for every expression whose Kāra type is
/// `Column[T]`, maps `(span.offset, span.length)` to its
/// [`ColumnTypeInfo`]. Codegen consumes this to learn a column
/// expression's element type at construction sites and at let-binding
/// registration for unannotated column bindings (column-returning
/// calls / transforms).
pub type ColumnTypedExprsTable = std::collections::HashMap<(usize, usize), ColumnTypeInfo>;

/// Side-table populated by the lowering pass from the typechecker's
/// `expr_types` map: the set of `(span.offset, span.length)` keys for every
/// expression whose Kāra type is a `Vector[T, N]` with an **unsigned-integer**
/// element. The LLVM `<N x iX>` lane type is signless, so codegen can't
/// recover element signedness from the value alone; this set lets the SIMD
/// reduce / compare paths pick the unsigned predicate (`ult`/`ugt`) over the
/// signed default (`slt`/`sgt`). Sibling to `StringTypedExprsTable` — same
/// presence-as-signal, no per-span payload needed. First consumer:
/// `compile_vector_method`'s `reduce_min`/`reduce_max` arm, keyed by the
/// receiver-vector expression's span. Shared infra for the slice-3 mask
/// comparisons (phase-7 line 302).
pub type UnsignedVectorExprsTable = std::collections::HashSet<(usize, usize)>;
/// Spans of every expression whose Kāra type is a narrow UNSIGNED integer.
/// See [`Program::unsigned_int_exprs`].
pub type UnsignedIntExprsTable = std::collections::HashSet<(usize, usize)>;

/// Spans of `Vector[T, N]` instance-method calls. See
/// [`Program::vector_method_call_spans`].
pub type VectorMethodCallSpansTable = std::collections::HashSet<(usize, usize)>;

/// Spans of every expression whose Kāra type is a `Vector[T, N]`, whatever
/// its element type. See [`Program::vector_typed_exprs`].
pub type VectorTypedExprsTable = std::collections::HashSet<(usize, usize)>;

/// Side-table populated by the lowering pass from the typechecker's
/// `expr_types` map: for every expression whose Kāra type is a `Named`
/// struct (`Type::Named { name, .. }`), maps `(span.offset, span.length)`
/// to the canonical struct name. Sibling to `StringTypedExprsTable` but
/// expanded with a per-span value because the codegen consumer needs the
/// struct name to look up its field-type table. First consumer:
/// `emit_sort_by_key_inline_thunk` dispatches struct-typed keys
/// (`sort_by_key(|item| item)` where `item: MyStruct`) to a field-by-field
/// lex cascade that picks the right per-field comparator (int / String)
/// via `Codegen.struct_field_type_names`.
pub type ExprStructTypeNamesTable = std::collections::HashMap<(usize, usize), String>;

/// Side-table populated by the lowering pass: for every expression whose
/// Kāra type is a struct (or shared struct) with a user-supplied
/// `impl Ord for T` (rather than `#[derive(Ord)]`), maps
/// `(span.offset, span.length)` to the canonical callee key
/// (`"Type.cmp"`). `sort_by_key`'s codegen consults this map before the
/// field-by-field derive cascade, so a user impl can encode arbitrary
/// logic (reverse order, custom tiebreaks) the cascade can't reproduce.
pub type UserOrdTypedExprsTable = std::collections::HashMap<(usize, usize), String>;

/// Surface `TypeExpr` for every expression whose Kāra type is one of the three
/// SEQUENCE shapes — `Vec[T]`, `Slice[T]` (incl. `mut Slice[T]`) and
/// `Array[T, N]` — keyed by `(span.offset, span.length)`. The operand oracle
/// for the bare `==` / `!=` intercept in codegen (B-2026-08-27-10 for `Vec`,
/// B-2026-08-27-24 / -25 for the two siblings).
///
/// The FULL type is recorded, not just the element, because the three shapes
/// need three different comparators and codegen cannot tell them apart from
/// the LLVM value alone: a `Vec` arrives as a 3-field struct that is
/// indistinguishable from a `String`, a `Slice` as a bare `ptr` that is
/// indistinguishable from a `shared struct` handle, and only `Array` has a
/// self-describing `[N x T]` shape. Dispatching on the recorded surface type
/// is what makes the intercept safe to place ahead of `compile_binop`.
///
/// A `ref Vec[T]` / `mut ref Vec[T]` operand records the SAME type as an owned
/// one: the typechecker's `Eq` arm auto-derefs both sides
/// (`strip_refs_for_compare`) before it decides the comparison is legal, so
/// the two shapes are one case at the operator and must be one case here.
/// This is deliberately NOT folded into `OwnedTempDropsTable`, which carries
/// the same `Vec` entries for owned expressions only: that table drives
/// scope-exit drops, and teaching it about borrows would free a buffer the
/// borrow does not own.
pub type SeqEqOperandTypesTable = std::collections::HashMap<(usize, usize), TypeExpr>;

/// Borrow form for a pattern binding under a `ref` / `mut ref` scrutinee.
/// `Ref` corresponds to a `ref T` scrutinee mode; `MutRef` to `mut ref T`.
/// Owned bindings have no entry in `PatternBindingBorrowModesTable` —
/// presence-as-signal lets the codegen short-circuit in the common case.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum PatternBindingBorrow {
    Ref,
    MutRef,
}

/// Per-pattern-binding borrow mode populated by the typechecker's
/// `check_pattern_against` walk and forwarded by the lowering pass for
/// codegen to consult. Codegen consumes this at every leaf binding site
/// (plain `Binding`, struct shorthand fields, slice rest bindings,
/// `@`-bindings) to wrap the binding in a "ref shim" — an extra alloca
/// holding a pointer to the value alloca, registered in `ref_params` —
/// so call sites that take a `ref T` / `mut ref T` parameter receive
/// the right ABI shape rather than the raw value. Mirrors the
/// typechecker's `ScrutineeMode::wrap_binding_ty` rule for the codegen
/// surface — design.md § Match Arm Binding Modes.
pub type PatternBindingBorrowModesTable =
    std::collections::HashMap<(usize, usize), PatternBindingBorrow>;

/// Maps each user type with an `impl Drop` to its canonical drop-method key
/// `"<Type>.drop"`. Populated by the typechecker (Prereq.1) and forwarded by
/// the lowering pass for codegen to consume. The presence of a `(Type, key)`
/// entry signals that the type has a validated user-defined `drop()` body
/// already declared+compiled under the `Type.drop` LLVM symbol by the
/// existing impl-method orchestration; codegen synthesizes a public
/// `karac_drop_<Type>` wrapper that invokes the user body + hands off to
/// existing field-cleanup synthesis (Prereq.2 in
/// `docs/implementation_checklist/phase-7-codegen.md`). Empty for programs
/// without any `impl Drop` blocks.
pub type DropMethodKeysTable = std::collections::HashMap<String, String>;

/// The Rust heap constructors ([`Program::rust_heap_ctor`]) whose heap pops
/// the smallest first, its items wrapped in `Reverse`, and those whose side
/// cannot be told; the rest pop the largest first (kata 2034).
/// One [`Program::rust_heap_or_defaults`] call.
#[derive(Debug, Clone)]
pub struct RustHeapOrDefault {
    /// From `or_default` through its `)`.
    pub span: crate::token::Span,
    /// The offset of the map's annotation's `BinaryHeap`.
    pub heap: usize,
    /// Whether the heap's items are `Reverse`s, `BinaryHeap<Reverse<T>>`.
    pub reversed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RustHeapSides {
    /// Offsets of `BinaryHeap` whose fix is `PriorityQueue.new()` / `from`.
    pub smallest: rustc_hash::FxHashSet<usize>,
    /// Offsets of `BinaryHeap` that get no fix.
    pub unsure: rustc_hash::FxHashSet<usize>,
}

/// The stand-in, in a [`Program::range_arg_edits`] replacement, for the
/// start Rust's `range(..b)` leaves open: the element type's `MIN` once the
/// typechecker knows it is an integer (kata 1099).
pub const OPEN_RANGE_MIN: &str = "\u{1}MIN\u{1}";
/// The stand-in for the end Rust's `range(a..)` leaves open: the element
/// type's `MAX` (kata 1099).
pub const OPEN_RANGE_MAX: &str = "\u{1}MAX\u{1}";

/// One entry of [`Program::acronym_type_names`].
#[derive(Debug, Clone)]
pub struct AcronymName {
    pub span: crate::token::Span,
    pub name: String,
    pub words: String,
    pub rename: Option<Vec<crate::resolver::TextEdit>>,
}

/// The rewrite of one prefix collection literal
/// ([`Program::prefix_collection_literals`]).
#[derive(Debug, Clone)]
pub struct PrefixLiteralFix {
    /// `Vec`, `Array`, `Set`, `Map`, `VecDeque` or `SortedMap`.
    pub type_name: String,
    /// The rewrite that means the same in any context: `[a, b]` for
    /// `Vec[a, b]`, `Set.from([a, b])`, `Vec.filled(n, v)`, `Map.new()`.
    pub fix: Option<crate::resolver::TextEdit>,
    /// The bare literal (`[a, b]`, `[k: v]`), which builds this type only
    /// where it is the expected type: used when the checker sees one.
    pub typed_fix: Option<crate::resolver::TextEdit>,
}

#[derive(Debug, Clone, Default)]
pub struct Program {
    pub items: Vec<Item>,
    /// The program's own types that were renamed apart because the compiler
    /// spells their names (`Optio_` for a declared `Option`), as `(new, old)`
    /// pairs: what `rename_compiler_name_shadows` returned for this text.
    /// Empty unless the pipeline set it. A lint that judges a declaration by
    /// its name reads the old one here (B-2026-11-25-38).
    pub renamed_types: Vec<(String, String)>,
    /// Script mode (design.md § Script mode): the last item is the `main`
    /// the parser synthesized around the file's top-level statements. The
    /// formatter writes those statements back where they were, never the
    /// implicit `main` (B-2026-11-04-36).
    pub script_main: bool,
    /// Where the appended Kāra library starts in the source, when the
    /// program was checked with it (`karac check`, B-2026-10-12-23): items
    /// at or past this byte offset are the library's, not the user's.
    pub library_start: Option<usize>,
    /// The traits of the gated library modules (`std.log`'s `Backend`) that
    /// the program's imports left out, each with its module's path: they
    /// supply no method to its calls (design.md § Method resolution,
    /// B-2026-11-20-115). Recorded where the imports are spliced away.
    pub unimported_gated_traits: Vec<(String, Vec<String>)>,
    /// Joined `//!` doc-comment text at the top of the source file.
    /// Lines from a single run of `//!` are concatenated with `\n`.
    /// `None` when the file has no leading `//!` lines.
    pub module_doc_comment: Option<String>,
    /// Module-level inner attributes — `#![name(args)]` lines at the
    /// top of the source file. Parsed before any top-level item. v1
    /// recognizes `#![rc_budget(max: N)]` (phase-7 line 43); other
    /// names are accepted by the parser and surfaced as unknown-
    /// attribute diagnostics by later passes.
    pub inner_attrs: Vec<Attribute>,
    /// `freeze <place>` initializer spans — B-2026-08-01-33 mechanism 3,
    /// stage 3. Set by the PARSER (unlike the tables below, which later passes
    /// fill in), because `freeze` is a contextual keyword recognized in one
    /// position and the mode must not travel inside the expression tree: a new
    /// `ExprKind` would have to be handled by every walk in the compiler, and
    /// stage 1 already recorded why that trade is the wrong one
    /// (`Param::is_frozen`'s comment). The ownership pass reads this to decide
    /// which `let`s are freeze sites, and converts the ones it admits into the
    /// existing `frozen_alias_bindings` hint, so codegen learns nothing new.
    /// Empty for every program that does not use the statement.
    pub freeze_spans: rustc_hash::FxHashSet<crate::resolver::SpanKey>,
    /// `ref name` pattern bindings (no `@`), keyed by the binding pattern's
    /// span, which covers the name only. Set by the PARSER and kept beside
    /// the tree for the same reason as [`Self::freeze_spans`]: the pattern
    /// stays an ordinary `PatternKind::Binding`, so legacy `build` / `run`
    /// treat it exactly as before (they already infer a borrow for a binding
    /// the arm only reads), and only the v2 core's checks (`karac check`)
    /// read the mark: such a binding borrows its part and never moves it
    /// (`docs/core-semantics.md` §4.6).
    pub ref_binding_spans: rustc_hash::FxHashSet<crate::resolver::SpanKey>,
    /// A `const` declared in a block (design.md § Constants,
    /// B-2026-11-08-60), keyed by its name's span. The parser reads it as
    /// the `let` it is written like and marks it here, for the reason
    /// [`Self::freeze_spans`] gives; [`crate::block_consts`] hoists each one
    /// to module scope under a name no source can write, and the formatter
    /// writes `const` back.
    pub block_const_spans: rustc_hash::FxHashSet<crate::resolver::SpanKey>,
    /// Each `#[target(...)]` argument naming a later track's target (`gpu`,
    /// `wasm_browser`), with that name: the typechecker warns that it is not
    /// in v1 (lint `later_track`, B-2026-11-22-35).
    pub later_track_target_gates: Vec<(crate::token::Span, String)>,
    /// The span of each `"C-unwind"` ABI string, on an `extern` block or an
    /// exported `extern fn`, in source order: E0415's fix rewrites it to
    /// `"C"` (design.md § FFI, B-2026-11-25-16).
    pub cunwind_abi_spans: Vec<crate::token::Span>,
    /// The `extern "C" ` head of each bodied `extern "ABI" fn`, from the
    /// `extern` keyword up to (not including) `fn`: the typechecker refuses
    /// the export as deferred and its fix deletes this text, leaving an
    /// ordinary function (docs/deferred.md § Exported C ABI).
    pub extern_export_heads: Vec<crate::token::Span>,
    /// Unsuffixed integer literals past `i128::MAX` (B-2026-11-13-28): only
    /// `u128` holds one, so the parser gives it the `u128` suffix, with the
    /// wrapped bit pattern a written `u128` suffix gets, and marks its span
    /// here. The typechecker reads the mark to judge the literal by the type
    /// its context gives it, as any unsuffixed literal is (design.md §5
    /// Numeric literals), and the formatter to leave the suffix unwritten.
    /// A program that loses the mark (a module tree) still holds the value
    /// as a `u128`, never as the negative carrier.
    pub unsuffixed_u128_literals: rustc_hash::FxHashSet<crate::resolver::SpanKey>,
    /// The base of each struct update `D { a: 5, ..o }` that
    /// `struct_spread` expanded into field copies (`c: o.c`), keyed by the
    /// literal's span. Kept so the check can still compare the base's type
    /// with the literal's (design.md § Struct literals: the base "must have
    /// the same struct type"; B-2026-10-15-101). Non-generic structs only.
    pub struct_spread_bases: rustc_hash::FxHashMap<crate::resolver::SpanKey, Expr>,
    /// The `mut ref name` bindings among [`Self::ref_binding_spans`]: a
    /// mutable borrow of the part, which requires a mutable scrutinee
    /// (`docs/core-semantics.md` §4.6, §5.9). Every span here is in
    /// `ref_binding_spans` too, so a check that asks only "does this binding
    /// borrow" needs no change.
    pub mut_ref_binding_spans: rustc_hash::FxHashSet<crate::resolver::SpanKey>,
    /// The byte offset of the `ref` keyword of each binding in
    /// [`Self::ref_binding_spans`], keyed the same way. Lets `karac fix`
    /// turn a `ref name` into `mut ref name` (§5.9).
    pub ref_binding_keywords: rustc_hash::FxHashMap<crate::resolver::SpanKey, usize>,
    /// `escaping Fn(...)` parameter types (`docs/core-semantics.md` §9.3),
    /// keyed by the function type's span. Set by the PARSER beside the tree,
    /// like [`Self::ref_binding_spans`], so the type stays an ordinary
    /// `FnType` for every legacy phase; only the v2 core's checks read it.
    /// A function-typed parameter without the mark is non-escaping: the
    /// callee may call it or pass it to another non-escaping parameter.
    pub escaping_fn_types: rustc_hash::FxHashSet<crate::resolver::SpanKey>,
    /// `vec![..]` literals, the deprecated spelling of the list literal
    /// (design.md § Collection literals, Gowtham 2026-11-04), keyed by the
    /// literal's span, each with the edit `karac fix` applies: `[a, b]`,
    /// `Vec.filled(n, v)` for `vec![v; n]`, `Vec.new()` for `vec![]`. Set by
    /// the PARSER, which desugars the literal to an ordinary `Vec` one.
    pub vec_macro_literals:
        rustc_hash::FxHashMap<crate::resolver::SpanKey, Option<crate::resolver::TextEdit>>,
    /// Prefix collection literals (`Vec[a, b]`, `Set[a]`, `Map[k: v]`,
    /// `Array[v; n]`, `VecDeque[..]`, `SortedMap[..]`), keyed by the
    /// literal's span: design.md § Collection literals has no prefix form,
    /// so they are deprecated in 0.8.x (B-2026-11-16-255) and the type
    /// checker warns on each with the parser's rewrite. Set by the PARSER.
    pub prefix_collection_literals:
        rustc_hash::FxHashMap<crate::resolver::SpanKey, PrefixLiteralFix>,
    /// Type-class names declared with an acronym in capitals (design.md §3
    /// CN-4, `HTTPClient`), each with its name's span, the CN-4 spelling
    /// (`HttpClient`) and the rename at every use of the name in the file,
    /// `None` where an f-string's hole names it (its text is out of the
    /// token edits' reach). Set by the PARSER; the type checker reports each
    /// as `acronym_case` (B-2026-11-16-260).
    pub acronym_type_names: Vec<AcronymName>,
    /// `///` runs that document nothing (design.md §3 Doc comments: a run
    /// attaches to the item directly after it, "otherwise the run is
    /// discarded with a warning"), each with why: a statement, an `impl`
    /// block or a declaration that takes no doc comment follows it, a blank
    /// line or comment separates it from what follows, or nothing does. Set
    /// by the PARSER, which drops the text; the type checker reports each
    /// as `unused_doc_comment`.
    pub discarded_doc_comments: Vec<(crate::token::Span, &'static str)>,
    /// f-string literals inside another f-string's `{..}` (design.md §3
    /// Interpolated strings: "No nesting"), keyed by the inner literal's
    /// byte offset, with the edit that writes its text in the hole's place
    /// when the hole is that literal alone. Set by the PARSER; the type
    /// checker reports each as `deprecated` in 0.8.x (B-2026-11-06-18).
    pub nested_fstrings: rustc_hash::FxHashMap<usize, Option<crate::resolver::TextEdit>>,
    /// Rust's `Box.new(e)` (what `Box::new(e)` reads as), keyed by the offset
    /// of `Box`, with the edit that writes `e` in the call's place: Kāra has
    /// no `Box`, the owned form is the value itself (design.md § dyn Trait).
    /// Set by the PARSER; the resolver reports it when nothing declares a
    /// `Box` (B-2026-11-04-43).
    pub rust_box_new: rustc_hash::FxHashMap<usize, crate::resolver::TextEdit>,
    /// Python's `range(a)` / `range(a, b)` and Go's `fmt.Println(x)` /
    /// `fmt.Print(x)`, keyed by the offset of `range` / `fmt`, with the edit
    /// that writes Kāra's spelling (`0..a`, `println(x)`). Set by the PARSER;
    /// the resolver attaches it when the name turns out undeclared
    /// (B-2026-11-07-40).
    pub foreign_calls: rustc_hash::FxHashMap<usize, crate::resolver::TextEdit>,
    /// The `;` that ends each expression statement, keyed by the
    /// expression's span (a statement's span stops at its expression). Set
    /// by the PARSER; the typechecker's fix for `a + b;` as a function's
    /// last statement deletes it (B-2026-11-07-43).
    pub expr_stmt_semis: rustc_hash::FxHashMap<crate::resolver::SpanKey, crate::token::Span>,
    /// Rust's `BinaryHeap.new()` / `BinaryHeap.from(v)`, keyed by the offset
    /// of `BinaryHeap`, with the edit that writes `PriorityQueue.max_first` /
    /// `max_first_from`: Kāra's queue pops the smallest first unless built
    /// largest-first, so a rename alone would reverse the program. Set by the
    /// PARSER; the resolver reports it when nothing declares a `BinaryHeap`
    /// (B-2026-11-04-5).
    pub rust_heap_ctor: rustc_hash::FxHashMap<usize, crate::resolver::TextEdit>,
    /// Which way each constructor in [`Self::rust_heap_ctor`] pops, told
    /// from the heap it builds. Set by the PARSER (kata 2034).
    pub rust_heap_ctor_sides: RustHeapSides,
    /// A Rust heap filled by `collect`, `let h: BinaryHeap<T> = it.collect();`,
    /// keyed by the offset of the annotation's `BinaryHeap`, with the edit that
    /// hands the collected items to `PriorityQueue.max_first_from(..)`: the
    /// annotation's rename alone would make the heap pop the smallest first.
    /// Set by the PARSER; the resolver reports it beside the rename
    /// (B-2026-11-15-80, kata 2208). The flag marks a heap of `Reverse`
    /// items, which keeps its `Reverse` and so needs the largest-first
    /// queue too, unless the program's other heaps drop `Reverse`
    /// (B-2026-11-15-86).
    /// A field's heap, filled by `collect` in a struct literal, holds one
    /// edit per literal (B-2026-11-27-3).
    pub rust_heap_collect: rustc_hash::FxHashMap<usize, Vec<(crate::resolver::TextEdit, bool)>>,
    /// Rust's `m.entry(k).or_default()` on a map declared as one of
    /// `BinaryHeap`s, `m: HashMap<K, BinaryHeap<T>>`. Set by the PARSER from
    /// the tokens; the resolver reports each beside the `BinaryHeap` it
    /// names. Kāra's `Entry` has no `or_default`, and the heap it puts in
    /// must be Rust's largest-first one, `PriorityQueue.max_first()`, not the
    /// smallest-first `PriorityQueue.new()` the typechecker's fix writes once
    /// the type reads `PriorityQueue` (B-2026-11-18-46, kata 1202).
    pub rust_heap_or_defaults: Vec<RustHeapOrDefault>,
    /// Rust's `std::cmp::Reverse` around a heap's item, `heap.push(Reverse(x))`
    /// or `Some(Reverse(p))`, keyed by the offset of `Reverse`, with the edit
    /// that writes `x` in its place. Set by the PARSER from the
    /// tokens; the resolver attaches it when nothing declares `Reverse` and
    /// the program builds a Rust heap (kata 1057).
    pub rust_reverse_wraps: rustc_hash::FxHashMap<usize, crate::resolver::TextEdit>,
    /// Rust's `std::cmp::Reverse` as the whole body of a sort key,
    /// `v.sort_by_key(|x| Reverse(k))`, keyed by the offset of `Reverse`, with
    /// the edit that writes the call `sort_by(|a, b| k[b].cmp(k[a]))`. Set by
    /// the PARSER from the tokens; the resolver attaches it when nothing
    /// declares `Reverse` (kata 1058).
    pub rust_reverse_sort_keys: rustc_hash::FxHashMap<usize, crate::resolver::TextEdit>,
    /// The edit that imports `std.cmp.Reverse` (a line after the last
    /// import, or above the first item), for a program that writes
    /// `Reverse` and does not import it: the resolver's fix for each such
    /// `Reverse` it does not drop (B-2026-11-10-41). `None` when no
    /// `Reverse` is written.
    pub std_cmp_reverse_import: Option<crate::resolver::TextEdit>,
    /// Where a fix adds an import line (an absolute offset), and what
    /// follows the line there: nothing after the last import, a blank line
    /// above the first item. Set by the PARSER; the resolver's fix for a type
    /// a gated library module defines imports it here (B-2026-11-16-187).
    pub import_insert: Option<(usize, &'static str)>,
    /// Rust's `std::mem::take` written with dots, `std.mem.take(..)`, and
    /// the like (`core.cmp.max`, `cmp.max`), keyed by the offset of the
    /// root segment, with the message and the edit that deletes the module
    /// segments Kāra has no use for (`std.`, `cmp.`, `collections.`; `mem.`
    /// is Kāra's own and stays). Set by the PARSER from the tokens; the
    /// resolver reports it when the root turns out undeclared (kata 2076).
    /// With the `import` line to add at the top, for a module of Kāra's
    /// own library the program does not import yet.
    #[allow(clippy::type_complexity)]
    pub rust_std_paths:
        rustc_hash::FxHashMap<usize, (String, crate::resolver::TextEdit, Option<String>)>,
    /// Every `recv.parse()` with no arguments, keyed by the call's offset:
    /// the call's span, with the receiver's text as the replacement. Set by
    /// the PARSER; when only a later use names the target (`let x: f64 =
    /// s.parse().unwrap();`, a tuple collected into `Vec[(i64, i64)]`), the
    /// typechecker's fix writes `f64.parse(s)` from it (kata 1058).
    pub parse_target_edits: rustc_hash::FxHashMap<usize, crate::resolver::TextEdit>,
    /// Rust's `m.range(a..b)` / `m.range(a..=b)` with one range argument,
    /// keyed by the offset of that argument, with the edit that writes
    /// Kāra's `range(a, b)` / `range_inclusive(a, b)` over the method name
    /// and the argument list. Set by the PARSER; the typechecker attaches it
    /// where `SortedMap` / `SortedSet` `range` finds one argument for two
    /// (kata 2008).
    ///
    /// A Rust range open at an end is recorded too (kata 1099): `..b` as
    /// `range(OPEN_RANGE_MIN, b)`, `..=b` as `range_inclusive(OPEN_RANGE_MIN,
    /// b)`, `a..` as `range_inclusive(a, OPEN_RANGE_MAX)` and `..` as
    /// `iter()`. Only the typechecker knows the element type, so it writes
    /// `T.MIN` / `T.MAX` in place of the stand-ins when `T` is an integer
    /// type, and leaves the error without an edit otherwise.
    pub range_arg_edits: rustc_hash::FxHashMap<usize, crate::resolver::TextEdit>,
    /// The method name of each one-argument `checked_sub`, `saturating_sub`,
    /// `checked_add_signed` and `saturating_add_signed` call, keyed by the
    /// offset of the call's closing parenthesis. Set by the PARSER: on a
    /// `usize` the written-`usize` fix makes `i64`, these four floor at 0 in
    /// Rust and not on an `i64`, so the typechecker's fix keeps the floor
    /// (`.filter(|v| v >= 0)`, `.max(0)`) and renames the two `_signed`
    /// ones, which `i64` does not have (kata 1219's Rust arm).
    pub unsigned_floor_names: rustc_hash::FxHashMap<usize, Span>,
    /// Where a method call's receiver ends in the source when parentheses
    /// close it after its node does, keyed by the offset of the call's
    /// closing parenthesis: just past the `)` of `(0..n).collect()`. A
    /// parenthesized receiver leaves no node of its own, so its node ends
    /// inside the `)`, and a fix that appends a call to the receiver, `.map(|x|
    /// x as i64)`, starts here instead (kata 1383).
    pub receiver_ends: rustc_hash::FxHashMap<usize, usize>,
    /// The `with` ceiling of each return-position `impl Trait` that writes
    /// one (`-> (impl Iterator[Item = i64] with reads(Clock))`), keyed by
    /// the offset of the function's span. Recorded by lowering before it
    /// puts the witness in the existential's place, which erases the
    /// clause; the effect checker then holds what the returned value runs
    /// to it (design.md § `impl Trait`, B-2026-11-20-120).
    pub impl_trait_ceilings: rustc_hash::FxHashMap<usize, crate::ast::EffectList>,
    /// Function return types written in parentheses, `-> (dyn Shape)`, keyed
    /// by the type's span. The parentheses leave no node of their own; a
    /// trailing `with` after them is the function's clause either way, and
    /// they are how an author says so on purpose (`return_clause_on_fn`,
    /// design.md § `dyn Trait`, B-2026-10-30-9).
    pub paren_return_types: rustc_hash::FxHashSet<crate::resolver::SpanKey>,
    /// Where an `as` cast's operand ends in the source, closing parentheses
    /// included, keyed by the cast's span. A parenthesized operand leaves no
    /// node of its own, so its node ends before the `)`; this is where a fix
    /// that deletes the `as T` starts (`lossless_cast` on `(a - b) as i64`,
    /// kata 1061).
    pub cast_operand_ends: rustc_hash::FxHashMap<crate::resolver::SpanKey, usize>,
    /// The `as` keyword of a cast, keyed by the cast's span: a diagnostic
    /// design.md places "at the `as` operator" points there
    /// (`E_REF_TO_RAW_PTR_CAST_FORBIDDEN`, B-2026-12-02-260).
    pub cast_as_spans: rustc_hash::FxHashMap<crate::resolver::SpanKey, Span>,
    /// A cast written in parentheses of its own, `x * (k as i64)`, keyed by
    /// the cast's span: the parentheses' span and the operand's text. The
    /// parentheses leave no node, so this is how `lossless_cast`'s fix takes
    /// them with the `as T` and leaves `x * k` (kata 1121), where only the
    /// operand is a single term that needs none.
    pub paren_casts: rustc_hash::FxHashMap<crate::resolver::SpanKey, (Span, String)>,
    /// Where the outermost parentheses around an expression open, keyed by
    /// the expression's span: a parenthesized expression leaves no node, so
    /// its node starts after the `(`. A fix that edits the text before an
    /// argument (`v.psuh((1))` to `v.push((1))`, B-2026-11-26-16) starts there.
    pub paren_starts: rustc_hash::FxHashMap<crate::resolver::SpanKey, usize>,
    /// A `let`'s whole value that is a cast of a parenthesized operand,
    /// `let run = (j - i) as i64;`, keyed by the cast's span: the span from
    /// the operand's `(` to the end of the type, and the operand's text.
    /// Nothing binds around a whole value, so the fix that deletes the
    /// `as T` takes the parentheses too and leaves `let run = j - i;`
    /// (kata 1128, B-2026-11-11-87).
    pub whole_value_casts: rustc_hash::FxHashMap<crate::resolver::SpanKey, (Span, String)>,
    /// A `let` that binds names to themselves and nothing else, `let n =
    /// n;` or `let (a, b) = (a, b);`, with no `mut` and no type, keyed by
    /// the statement's start offset: the source its deletion takes, the
    /// line's indentation and newline too when the statement is alone on
    /// its line. What `karac fix` leaves of `let n = n as i64;` once the
    /// cast goes (katas 2851, 2852); the `self_rebinding` lint reads it.
    pub self_rebinding_lets: rustc_hash::FxHashMap<usize, Span>,
    /// The source text of each plain `"..."` literal (not raw, not
    /// triple-quoted) whose body holds a `$`, keyed by its start offset. The
    /// `dollar_interpolation` lint reads it to write the f-string its fix
    /// offers with the literal's own escapes kept (B-2026-11-24-47).
    pub dollar_literals: rustc_hash::FxHashMap<usize, String>,
    /// A cast that is a whole index, `pos[(b - b'a') as usize]`, keyed by
    /// its span: the slot takes an `i64`, so an `as usize` over a narrower
    /// integer can go entirely rather than become `as i64`
    /// (B-2026-11-15-50).
    pub index_casts: rustc_hash::FxHashSet<crate::resolver::SpanKey>,
    /// `MutFn(...)` types (`docs/core-semantics.md` §9.6), keyed by the
    /// function type's span. Kept beside the tree like
    /// [`Self::escaping_fn_types`]: the type is an ordinary non-once `FnType`
    /// for every legacy phase, and only the v2 core's kind checks read it.
    pub mut_fn_types: rustc_hash::FxHashSet<crate::resolver::SpanKey>,
    /// Function types written `Fn(..) -> R + CrossTask` (core semantics
    /// §6.3), keyed by the function type's span: the kind checks read the
    /// marker off the lowered `Type`, and the formatter prints it back.
    pub cross_task_fn_types: rustc_hash::FxHashSet<crate::resolver::SpanKey>,
    /// Where `+ CrossTask` goes in each function type, keyed by the type's
    /// span: after its return type, or its parameter list, and before any
    /// `with`. The `E_NOT_CROSS_TASK` fix-it inserts the marker there.
    pub fn_type_marker_points: rustc_hash::FxHashMap<crate::resolver::SpanKey, crate::token::Span>,
    /// The hasher each `Map[K, V, H]` / `Set[T, H]` type expression named
    /// (design.md § `Hash` and `Hasher`; B-2026-08-21-6), keyed by the
    /// container path's own span. Set by the PARSER, which also REMOVES the
    /// hasher argument from the path's generic arguments.
    ///
    /// The removal is the point, and it is why this table exists rather than
    /// the argument simply staying in the tree. Dozens of consumers in codegen
    /// and the interpreter recognize a `Map` by matching its head name and then
    /// requiring EXACTLY two generic arguments — `extract_map_kv_types`,
    /// `map_kv_type_exprs`, `extract_set_elem_type`, and their callers, plus
    /// every drop / clone / layout path that funnels through them. A
    /// three-argument `Map` silently fails all of those tests, so it is not a
    /// `Map` to them at all: not merely a different hasher, but a different
    /// (and wrong) answer about how to free the thing. Relaxing every such test
    /// is a hunt with no way to prove it finished. Deleting the argument in the
    /// parser means no later phase can tell `Map[K, V, FxBuildHasher]` from
    /// `Map[K, V]` — the AST is byte-identical to the program that never named
    /// a hasher — and the one bit of difference lives here, where exactly two
    /// places read it.
    ///
    /// Only a RECOGNIZED selector in the trailing position is removed, so a
    /// misspelling keeps its argument and still reaches the typechecker's
    /// arity/name diagnostic (`take_hasher_type_arg`). Empty for every program
    /// that never names a hasher, which is almost all of them.
    pub container_hashers:
        rustc_hash::FxHashMap<crate::resolver::SpanKey, crate::hasher_kind::HasherKind>,
    /// The spans of a trait default body that desugaring copied into more
    /// than one impl (`desugar::synthesize_trait_default_methods`). Every copy
    /// keeps the trait's spans, so a span-keyed table holds only the last
    /// impl's entry there; a reader that needs the copy it is looking at
    /// reads the node's own (B-2026-10-28-9).
    pub default_copy_spans: rustc_hash::FxHashSet<crate::resolver::SpanKey>,
    /// Lint-level overrides written on a STATEMENT — `#[allow(lint)] stmt;` or
    /// `#[expect(lint)] let x = …;`. Set by the PARSER, and kept beside the
    /// tree for the same reason as [`Self::freeze_spans`] above: the
    /// alternative is an `attributes` field on `Stmt`, and `Stmt` is
    /// constructed at 191 sites across the parser, desugarer, lowering and
    /// codegen, none of which have an opinion about lints. Keyed by the
    /// statement's own span; the typechecker pushes the frame around
    /// `check_stmt` and pops it after, so the override covers that statement
    /// and its subexpressions and nothing else. Empty for programs that write
    /// no statement-level lint attribute.
    pub stmt_lint_overrides:
        rustc_hash::FxHashMap<crate::resolver::SpanKey, Vec<crate::lints::LintLevelOverride>>,
    /// Set by the lowering pass; empty before lowering runs.
    pub question_conversions: QuestionConversionTable,
    /// Set by the lowering pass from `TypeCheckResult.question_ok_payload_types`;
    /// empty otherwise. `?` span → unwrapped Ok/Some payload `TypeExpr`
    /// (B-2026-07-13-19).
    pub question_ok_payload_types: QuestionOkPayloadTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.wp_result_types`;
    /// empty otherwise. `with_provider` call span (as a `let` RHS) → the
    /// call's result `TypeExpr`, read by codegen's Let arm as an implicit
    /// type annotation so heap-typed wp-result bindings register their
    /// method-dispatch metadata (B-2026-07-31-20).
    pub wp_result_types: QuestionOkPayloadTypesTable,
    /// Every named type (`Type::Named` head, `Type::Shared`) that appears in
    /// the type of ANY expression in this program, collected by the lowering
    /// pass from `TypeCheckResult.expr_types`. Empty before lowering runs.
    ///
    /// Exists so codegen can answer "does this program use baked stdlib module
    /// M?" without taking a `TypeCheckResult` — the same reason
    /// `question_conversions` and `wp_result_types` are forwarded here.
    ///
    /// A SEMANTIC signal, deliberately, not a syntactic one. The question a
    /// usage gate has to answer is "could a value of one of M's types exist
    /// here?", and for the method-call form (`p.parse()`) that is unanswerable
    /// from the AST alone: the receiver is an identifier whose type lives in
    /// the typechecker's tables, not in the tree. Reading `expr_types` gets
    /// every receiver, argument, and intermediate for free and cannot miss a
    /// syntactic position, which is what a hand-written AST walk would risk as
    /// the grammar grows.
    ///
    /// It is an OVER-approximation and meant to be: a program that only names
    /// a type is indistinguishable from one that calls its methods, so the
    /// module gets compiled either way. Over-approximating costs dead IR that
    /// the link-time strip removes; under-approximating costs a failed build.
    pub referenced_type_names: rustc_hash::FxHashSet<String>,
    /// Set by the cli pipeline after effectcheck; empty otherwise.
    pub callee_effectful: CalleeEffectfulTable,
    /// Set by the cli pipeline after effectcheck; empty otherwise. Identifies
    /// callees that route through the network event loop's park-and-yield
    /// path (i.e., carry `sends(Network)` / `receives(Network)`). Foundation
    /// for the state-machine transform (phase 6 line 26) and codegen
    /// lowering at yield points (phase 6 line 17 sub-item 6).
    pub callee_network_yield_effect: CalleeNetworkYieldEffectTable,
    /// Set by the cli pipeline after `callee_network_yield_effect` is
    /// populated; empty otherwise. For each network-boundary function (one
    /// where `callee_network_yield_effect.get(name) == Some(&true)`),
    /// lists the call sites whose callee is itself in
    /// `callee_network_yield_effect`. These are the suspension points the
    /// state-machine transform codegen lowers to "register fd + park +
    /// yield" code (phase 6 line 17 sub-item 6); their count drives the
    /// state struct's tag arity (phase 6 line 26).
    pub yield_points: YieldPointsTable,
    /// Set by the cli pipeline after `yield_points` is populated; empty
    /// otherwise. For each network-boundary function with at least one
    /// concrete yield point, the per-function state-struct layout (union
    /// of captured-locals across yield points, in source-introduction
    /// order, paired with their typechecker-recorded surface type
    /// names where available). Drives the state-machine transform's
    /// poll-function state-struct shape (phase 6 line 26).
    pub state_struct_layouts: StateStructLayoutTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`; empty otherwise.
    pub method_callee_types: MethodCalleeTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.method_impl_dispatch`;
    /// empty otherwise. See [`MethodImplDispatchTable`].
    pub method_impl_dispatch: MethodImplDispatchTable,
    /// Set by the lowering pass from
    /// `TypeCheckResult.method_unwrap_inner_types`; empty otherwise.
    pub method_unwrap_inner_types: MethodUnwrapInnerTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.optional_chain_lowering`;
    /// empty otherwise. See [`OptionalChainLoweringTable`].
    pub optional_chain_lowering: OptionalChainLoweringTable,
    /// Set by the lowering pass from
    /// `TypeCheckResult.method_unwrap_err_types`; empty otherwise. The ERR
    /// (`E`) sibling of `method_unwrap_inner_types` (which records the present
    /// payload `T`): populated for the Result forms of the closure combinators
    /// whose ABSENT-branch closure takes the `Err` value
    /// (`unwrap_or_else`/`map_or_else`/`or_else`, B-2026-07-14-6), so codegen
    /// can reconstruct `e` to feed that closure. Same keying (MethodCall span).
    pub method_unwrap_err_types: MethodUnwrapInnerTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.temp_recv_elem_types`;
    /// empty otherwise. Fresh-temp `Vec`/`VecDeque` receiver scalar element
    /// types for codegen's slice-3b read-method redispatch.
    pub temp_recv_elem_types: TempRecvElemTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.enum_discriminants`;
    /// empty otherwise. The C-like-enum runtime discriminant surface codegen
    /// lowers `.discriminant()` against (B-2026-08-21-10).
    pub enum_discriminants: EnumDiscriminantTable,
    /// Set by the lowering pass from
    /// `TypeCheckResult.tensor_index_recv_types`; empty otherwise. The
    /// `TensorTypeInfo` of an `Index` RECEIVER, keyed by the receiver's span.
    /// Kept separate from `tensor_typed_exprs` on purpose: those two tables
    /// share a key at every tensor index — the parser stamps a postfix
    /// expression with its receiver's span — and the entry there describes the
    /// index's scalar RESULT, which is why the receiver's tensor type needed a
    /// table of its own (B-2026-08-14-17).
    pub tensor_index_recv_types: TensorTypedExprsTable,
    /// Set by the lowering pass from `TypeCheckResult.index_recv_vec_types`;
    /// empty otherwise. The `Vec[T]` / `VecDeque[T]` `TypeExpr` of an `Index`
    /// receiver that is a method call, keyed by the receiver's span — the Vec
    /// twin of `tensor_index_recv_types`, kept out of `expr_types` for the
    /// same span-collision reason (B-2026-08-14-38).
    pub index_recv_vec_types: IndexRecvVecTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.temp_recv_mapset_types`;
    /// empty otherwise. Fresh-temp `Map`/`Set` receiver types for codegen's
    /// slice-3d read-method redispatch + handle drop-tracking.
    pub temp_recv_mapset_types: TempRecvMapSetTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.temp_recv_len_elem_types`;
    /// empty otherwise. Heap-bearing element types of fresh-temp `Vec`
    /// receivers of `len`/`is_empty`/`count`, so codegen's intercept
    /// drop-tracks the materialized receiver with a per-element walk instead
    /// of an outer-buffer-only free (B-2026-07-31-43). Kept separate from
    /// `temp_recv_elem_types` — at a span-collided chain the two tables
    /// describe different receivers.
    pub temp_recv_len_elem_types: TempRecvElemTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.iter_terminal_elem_types`;
    /// empty otherwise. Numeric `Iterator.sum()` / `Iterator.reduce(f)` terminal
    /// MethodCall span → yielded element `TypeExpr`, so codegen seeds the fused
    /// loop's accumulator with a width-correct zero (B-2026-07-11-19).
    pub iter_terminal_elem_types: IterTerminalElemTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.iter_terminal_acc_types`;
    /// empty otherwise. `Iterator.fold(init, f)` terminal MethodCall span →
    /// accumulator `TypeExpr`, so codegen can annotate the synthetic
    /// accumulator `let` and register a heap accumulator for its move-machinery
    /// (B-2026-07-13-18).
    pub iter_terminal_acc_types: IterTerminalAccTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.channel_elem_types`;
    /// empty otherwise. Channel-op element types for codegen's
    /// `karac_runtime_channel_*` lowering.
    pub channel_elem_types: ChannelElemTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.stats_elem_types`;
    /// empty otherwise. `Stats.<fn>` call-span → slice element `TypeExpr`
    /// (S5). See [`StatsElemTypesTable`].
    pub stats_elem_types: StatsElemTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.gpu_dispatch_wgsl`;
    /// empty otherwise. `gpu.dispatch` kernel-arg span → generated WGSL shader
    /// text (spike slice-0c). See [`GpuDispatchWgslTable`].
    pub gpu_dispatch_wgsl: GpuDispatchWgslTable,
    /// Set by the lowering pass from `TypeCheckResult.gpu_resident_field`;
    /// empty otherwise. See [`GpuResidentFieldTable`].
    pub gpu_resident_field: GpuResidentFieldTable,
    /// Set by the lowering pass from `TypeCheckResult.gpu_reduce_int_elems`;
    /// empty otherwise. See [`GpuReduceIntElemsTable`].
    pub gpu_reduce_int_elems: GpuReduceIntElemsTable,
    /// Set by the lowering pass from `TypeCheckResult.task_join_return_types`;
    /// empty otherwise. `TaskHandle[T].join()` result types for codegen's
    /// cross-task result-transfer sizing (non-scalar spawn returns).
    pub task_join_return_types: TaskJoinReturnTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: inner
    /// type of every borrow-typed (`ref T`) expression, keyed by span. Lets
    /// codegen bind a borrow-returning method-call result as a ref-local.
    pub ref_return_inner_types: RefReturnInnerTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: the full
    /// `Option[T]` / `Result[T, E]` `TypeExpr` of every such-typed expression,
    /// keyed by span. Lets codegen render an Option/Result *call result* (no
    /// variable name to key on) via its concrete Display fn — the call-result
    /// half of B-2026-07-08-9. See [`DisplayOptionResultTypesTable`].
    pub display_option_result_types: DisplayOptionResultTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: the full
    /// anonymous-tuple `TypeExpr` of every tuple-typed expression, keyed by
    /// span. Lets codegen render a whole tuple value in an f-string / `println`
    /// (`f"{t}"`, `println(t)`) via its element-wise Display fn, matching the
    /// interpreter (B-2026-07-18-14). See [`DisplayTupleTypesTable`].
    pub display_tuple_types: DisplayTupleTypesTable,
    /// Set by the lowering pass: the full `TypeExpr` of every generic-user-enum
    /// expression, keyed by span, so a direct `println(e)` can render it at its
    /// instantiation. See [`DisplayGenericEnumTypesTable`].
    pub display_generic_enum_types: DisplayGenericEnumTypesTable,
    /// Element type of every `Vec[T]`-typed expression, keyed by span, so a
    /// non-identifier Vec renders like a bound one. See
    /// [`DisplayVecTypesTable`].
    pub display_vec_types: DisplayVecTypesTable,
    /// Full `Array[T, N]` `TypeExpr` of every array-typed expression, keyed by
    /// span, so a direct `println(a)` / `f"{a}"` renders like a nested one. See
    /// [`DisplayArrayTypesTable`].
    pub display_array_types: DisplayArrayTypesTable,
    /// Element type of every `Slice[T]`-typed expression, keyed by span, so a
    /// direct `println(s)` / `f"{s}"` renders like a nested one instead of
    /// failing the build. See [`DisplaySliceTypesTable`].
    pub display_slice_types: DisplaySliceTypesTable,
    /// Key/value types of every `Map`/`SortedMap`-typed expression, keyed by
    /// span, so a non-identifier Map renders like a bound one. See
    /// [`DisplayMapTypesTable`] (B-2026-08-14-31).
    pub display_map_types: DisplayMapTypesTable,
    /// Element type of every `Set`/`SortedSet`-typed expression, keyed by span
    /// — the `Set` sibling of `display_map_types` (B-2026-08-14-31).
    pub display_set_types: DisplayVecTypesTable,
    /// Spans from the two tables above whose type was the SORTED sibling
    /// (`SortedMap` / `SortedSet`) rather than `Map` / `Set` (B-2026-08-14-35).
    /// The type tables carry only the key/value/element types, so the surface
    /// type name — the one thing that selects the sorted renderer and the
    /// ascending walk — would otherwise be discarded at lowering.
    pub display_sorted_collection_spans: std::collections::HashSet<(usize, usize)>,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: the inner
    /// `T` of every expression typed `Secret[T]` (`std.secret`), keyed by span.
    /// Lets codegen resolve a `Secret[T]` receiver's inner type at a
    /// `.ct_eq(...)` call site (whose result is a plain `bool`, so it has no
    /// borrow-return entry to piggyback on) — gating the constant-time compare
    /// to the `Secret[String]` inner it supports in v1. Reuses the span-keyed
    /// `RefReturnInnerTypesTable` shape.
    pub secret_inner_types: RefReturnInnerTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.pattern_binding_types`.
    pub pattern_binding_types: PatternBindingTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.pattern_binding_inner_types`.
    /// PB sibling slice (2026-05-09).
    pub pattern_binding_inner_types: PatternBindingInnerTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: spans of
    /// every expression whose Kāra type is `String`. Lets codegen
    /// distinguish `String` from `Vec[T]` and other 3-word types that share
    /// the same `{ptr, i64, i64}` LLVM struct shape without taking a
    /// `TypeCheckResult` dependency.
    pub string_typed_exprs: StringTypedExprsTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: spans of
    /// every expression whose Kāra type is `char`. Lets the print / f-string
    /// renderer ask the TYPECHECKER whether a value is a char, instead of
    /// re-deriving it syntactically (B-2026-08-26-20).
    ///
    /// `char` lowers to a bare `i32`, so the value alone cannot say whether
    /// it should render as a glyph or as its codepoint — exactly the
    /// shape-sharing problem `string_typed_exprs` exists to solve for
    /// `String` vs `Vec[T]`.
    pub char_typed_exprs: StringTypedExprsTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: spans of
    /// every expression whose Kāra type is a primitive SCALAR (an integer,
    /// float, `bool`, `char`, `()` or `!`). A value of such a type owns no
    /// heap, so codegen can ask the typechecker whether an expression could
    /// carry a buffer out of its operands instead of enumerating syntax
    /// (B-2026-09-20-34: a method call's return type is written nowhere
    /// codegen can read it).
    pub scalar_typed_exprs: StringTypedExprsTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: spans of
    /// every expression whose Kāra type is a BORROW of a `Vec` / `VecDeque` /
    /// `Slice` (`Ref(Vec[T])` / `MutRef(..)`). Lets codegen recognise a
    /// whole-collection re-borrow — `let ps = params` where `params: ref
    /// Vec[T]` was bound in a match over a borrowed scrutinee — and bind `ps`
    /// as an alias (no scope-exit free) rather than a second owner that
    /// double-frees the container's buffer (B-2026-07-18-4). Reuses the
    /// span-keyed `StringTypedExprsTable` shape.
    pub borrow_vec_typed_exprs: StringTypedExprsTable,
    /// Spans of every expression typed `mut ref T` (B-2026-09-24-7). Codegen
    /// binds `let t = r` over a `mut ref` parameter `r` as a second pointer to
    /// the caller's place, so a reallocating write through `t` updates the
    /// header the caller will read and free.
    pub mut_ref_typed_exprs: StringTypedExprsTable,
    /// Spans of every `Iterator[..]`-typed expression — the sound gate for
    /// materialized iterator-let inlining (B-2026-07-11-19).
    pub iterator_typed_exprs: IteratorTypedExprsTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: for every
    /// `Fn(..)` / `OnceFn(..)`-typed expression, its `FnType` `TypeExpr`. Lets
    /// codegen register an un-annotated fn-value binding (`let g = h.f;`) in
    /// `closure_fn_types` so a later `g(x)` lowers to an indirect call
    /// (B-2026-06-21-3). See [`FnValueTypedExprsTable`].
    pub fn_value_typed_exprs: FnValueTypedExprsTable,
    /// Set by the lowering pass from `TypeCheckResult.dbg_arg_types`: for every
    /// `dbg(x)` call, the `TypeExpr` of its ARGUMENT, keyed by the argument's
    /// `(span.offset, span.length)` (B-2026-08-23-18). Codegen synthesizes the
    /// `Debug` renderer for that type; without it the argument's type is not
    /// recoverable from the expression alone.
    pub dbg_arg_type_exprs: FnValueTypedExprsTable,
    /// The `type_display` TEXT of each `dbg(x)` argument's type, keyed the same
    /// way (B-2026-08-23-18). Carried separately from the `TypeExpr` because
    /// the structured (`--output=json`) form's `"type"` field must read exactly
    /// as the interpreter spells it, and re-rendering a `TypeExpr` in codegen
    /// would be a second spelling of the same thing — the class of divergence
    /// this row exists to remove.
    pub dbg_arg_type_names: std::collections::HashMap<(usize, usize), String>,
    /// Set by the lowering pass from `TypeCheckResult.call_type_subs`: the
    /// resolved generic-call type-arg substitution per call span. Codegen's
    /// `compile_generic_call` consumes it to bind container element type
    /// params the LLVM-type-based inference can't (B-2026-07-02-41). See
    /// [`CallTypeSubsTable`].
    pub call_type_subs: CallTypeSubsTable,
    /// Set by the lowering pass from `TypeCheckResult.call_type_subs_mangle`:
    /// the ELEMENT-AWARE mono-mangle token per generic-call type-arg (`T` →
    /// `"Vec_i64"` / `"Vec_String"` / `"String"`), where `call_type_subs` above
    /// keeps only the head name (`"Vec"`). Codegen's `compile_generic_call`
    /// consumes it to give a distinct mono symbol to each builtin-collection
    /// whole-type-param instantiation that shares the `{ptr,i64,i64}` LLVM shape
    /// (B-2026-07-11-35 return-owned-param leg). Same `(offset, length)` keying
    /// as `call_type_subs`.
    pub call_type_subs_mangle: CallTypeSubsTable,
    /// Set by the lowering pass from `TypeCheckResult.call_type_subs_te`: the
    /// FULL resolved `TypeExpr` per generic-call type-arg, where
    /// `call_type_subs` above keeps only a head NAME and drops a nameless type
    /// argument entirely. Codegen's `compile_generic_call` threads it into the
    /// monomorph so `subst_monomorph_type_params` can resolve a bare `T` to its
    /// exact instantiation. See [`CallTypeSubsTeTable`].
    pub call_type_subs_te: CallTypeSubsTeTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: for
    /// every `Tensor[T, Shape]`-typed expression with statically-known
    /// rank, its element type + static dims. See [`TensorTypedExprsTable`].
    pub tensor_typed_exprs: TensorTypedExprsTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: for
    /// every `Column[T]`-typed expression, its element type. Codegen
    /// consumes this to learn a column expression's element type at
    /// construction sites and let-binding registration for unannotated
    /// bindings (e.g. a column-returning call). See
    /// [`ColumnTypedExprsTable`].
    pub column_typed_exprs: ColumnTypedExprsTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: spans of
    /// every expression whose Kāra type is a `Vector[T, N]` with an
    /// unsigned-integer element. Lets the SIMD codegen pick the unsigned
    /// compare predicate (`ult`/`ugt`) — the LLVM lane type is signless, so
    /// the value alone can't tell signed from unsigned.
    pub unsigned_vector_exprs: UnsignedVectorExprsTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: spans of
    /// every expression whose Kāra type is an unsigned integer (`u8`..`usize`).
    ///
    /// The scalar sibling of `unsigned_vector_exprs`, and it exists for the
    /// same reason: an LLVM `iN` is signless, so the value alone cannot say
    /// whether widening it to print (or to fill a wider slot) should zero- or
    /// sign-extend. Codegen answers that with `expr_is_unsigned_int`, which
    /// walks the expression SYNTACTICALLY — a suffixed literal, a variable's
    /// declared type name, a callee's declared return-type name. That walk is
    /// exact for concrete types and blind through a GENERIC: `fn idg[T](x: T)
    /// -> T` registers its return type as `T`, which is not a uint name, so
    /// `idg(200u8)` printed -56 while the interpreter printed 200
    /// (B-2026-08-14-3). The typechecker already knows the instantiated type;
    /// this table carries it across, so the answer no longer depends on
    /// whether the type is spelled concretely at the use site.
    ///
    /// Consulted as a FALLBACK, only where the syntactic walk finds nothing —
    /// see `expr_is_unsigned_int`. That ordering is load-bearing: the parser
    /// gives a `MethodCall` and a `FieldAccess` their RECEIVER's span, so a
    /// key here can describe an enclosing expression rather than the one being
    /// asked about, and the syntactic arms stay authoritative wherever they
    /// have an answer.
    pub unsigned_int_exprs: UnsignedIntExprsTable,
    /// Set by the lowering pass from `TypeCheckResult.cast_source_unsigned`:
    /// spans of `x as T` expressions whose SOURCE type is an unsigned integer.
    ///
    /// `unsigned_int_exprs` cannot answer this one. The parser gives a `Cast`
    /// its operand's span verbatim, so the cast's own TARGET type is the last
    /// write at that key — `idg(200u8) as i64` looks like an `i64`-typed
    /// expression and the operand's unsignedness is gone. The typechecker has
    /// both types in hand at the cast, so it records the verdict directly.
    pub cast_source_unsigned: UnsignedIntExprsTable,
    /// Set by the lowering pass from `TypeCheckResult.vector_method_receivers`:
    /// the span of every `Vector[T, N]` INSTANCE-METHOD call. Presence-only —
    /// the receiver's `(element, lanes)` is not needed here, just the fact that
    /// a vector method call lives at this span.
    ///
    /// Exists because `method_callee_types` cannot be trusted for this dispatch
    /// in a CHAIN. The parser sets `MethodCall.span == receiver.span`, so in
    /// `v.reduce_sum().to_string()` both calls share one key and the outer
    /// insert clobbers the inner `Vector.reduce_sum` — after which codegen's
    /// method-segment guard correctly rejects the `f32.to_string` key for the
    /// inner call and the vector dispatch falls through entirely
    /// (B-2026-07-29-7). This table is immune: only the vector call writes it,
    /// so a hit at the span plus a method name in the Vector instance set is an
    /// unambiguous signal. Same rationale and shape as `unsigned_vector_exprs`,
    /// which folds in the sibling `vector_method_receivers` fix for the *type*
    /// half of the same collision.
    pub vector_method_call_spans: VectorMethodCallSpansTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: spans of
    /// every expression whose Kāra type is a `Vector[T, N]`, regardless of
    /// element type.
    ///
    /// The PRESENCE sibling of `unsigned_vector_exprs`, which only records the
    /// unsigned-element subset and so cannot answer "is this a vector at all".
    /// Codegen needs that question for f-string interpolation: an LLVM
    /// `<N x T>` is recoverable from the compiled value, but the arm has to
    /// decide whether to compile the part as a vector BEFORE compiling it,
    /// since the scalar fallback would otherwise read the aggregate as a
    /// pointer or a lone lane (B-2026-08-29-52).
    ///
    /// Deliberately NOT folded together with `vector_method_receivers` the way
    /// `unsigned_vector_exprs` is. That fold exists because a `MethodCall`
    /// shares its receiver's span and the unsigned table wants the RECEIVER's
    /// element signedness. Here the question is about the expression's own
    /// type, and `v.reduce_min()` is an `f32`, not a vector — folding
    /// receivers in would make the renderer treat a scalar call result as a
    /// vector.
    pub vector_typed_exprs: VectorTypedExprsTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: for
    /// every expression whose Kāra type is a `Named` struct, maps
    /// `(offset, length)` to the canonical struct name. Lets codegen
    /// recover the source-level struct identity from a value alone (the
    /// LLVM struct type doesn't carry the name back) so `sort_by_key`
    /// can dispatch field-aware compares for struct keys with mixed
    /// integer / `String` fields.
    pub expr_struct_type_names: ExprStructTypeNamesTable,
    /// Set by the lowering pass: for every expression whose Kāra type
    /// is a struct with a user `impl Ord for T`, maps span → canonical
    /// `"Type.cmp"` callee key. Lets codegen route `sort_by_key` keys to
    /// the user's `cmp` function (via direct call) rather than the
    /// derive-equivalent field cascade, preserving custom orderings
    /// (e.g. reverse, multi-key tiebreaks).
    pub user_ord_typed_exprs: UserOrdTypedExprsTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: surface
    /// `TypeExpr` per `Vec[T]` / `Slice[T]` / `Array[T, N]`-typed expression
    /// (borrows peeled). Lets the `==` / `!=` intercept route a bare sequence
    /// operand to its content comparator instead of `compile_binop`'s
    /// field-count dispatch, which mistook a `Vec` for a `String`, or its
    /// pointer / non-comparable arms, which refused `Slice` and `Array`
    /// outright. See [`SeqEqOperandTypesTable`].
    pub seq_eq_operand_types: SeqEqOperandTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: surface
    /// `TypeExpr` per heap-owning *temporary* expression (Vec/String,
    /// Map/Set, shared-struct RC box). Consumed by codegen's
    /// `materialize_owned_temp` to scope-drop unnamed temporaries. See
    /// [`OwnedTempDropsTable`].
    pub owned_temp_drops: OwnedTempDropsTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: pointee
    /// `TypeExpr` per raw-pointer-typed (`*const T` / `*mut T`) expression,
    /// keyed by span. Consumed by codegen's unary-deref arm to `load` through a
    /// raw pointer rather than yield the address. See
    /// [`RawPointerPointeeTypesTable`].
    pub raw_pointer_pointee_types: RawPointerPointeeTypesTable,
    /// Set by the lowering pass from `TypeCheckResult.expr_types`: surface
    /// `TypeExpr` per generic `Named` instantiation expression (`Option[String]`,
    /// `Result[i64, AllocError]`, …). Consumed by codegen's heap-payload enum
    /// `==` (`compile_enum_eq`) to recover the concrete type argument a generic
    /// enum's variant payload was instantiated with. See
    /// [`EnumInstTypeExprsTable`].
    pub enum_inst_type_exprs: EnumInstTypeExprsTable,
    /// Sibling of [`enum_inst_type_exprs`](Self::enum_inst_type_exprs) for the
    /// COMPLEMENT case: arg-less (concrete, non-generic) `Named` types — a user
    /// `enum Json { … }` or `struct Point { … }`, keyed by expression span.
    /// `enum_inst_type_exprs` deliberately excludes these (its consumers degrade
    /// safely to the word-wise path for a concrete enum), but the `?`-Ok-payload
    /// reconstruction (`reconstruct_question_ok_payload`) needs the payload's real
    /// type to rebuild a MULTI-WORD value — without it, `?` on `Result[Json, E]`
    /// truncated the 4-word `Json` Ok payload to its first word (B-2026-07-11-7).
    /// Consumed ONLY by that reconstruction, so the extra non-`?` entries are inert.
    pub concrete_named_type_exprs: EnumInstTypeExprsTable,
    /// Inferred type of each module-level `let` binding's value expression, keyed
    /// by binding NAME. Populated by lowering from the typechecker's `expr_types`.
    /// Codegen uses it to size the global for a COMPUTED, un-annotated binding
    /// (`let DOUBLED = COUNT * 2;`) — the typechecker is the source of truth for
    /// the type, so codegen never re-infers it (which could diverge). An
    /// annotated binding uses its `: TYPE` directly and never consults this.
    pub module_binding_types: std::collections::HashMap<String, TypeExpr>,
    /// Set by the lowering pass from
    /// `TypeCheckResult.pattern_binding_borrow_modes`. Consumed by codegen
    /// to apply the ref-binding shim at match-arm leaf bindings under a
    /// `ref` / `mut ref` scrutinee. Empty entries mean owned bindings.
    pub pattern_binding_borrow_modes: PatternBindingBorrowModesTable,
    /// Set by the cli pipeline after effectcheck (slice 8ab); empty
    /// otherwise. Per-call-site effect-variable substitutions for
    /// `with E`-bearing callees. Slice 8y consumes this to gate
    /// per-mono state-machine emission on whether the resolved per-call
    /// effects include any network-yield verb. See `CallEffectSubsTable`
    /// type docs for the encoding rationale.
    pub call_effect_subs: CallEffectSubsTable,
    /// Set by the cli pipeline after effectcheck (slice 8y); empty
    /// otherwise. Names of callees whose declared effects are
    /// `DeclaredEffects::Polymorphic` only — purely `with E` (or
    /// `with _`) with no static fixed portion. For these callees the
    /// `callee_network_yield_effect` table flags them conservatively
    /// as network-yield candidates (any monomorphization MIGHT bind
    /// `E` to `sends(Network)` / `receives(Network)`), so the
    /// state-machine transform fires for every call site by default.
    /// When this set contains the callee's name AND
    /// `call_effect_subs[span]` resolves every `E` binding to a
    /// non-network effect set, the per-mono caller-side state-machine
    /// intercept can be skipped in favor of a direct call (slice 8y
    /// optimization). `PolymorphicWithFixed` callees are intentionally
    /// NOT in this set — their fixed portion may carry static
    /// network-yield effects (`with sends(Network) + E`), so codegen
    /// must conservatively keep the intercept for every call site of
    /// those.
    pub callee_purely_polymorphic_effects: CalleePurelyPolymorphicEffectsSet,
    /// Set by the lowering pass from `TypeCheckResult.drop_method_keys`;
    /// empty otherwise. Maps each user type with an `impl Drop` to its
    /// canonical drop-method key `"<Type>.drop"`. Codegen consumes this to
    /// synthesize per-type `karac_drop_<Type>` wrapper functions that
    /// invoke the user-defined drop body. Prereq.2 of the user-`impl Drop`
    /// dispatch slice (phase-7-codegen.md § User-`impl Drop` dispatch).
    pub drop_method_keys: DropMethodKeysTable,
}

mod exprs;
mod items;
mod patterns;
mod stmts;
mod types;
pub use exprs::*;
pub use items::*;
pub use patterns::*;
pub use stmts::*;
pub use types::*;

// ── Closure capture-mutation analysis (design.md Rule 2) ─────────────
//
// A bare closure that MUTATES a captured name captures it by `mut ref`
// (read → ref, mutate → mut ref). Both backends need to know WHICH
// captured names a closure body mutates: the interpreter aliases those
// slots (promotes to a shared cell) so writes propagate; codegen refuses a
// stored closure that mutates a capture (by-value env capture can't
// propagate) rather than silently drop the write. These are pure AST walks
// shared by both — B-2026-07-11-23.

/// The root binding name of an assignment target place expression
/// (`c` → `c`; `c.f` / `c[i]` / `c.0` → `c`). `None` for a non-place root.
/// Whether a `let`'s pattern and value are the same names, `n` and `n`,
/// or a tuple of them, `(a, b)` and `(a, b)`: a binding of each name to
/// itself.
pub fn binds_names_to_themselves(pattern: &Pattern, value: &Expr) -> bool {
    match (&pattern.kind, &value.kind) {
        (PatternKind::Binding(name), ExprKind::Identifier(read)) => name == read,
        (PatternKind::Tuple(patterns), ExprKind::Tuple(values)) => {
            !patterns.is_empty()
                && patterns.len() == values.len()
                && patterns
                    .iter()
                    .zip(values)
                    .all(|(p, v)| binds_names_to_themselves(p, v))
        }
        _ => false,
    }
}

pub fn assign_target_root(target: &Expr) -> Option<String> {
    match &target.kind {
        ExprKind::Identifier(n) => Some(n.clone()),
        ExprKind::FieldAccess { object, .. }
        | ExprKind::TupleIndex { object, .. }
        | ExprKind::Index { object, .. } => assign_target_root(object),
        _ => None,
    }
}

/// Collect the root identifier of every assignment target reachable in
/// `block` (recursing into nested blocks and closures). No scope tracking:
/// callers intersect the result with a scope-correct free-variable set, so a
/// recorded name that is actually a local / parameter is filtered out there.
pub fn collect_assigned_roots_block(block: &Block, out: &mut std::collections::HashSet<String>) {
    for stmt in &block.stmts {
        match &stmt.kind {
            StmtKind::Assign { target, value } | StmtKind::CompoundAssign { target, value, .. } => {
                if let Some(root) = assign_target_root(target) {
                    out.insert(root);
                }
                collect_assigned_roots_expr(target, out);
                collect_assigned_roots_expr(value, out);
            }
            StmtKind::Let { value, .. } => collect_assigned_roots_expr(value, out),
            StmtKind::LetElse {
                value, else_block, ..
            } => {
                collect_assigned_roots_expr(value, out);
                collect_assigned_roots_block(else_block, out);
            }
            StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => {
                collect_assigned_roots_block(body, out)
            }
            StmtKind::Expr(e) => collect_assigned_roots_expr(e, out),
            StmtKind::LetUninit { .. } => {}
            StmtKind::MultiAssign { .. } => {}
        }
    }
    if let Some(final_expr) = &block.final_expr {
        collect_assigned_roots_expr(final_expr, out);
    }
}

/// Sibling of [`collect_assigned_roots_block`] for expressions.
pub fn collect_assigned_roots_expr(expr: &Expr, out: &mut std::collections::HashSet<String>) {
    match &expr.kind {
        ExprKind::Identifier(_)
        | ExprKind::Path { .. }
        | ExprKind::Integer(_, _)
        | ExprKind::Float(_, _)
        | ExprKind::Bool(_)
        | ExprKind::CharLit(_)
        | ExprKind::ByteLit(_)
        | ExprKind::ByteStringLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::CStringLit { .. }
        | ExprKind::SelfValue
        | ExprKind::SelfType
        | ExprKind::PipePlaceholder
        | ExprKind::Continue { .. }
        | ExprKind::OffsetOf { .. }
        | ExprKind::Error => {}
        ExprKind::InterpolatedStringLit(parts) => {
            for part in parts {
                if let ParsedInterpolationPart::Expr(e, _) = part {
                    collect_assigned_roots_expr(e, out);
                }
            }
        }
        ExprKind::Binary { left, right, .. }
        | ExprKind::NilCoalesce { left, right }
        | ExprKind::Pipe { left, right } => {
            collect_assigned_roots_expr(left, out);
            collect_assigned_roots_expr(right, out);
        }
        ExprKind::Unary { operand, .. } => collect_assigned_roots_expr(operand, out),
        ExprKind::Call { callee, args } => {
            collect_assigned_roots_expr(callee, out);
            for arg in args {
                collect_assigned_roots_expr(&arg.value, out);
            }
        }
        ExprKind::MethodCall { object, args, .. } => {
            collect_assigned_roots_expr(object, out);
            for arg in args {
                collect_assigned_roots_expr(&arg.value, out);
            }
        }
        ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
            collect_assigned_roots_expr(object, out);
        }
        ExprKind::OptionalChain { object, args, .. } => {
            collect_assigned_roots_expr(object, out);
            if let Some(args) = args {
                for arg in args {
                    collect_assigned_roots_expr(&arg.value, out);
                }
            }
        }
        ExprKind::Index { object, index } => {
            collect_assigned_roots_expr(object, out);
            collect_assigned_roots_expr(index, out);
        }
        ExprKind::Block(b) | ExprKind::Comptime(b) => collect_assigned_roots_block(b, out),
        ExprKind::If {
            condition,
            then_block,
            else_branch,
        } => {
            collect_assigned_roots_expr(condition, out);
            collect_assigned_roots_block(then_block, out);
            if let Some(eb) = else_branch {
                collect_assigned_roots_expr(eb, out);
            }
        }
        ExprKind::IfLet {
            value,
            then_block,
            else_branch,
            ..
        } => {
            collect_assigned_roots_expr(value, out);
            collect_assigned_roots_block(then_block, out);
            if let Some(eb) = else_branch {
                collect_assigned_roots_expr(eb, out);
            }
        }
        ExprKind::While {
            condition, body, ..
        } => {
            collect_assigned_roots_expr(condition, out);
            collect_assigned_roots_block(body, out);
        }
        ExprKind::WhileLet { value, body, .. } => {
            collect_assigned_roots_expr(value, out);
            collect_assigned_roots_block(body, out);
        }
        ExprKind::Loop { body, .. } | ExprKind::LabeledBlock { body, .. } => {
            collect_assigned_roots_block(body, out)
        }
        ExprKind::For { iterable, body, .. } => {
            collect_assigned_roots_expr(iterable, out);
            collect_assigned_roots_block(body, out);
        }
        ExprKind::Match { scrutinee, arms } => {
            collect_assigned_roots_expr(scrutinee, out);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    collect_assigned_roots_expr(g, out);
                }
                collect_assigned_roots_expr(&arm.body, out);
            }
        }
        ExprKind::Closure { body, .. } => collect_assigned_roots_expr(body, out),
        ExprKind::Tuple(items)
        | ExprKind::ArrayLiteral(items)
        | ExprKind::PrefixCollectionLiteral { items, .. } => {
            for it in items {
                collect_assigned_roots_expr(it, out);
            }
        }
        ExprKind::RepeatLiteral { value, count, .. } => {
            collect_assigned_roots_expr(value, out);
            collect_assigned_roots_expr(count, out);
        }
        ExprKind::MapLiteral { entries, .. } => {
            for (k, v) in entries {
                collect_assigned_roots_expr(k, out);
                collect_assigned_roots_expr(v, out);
            }
        }
        ExprKind::StructLiteral { fields, spread, .. } => {
            for f in fields {
                collect_assigned_roots_expr(&f.value, out);
            }
            if let Some(s) = spread {
                collect_assigned_roots_expr(s, out);
            }
        }
        ExprKind::Return(opt) | ExprKind::Break { value: opt, .. } => {
            if let Some(e) = opt {
                collect_assigned_roots_expr(e, out);
            }
        }
        ExprKind::Question(inner) | ExprKind::Cast { expr: inner, .. } => {
            collect_assigned_roots_expr(inner, out);
        }
        ExprKind::Range { start, end, .. } => {
            if let Some(s) = start {
                collect_assigned_roots_expr(s, out);
            }
            if let Some(e) = end {
                collect_assigned_roots_expr(e, out);
            }
        }
        ExprKind::Par(b)
        | ExprKind::Seq(b)
        | ExprKind::Unsafe(b)
        | ExprKind::Try(b)
        | ExprKind::Providers { body: b, .. } => collect_assigned_roots_block(b, out),
        ExprKind::Lock { mutex, body, .. } => {
            collect_assigned_roots_expr(mutex, out);
            collect_assigned_roots_block(body, out);
        }
    }
}

/// The curated set of built-in collection methods that DEFINITELY mutate their
/// receiver in place. Used by closure capture-mode inference (design.md § Closures
/// Rule 2: a `mut ref self` method call captures its receiver by mut-ref) in BOTH
/// backends — codegen's `mutref_caps` and the interpreter's `SharedCell` wrap set.
/// Deliberately conservative: every entry provably writes the receiver, and a
/// read-only method (`len` / `get` / `iter` / `contains` / `first` / …) is absent,
/// so it never over-marks a capture (which would wrongly force a by-reference
/// capture and, in codegen, trip the escaping-closure rejection). B-2026-07-15-13.
pub fn is_mutating_collection_method(method: &str) -> bool {
    // The fallible twins (`try_push`, `try_extend_from_slice`) write what
    // the plain ones do. Without `extend_from_slice` and these, MIR borrowed
    // the receiver shared, so auto-par ran two appends to one buffer as
    // tasks at once and check let a `ref` parameter be appended to
    // (B-2026-10-28-5).
    let method = method.strip_prefix("try_").unwrap_or(method);
    matches!(
        method,
        "push"
            | "extend_from_slice"
            | "pop"
            | "push_back"
            | "push_front"
            | "pop_back"
            | "pop_front"
            | "push_str"
            | "insert"
            | "insert_str"
            | "remove"
            | "swap_remove"
            | "clear"
            | "truncate"
            | "reserve"
            | "reserve_exact"
            | "reverse"
            | "sort"
            | "sort_desc"
            | "sort_by"
            | "sort_by_key"
            | "swap"
            | "extend"
            | "retain"
            | "dedup"
            | "dedup_by"
            | "dedup_by_key"
            | "split_off"
            | "resize"
            | "append"
            | "fill"
    )
}

/// Collect the root identifier of every collection mutated in `block` through a
/// mutating built-in method (`acc.push(x)` → `acc`). Companion to
/// [`collect_assigned_roots_block`] (which handles `=` / `[i] =` targets only);
/// closure capture-mode inference unions both and intersects with the closure's
/// free-variable set so a captured collection touched by `push` / `insert` / …
/// is classified `mut ref` (design.md Rule 2) — the method-mutation sibling of
/// the direct-assignment detection. Walks nested blocks / control flow /
/// closures. B-2026-07-15-13.
pub fn collect_mut_method_receiver_roots_block(
    block: &Block,
    out: &mut std::collections::HashSet<String>,
) {
    for stmt in &block.stmts {
        match &stmt.kind {
            StmtKind::Assign { target, value } | StmtKind::CompoundAssign { target, value, .. } => {
                collect_mut_method_receiver_roots_expr(target, out);
                collect_mut_method_receiver_roots_expr(value, out);
            }
            StmtKind::Let { value, .. } => collect_mut_method_receiver_roots_expr(value, out),
            StmtKind::LetElse {
                value, else_block, ..
            } => {
                collect_mut_method_receiver_roots_expr(value, out);
                collect_mut_method_receiver_roots_block(else_block, out);
            }
            StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => {
                collect_mut_method_receiver_roots_block(body, out)
            }
            StmtKind::Expr(e) => collect_mut_method_receiver_roots_expr(e, out),
            StmtKind::LetUninit { .. } | StmtKind::MultiAssign { .. } => {}
        }
    }
    if let Some(final_expr) = &block.final_expr {
        collect_mut_method_receiver_roots_expr(final_expr, out);
    }
}

/// Expression sibling of [`collect_mut_method_receiver_roots_block`].
pub fn collect_mut_method_receiver_roots_expr(
    expr: &Expr,
    out: &mut std::collections::HashSet<String>,
) {
    match &expr.kind {
        ExprKind::MethodCall {
            object,
            method,
            args,
            ..
        } => {
            if is_mutating_collection_method(method) {
                if let Some(root) = assign_target_root(object) {
                    out.insert(root);
                }
            }
            collect_mut_method_receiver_roots_expr(object, out);
            for arg in args {
                collect_mut_method_receiver_roots_expr(&arg.value, out);
            }
        }
        ExprKind::InterpolatedStringLit(parts) => {
            for part in parts {
                if let ParsedInterpolationPart::Expr(e, _) = part {
                    collect_mut_method_receiver_roots_expr(e, out);
                }
            }
        }
        ExprKind::Binary { left, right, .. }
        | ExprKind::NilCoalesce { left, right }
        | ExprKind::Pipe { left, right } => {
            collect_mut_method_receiver_roots_expr(left, out);
            collect_mut_method_receiver_roots_expr(right, out);
        }
        ExprKind::Unary { operand, .. } => collect_mut_method_receiver_roots_expr(operand, out),
        ExprKind::Call { callee, args } => {
            collect_mut_method_receiver_roots_expr(callee, out);
            for arg in args {
                collect_mut_method_receiver_roots_expr(&arg.value, out);
            }
        }
        ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
            collect_mut_method_receiver_roots_expr(object, out);
        }
        ExprKind::Index { object, index } => {
            collect_mut_method_receiver_roots_expr(object, out);
            collect_mut_method_receiver_roots_expr(index, out);
        }
        ExprKind::Block(b)
        | ExprKind::Comptime(b)
        | ExprKind::Unsafe(b)
        | ExprKind::Try(b)
        | ExprKind::Par(b)
        | ExprKind::Seq(b) => collect_mut_method_receiver_roots_block(b, out),
        ExprKind::If {
            condition,
            then_block,
            else_branch,
        } => {
            collect_mut_method_receiver_roots_expr(condition, out);
            collect_mut_method_receiver_roots_block(then_block, out);
            if let Some(eb) = else_branch {
                collect_mut_method_receiver_roots_expr(eb, out);
            }
        }
        ExprKind::IfLet {
            value,
            then_block,
            else_branch,
            ..
        } => {
            collect_mut_method_receiver_roots_expr(value, out);
            collect_mut_method_receiver_roots_block(then_block, out);
            if let Some(eb) = else_branch {
                collect_mut_method_receiver_roots_expr(eb, out);
            }
        }
        ExprKind::While {
            condition, body, ..
        } => {
            collect_mut_method_receiver_roots_expr(condition, out);
            collect_mut_method_receiver_roots_block(body, out);
        }
        ExprKind::WhileLet { value, body, .. } => {
            collect_mut_method_receiver_roots_expr(value, out);
            collect_mut_method_receiver_roots_block(body, out);
        }
        ExprKind::Loop { body, .. } | ExprKind::LabeledBlock { body, .. } => {
            collect_mut_method_receiver_roots_block(body, out)
        }
        ExprKind::For { iterable, body, .. } => {
            collect_mut_method_receiver_roots_expr(iterable, out);
            collect_mut_method_receiver_roots_block(body, out);
        }
        ExprKind::Match { scrutinee, arms } => {
            collect_mut_method_receiver_roots_expr(scrutinee, out);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    collect_mut_method_receiver_roots_expr(g, out);
                }
                collect_mut_method_receiver_roots_expr(&arm.body, out);
            }
        }
        ExprKind::Closure { body, .. } => collect_mut_method_receiver_roots_expr(body, out),
        ExprKind::Question(inner) | ExprKind::Cast { expr: inner, .. } => {
            collect_mut_method_receiver_roots_expr(inner, out);
        }
        ExprKind::Lock { mutex, body, .. } => {
            collect_mut_method_receiver_roots_expr(mutex, out);
            collect_mut_method_receiver_roots_block(body, out);
        }
        ExprKind::Tuple(items)
        | ExprKind::ArrayLiteral(items)
        | ExprKind::PrefixCollectionLiteral { items, .. } => {
            for it in items {
                collect_mut_method_receiver_roots_expr(it, out);
            }
        }
        ExprKind::StructLiteral { fields, spread, .. } => {
            for f in fields {
                collect_mut_method_receiver_roots_expr(&f.value, out);
            }
            if let Some(s) = spread {
                collect_mut_method_receiver_roots_expr(s, out);
            }
        }
        _ => {}
    }
}

/// B-2026-09-17-36 — whether `stmt` is a statement whose END is where a fresh
/// temp read through a projection inside it dies, so that both backends run the
/// temp's `Drop` bodies there (`println(mkw(7).b);`, `let x = mk().s.len();`).
///
/// Straight-line statements and branch statements. A LOOP statement evaluates
/// its condition any number of times before it ends, and a temp read there
/// would reach its end once per evaluation on one backend and once in total on
/// the other; declining it keeps both at today's behaviour. An `if` / `if let`
/// / `match` statement evaluates its condition or scrutinee exactly once, so a
/// temp read there dies once, at the statement's end, where the named spelling
/// (`let t = mkw(3); match t.b { .. }`) runs its bodies (B-2026-09-25-44).
/// Statements nested inside a branch or loop body are statements of their own
/// and answer for themselves.
///
/// One predicate for both backends, for the reason [`is_error_exit_value`]
/// gives: two copies of this rule disagreeing would be a run-vs-build
/// divergence manufactured out of an agreed loss.
pub fn stmt_ends_freshtemp_reads(stmt: &Stmt) -> bool {
    match &stmt.kind {
        StmtKind::Let { .. } | StmtKind::Assign { .. } | StmtKind::CompoundAssign { .. } => true,
        StmtKind::Expr(e) => matches!(
            &e.kind,
            ExprKind::Call { .. }
                | ExprKind::MethodCall { .. }
                | ExprKind::Return(_)
                | ExprKind::Binary { .. }
                | ExprKind::Unary { .. }
                | ExprKind::If { .. }
                | ExprKind::IfLet { .. }
                | ExprKind::Match { .. }
        ),
        _ => false,
    }
}

/// B-2026-09-26-6 — the same rule for a function body's TAIL EXPRESSION, which
/// is not a statement and so had no end at which a fresh temp read inside it
/// could die: `fn p1() -> i64 { mkw(9).b + 0 }` ran none of the temp's bodies
/// on any backend, where `let k = mkw(9).b + 0;` runs them at the `let`'s end.
/// Both backends open one level around a body's tail when this holds and close
/// it once the tail's value exists, before the body's own scope exit.
///
/// The shapes a bare-expression statement admits, plus an `if` / `if let` /
/// `match` tail: a body's tail runs once per call, so a read in its condition,
/// scrutinee or taken arm dies once, and a read on an arm that did not run is
/// behind the temp's flag on both backends. The STATEMENT predicate above keeps
/// its narrower set, so branch statements are unchanged. A bare projection tail
/// (`mkw(9).b`) is not in the set because it is CONSUMED instead
/// (B-2026-09-25-42). An inner block joined the set with B-2026-09-26-14, whose
/// codegen consumes a projection at a block's tail and so ran the temp's bodies
/// there; admitting the block here gives the interpreter the same level.
pub fn tail_ends_freshtemp_reads(e: &Expr) -> bool {
    matches!(
        &e.kind,
        ExprKind::Call { .. }
            | ExprKind::MethodCall { .. }
            | ExprKind::Return(_)
            | ExprKind::Binary { .. }
            | ExprKind::Unary { .. }
            | ExprKind::If { .. }
            | ExprKind::IfLet { .. }
            | ExprKind::Match { .. }
            | ExprKind::Block(_)
    )
}

/// B-2026-09-27-104 — whether a call argument is a BRANCH WRAPPER, the shape
/// whose arm tails the conditional-move seeding (`note_escaping_site`'s call
/// arm) has to reach. The cheap pre-test both backends run as a call starts,
/// before asking the full minting question.
pub fn is_branch_wrapper_expr(e: &Expr) -> bool {
    matches!(
        &e.kind,
        ExprKind::If { .. }
            | ExprKind::IfLet { .. }
            | ExprKind::Match { .. }
            | ExprKind::Block(_)
            | ExprKind::Seq(_)
            | ExprKind::Unsafe(_)
            | ExprKind::LabeledBlock { .. }
    )
}

/// B-2026-09-23-24 — the bare identifiers a branching `let` initializer hands
/// to its binding: the arm tails of an `if` / `if let` / `match` / block,
/// followed through nested branches, as `(name, (span offset, span length))`.
/// Empty for an initializer that is not a branch, which the rebind sites
/// already decide statically. Shared so both backends ask the same tails.
pub fn branch_identifier_tails(e: &Expr) -> Vec<(String, (usize, usize))> {
    fn walk(e: &Expr, out: &mut Vec<(String, (usize, usize))>) {
        match &e.kind {
            ExprKind::Identifier(n) => out.push((n.clone(), (e.span.offset, e.span.length))),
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
                    walk(t, out);
                }
                if let Some(x) = else_branch {
                    walk(x, out);
                }
            }
            ExprKind::Match { arms, .. } => {
                for arm in arms {
                    walk(&arm.body, out);
                }
            }
            ExprKind::Block(b) => {
                if let Some(t) = &b.final_expr {
                    walk(t, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    if matches!(
        &e.kind,
        ExprKind::If { .. } | ExprKind::IfLet { .. } | ExprKind::Match { .. } | ExprKind::Block(_)
    ) {
        walk(e, &mut out);
    }
    out
}

/// B-2026-09-17-36 — whether `object`, the receiver of a field projection,
/// produces a value nothing else owns, so its `Drop` bodies are owed when the
/// enclosing statement ends. A free-function or method CALL, minus the accessor
/// shapes whose result aliases a container's element: `get` / `first` / `last`
/// themselves, and an `unwrap`-family call over one of them (a `Map.get(k)`
/// result is value-typed but still the map's stored value).
///
/// Shared by both backends, for the reason [`stmt_ends_freshtemp_reads`] is.
pub fn projection_reads_fresh_temp(object: &Expr) -> bool {
    fn is_accessor(m: &str) -> bool {
        matches!(m, "get" | "first" | "last")
    }
    match &object.kind {
        ExprKind::Call { .. } => true,
        ExprKind::MethodCall {
            object: recv,
            method,
            ..
        } => {
            if is_accessor(method) {
                return false;
            }
            let unwraps = matches!(
                method.as_str(),
                "unwrap" | "expect" | "unwrap_or" | "unwrap_or_else" | "unwrap_or_default"
            );
            !(unwraps
                && matches!(&recv.kind, ExprKind::MethodCall { method: m, .. } if is_accessor(m)))
        }
        _ => false,
    }
}

/// Whether `expr` is the SYNTACTIC shape of an error-exit value: `Err(...)`,
/// `Result.Err(...)`, `None`, or `Option.None`. These are the four shapes a
/// `Result`- or `Option`-returning function can produce at a `return` site or
/// as its tail expression to leave via the failure path, and they are what
/// decides whether an in-scope `errdefer` fires (design.md § `defer` and
/// `errdefer`).
///
/// **Deliberately syntactic, and deliberately SHARED.** The check inspects the
/// expression's shape, not the value it evaluates to: `Err(e)` is an error exit
/// but `if c { Err(e) } else { Ok(v) }` is not, even when the condition makes it
/// produce the same value at runtime. Codegen chose that rule (the typechecker
/// has already gated where `errdefer` is legal, so the path segments are enough)
/// and pinned it in tests; the interpreter now reads the SAME predicate rather
/// than re-deriving one, because the two rules disagreeing is exactly the bug
/// this function was extracted to fix — the interpreter classified every tail as
/// a normal exit and silently skipped the cleanup the compiled binary ran
/// (B-2026-08-23-9).
///
/// Living in `ast.rs` keeps codegen containment intact: it is a plain AST
/// predicate over `ExprKind`, with no backend types, so the `--features llvm`
/// module and the tree-walk interpreter can both call it.
pub fn is_error_exit_value(expr: &Expr) -> bool {
    fn last_segment_is(segments: &[String], name: &str) -> bool {
        segments.last().is_some_and(|s| s == name)
    }
    match &expr.kind {
        ExprKind::Call { callee, .. } => match &callee.kind {
            ExprKind::Path { segments, .. } => last_segment_is(segments, "Err"),
            ExprKind::Identifier(name) => name == "Err",
            _ => false,
        },
        ExprKind::Path { segments, .. } => last_segment_is(segments, "None"),
        ExprKind::Identifier(name) => name == "None",
        _ => false,
    }
}
