//! Control-flow graph construction for Kāra function bodies.
//!
//! Per design.md § Part 4 RC Dataflow Specification: the RC fallback pass
//! requires a structured CFG with a dominator tree. This module lowers a
//! function body's AST into a basic-block CFG, recording the use-sites
//! (read or consume) of each binding within each block.
//!
//! Kāra has no `goto`; every control-flow construct (`if`, `match`,
//! `while`, `for`, `loop`, `break`, `continue`, `return`, `?`) lowers to
//! a structured, reducible CFG. The graph this module produces is the
//! input to:
//!  - the dominator tree pass (`src/dominator.rs`), and
//!  - the formal RC-condition check `∃C∃U with U ≠ C, ¬dom(C,U) ∧ ¬dom(U,C)`
//!    that replaces the linear forward state machine in `src/ownership.rs`.
//!
//! ## Status
//!
//! Round 12.7 ships the foundational CFG builder with use-site collection,
//! exercised in unit tests. Integration into `ownership.rs` is staged in a
//! subsequent round — the existing linear forward state machine continues
//! to drive RC fallback decisions until the new pass is wired through.

use crate::ast::{
    Block, Expr, ExprKind, ParsedInterpolationPart, Pattern, PatternKind, Stmt, StmtKind,
};
use crate::resolver::SpanKey;
use crate::token::Span;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::HashMap;

pub type BlockId = usize;

/// One projection step of a place expression, distinguishing the
/// statically-disjoint forms (named struct field, tuple index) from the
/// dynamically-aliasing form (array/slice index). Used by the predicate's
/// partial-move disjointness check (B-2026-07-02-25): consuming `b.left`
/// and `b.right`, or `t.0` and `t.1`, touches disjoint sub-places, so the
/// two consumes must not pair into a use-after-move — but `v[i]` and
/// `v[j]` may alias at runtime, so index steps conservatively overlap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaceSeg {
    /// `.field` — a named struct field. Two different field names are
    /// statically disjoint.
    Field(String),
    /// `.0` / `.1` — a tuple position. Two different positions are
    /// statically disjoint.
    TupleIndex(usize),
    /// `[..]` — an array/slice index or range. Indices are not statically
    /// distinguished; any two `Index` steps conservatively overlap.
    Index,
}

/// A place path relative to a root binding: the projection steps applied
/// to reach the sub-place a use touches (empty = the whole binding).
pub type PlacePath = Vec<PlaceSeg>;

/// Whether two place paths under the SAME root are provably disjoint —
/// i.e. neither is a prefix of the other and they diverge at a
/// statically-distinguishing step (distinct field names or tuple
/// positions). Any divergence involving an `Index` step is treated as a
/// potential overlap (returns `false`), since indices are not statically
/// resolved. Equal paths and prefix-related paths are NOT disjoint (the
/// whole overlaps its parts, and a part overlaps itself). This mirrors the
/// borrow checker's `places_overlap` place algebra, extended with tuple-
/// position distinction (`Projection::Index` there conflates tuple and
/// array indices; here `TupleIndex` is precise).
/// The place of the consume at `consume` that a witness pairs with the use
/// at `use_span` of `binding`: the part it overlaps, when the leaf moves
/// several parts (a destructuring pattern, B-2026-11-25-45).
pub fn witness_consume_place(
    cfg: &Cfg,
    binding: &str,
    consume: Span,
    use_span: Span,
) -> Option<PlacePath> {
    let sites = || cfg.blocks.iter().flat_map(|b| b.uses.iter());
    let used = sites()
        .find(|u| u.binding == binding && u.span == use_span && u.kind != UseKind::Consume)
        .or_else(|| sites().find(|u| u.binding == binding && u.span == use_span))?;
    sites()
        .find(|c| {
            c.binding == binding
                && c.span == consume
                && c.kind == UseKind::Consume
                && !place_paths_disjoint(&c.place, &used.place)
        })
        .map(|c| c.place.clone())
}

pub fn place_paths_disjoint(a: &PlacePath, b: &PlacePath) -> bool {
    for (sa, sb) in a.iter().zip(b.iter()) {
        if sa == sb {
            continue;
        }
        // First differing step. Disjoint only if BOTH are statically-
        // distinguishing and differ; an `Index` on either side means we
        // cannot prove disjointness.
        return match (sa, sb) {
            (PlaceSeg::Field(x), PlaceSeg::Field(y)) => x != y,
            (PlaceSeg::TupleIndex(x), PlaceSeg::TupleIndex(y)) => x != y,
            // Distinct kinds at the same depth (a field vs a tuple index)
            // cannot arise for a well-typed place, but treat as disjoint
            // rather than overlapping — they name different projections.
            (PlaceSeg::Field(_), PlaceSeg::TupleIndex(_))
            | (PlaceSeg::TupleIndex(_), PlaceSeg::Field(_)) => true,
            // Any Index step: not statically resolvable → overlap.
            _ => false,
        };
    }
    // One path is a prefix of the other (or they are equal): they overlap.
    false
}

/// Whether a rebind of the place `reassigned` re-initializes everything a
/// consume of the place `consumed` took — true iff `reassigned` is a
/// prefix of, or equal to, `consumed`.
///
/// B-2026-08-04-18. A whole-element assignment (`t.0 = e`, `h.items = e`)
/// is a rebind of that element, so it kills a prior partial move OF that
/// element and re-arms it for later use. But it must NOT kill a move of
/// something WIDER: after `let a = t`, the statement `t.0 = e` writes into
/// an aggregate that no longer owns anything, and a later `t.1` read is a
/// genuine use-after-move. Prefix containment is exactly that distinction.
///
///   reassigned  consumed   covers?
///   []          [0]        yes — rebinding the whole binding re-inits its parts
///   [0]         [0]        yes — the element is written back wholesale
///   [0]         [0, x]     yes — writing `t.0` re-inits `t.0.x` with it
///   [0]         []         NO  — one element does not re-init the aggregate
///   [0, x]      [0]        NO  — a field of the element is not the element
///
/// Every Reassign the classifier recorded before B-2026-08-04-18 carries
/// the empty path, which is a prefix of everything, so their behavior is
/// unchanged — the predicate only narrows the NEW projection reassigns.
pub fn place_rebind_covers(reassigned: &PlacePath, consumed: &PlacePath) -> bool {
    reassigned.len() <= consumed.len()
        && reassigned.iter().zip(consumed.iter()).all(|(r, c)| r == c)
}

/// A use-site of a binding within a basic block.
#[derive(Debug, Clone)]
pub struct UseSite {
    pub binding: String,
    pub kind: UseKind,
    pub span: Span,
    /// Reason the use site was tagged `Consume`, populated by the
    /// classifier. Read sites carry `ConsumeOrigin::Direct` (it is
    /// never inspected for non-Consume kinds). Drives flavor labeling
    /// on `RcWitness` so the predicate-driven RC fallback path can
    /// emit `RcEntry` records with the correct `RcTrigger`.
    pub consume_origin: ConsumeOrigin,
    /// The sub-place of `binding` this use touches, relative to the root
    /// (empty = the whole binding). Populated for field-/tuple-path
    /// consumes so the predicate can skip pairing two provably-disjoint
    /// partial moves (`eval(b.left) + eval(b.right)`) — B-2026-07-02-25.
    /// A read of the whole binding, or any use the classifier didn't tag
    /// with a place, defaults to the empty path (overlaps everything), so
    /// whole-root uses still conflict with a prior partial consume.
    pub place: PlacePath,
    /// For a consume that is one only because an escaping or task closure
    /// captures the binding by move (a read in its body), that closure's
    /// span: the capture moves in once, at the closure's creation, so the
    /// read does not move it from a later use in the same body (v2 core
    /// §9.3, B-2026-10-25-14).
    pub capture_scope: Option<SpanKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UseKind {
    Read,
    Consume,
    /// Marker site for `name = expr;` where the LHS is a bare identifier
    /// (round 12.19). Acts as a *kill* in the predicate's per-binding
    /// dataflow: a prior Consume of the same binding is rebound by this
    /// reassignment, so subsequent uses are not use-after-move. The CFG
    /// records the marker at the assign-target's span; predicate
    /// consumers iterate consumes/uses ignoring this kind, then check
    /// whether a Reassign sits "between" any (C, U) pair before
    /// declaring a witness. Field/index assigns (`obj.f = ...`) do NOT
    /// emit this kind — those are partial mutations of the root, not
    /// rebindings of the binding.
    Reassign,
    /// Marker site for a `let name = expr;` binding introduction
    /// (B-2026-06-12-6 cluster 2). Like `Reassign`, it rebinds `name`
    /// to a fresh value — but for a `let` (a NEW binding / shadow),
    /// not an assignment. The predicate ignores it everywhere EXCEPT
    /// `loop_of_consume_candidates`, where a `Define` of the binding
    /// inside a natural loop suppresses the loop-of-consume rule: each
    /// iteration defines a fresh value, so consuming it is not a
    /// next-iteration use-after-move (the false positive that
    /// RC-fallback-boxed a loop-local `let a = Enum(..); consume(a)`
    /// and leaked its enum payload). Recorded AFTER the RHS uses, so a
    /// shadowing `let a = f(a)` still orders the old `a`'s consume
    /// before the new binding's `Define`. Skipped as a (C, U) partner
    /// in `first_witness` / `first_uam_witness`, and NOT treated as a
    /// `reassign_kills` kill, so the formal-RC / UAM outputs are
    /// unchanged — the only behavioral change is the loop-of-consume
    /// suppression.
    Define,
}

/// Why a Consume use-site was emitted. Defaulted to `Direct`; set to
/// `ClosureCapture` for capture-position consumes inside a closure
/// body, and to `ContainerStore` for owned (no-`mut`-marker) args of a
/// `mut ref self` method call (the trigger-3 sink-arg shape from round
/// 12.12). The classifier tags consumes during the AST walk; the CFG
/// builder threads the tag through `UseSite` so the predicate evaluator
/// can attach it to each `RcWitness` without a second AST pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumeOrigin {
    Direct,
    ClosureCapture,
    ContainerStore,
}

/// Bundled output of `crate::use_classifier::classify_function_body`.
///
/// `kinds` tags each binding-use leaf as `Read` or `Consume` (drives the
/// formal RC predicate's consume condition). `sink_arg_spans` lists the
/// argument-expression spans that the CFG must lower into a sibling sink
/// block of the call site rather than inline — round 12.12's structural
/// fix for trigger-3 (container store with subsequent use). The sink
/// pattern mirrors round 12.11's closure-body lowering: capture-position
/// consumes become dominance-incomparable with subsequent outer uses.
#[derive(Debug, Clone, Default)]
pub struct Classification {
    pub kinds: FxHashMap<SpanKey, UseKind>,
    pub sink_arg_spans: FxHashSet<SpanKey>,
    /// Per-Consume-span origin tag (round 12.14). Sparse: spans absent
    /// from the map default to `ConsumeOrigin::Direct`. Populated by
    /// the use classifier when a Consume identifier-leaf is recorded
    /// inside a closure body (`ClosureCapture`) or as the
    /// owned-arg of a `mut ref self` method call (`ContainerStore`).
    pub consume_origins: FxHashMap<SpanKey, ConsumeOrigin>,
    /// Per-closure-expression body consume index — phase-7-codegen.md
    /// line 45. Outer key is the closure expression's `SpanKey`; inner
    /// map is `binding name → first consume span seen inside that body`
    /// among identifier-leaves walked while `consume_origin_ctx ==
    /// ClosureCapture`. Lets the ownership pass's `Closure` arm decide
    /// each capture's mode (`Own` if consumed) without consulting the
    /// legacy state-machine's `ValueState::Moved` post-walk state.
    /// Includes consumes of inner-locals too — consumers filter against
    /// their `pre_live` set (only outer captures matter for mode).
    pub closure_capture_consumes: FxHashMap<SpanKey, HashMap<String, Span>>,
    /// Per-use-leaf place path (B-2026-07-02-25). Keyed by the ROOT
    /// identifier-leaf's `SpanKey`; value is the projection chain applied
    /// to reach the sub-place the use touches (e.g. `b.left` records
    /// `[Field("left")]` on `b`'s span, `t.0` records `[TupleIndex(0)]`
    /// on `t`'s span). Sparse: spans absent from the map default to the
    /// empty path (the whole binding). Threaded into `UseSite.place` by
    /// the CFG builder so the predicate can skip pairing disjoint partial
    /// moves of the same root.
    pub consume_places: FxHashMap<SpanKey, PlacePath>,
    /// Consume leaves that the v2 core treats as BORROWS: the right operand
    /// of `String` `+` (`fn add(ref self, other: ref String)`,
    /// `docs/core-semantics.md` §3.1). Legacy still classifies them as
    /// consumes, because its backends may move the operand; the strict
    /// commands drop any E0500 whose consume site is one of these.
    pub core_borrowed_spans: FxHashSet<SpanKey>,
    /// Index projections (`v[i]`) of a non-`Copy` element in a moving
    /// position: a tail, an argument to an owned parameter, a struct-literal
    /// field, a pushed value. Legacy copies the element silently; under the
    /// v2 core it is a move out of a place the collection still owns, which
    /// the strict commands reject (`docs/core-semantics.md` §3.7, C3).
    pub core_index_moves: Vec<crate::token::Span>,
    /// Method receivers that are borrowed places
    /// ([`crate::typechecker::TypeCheckResult::core_borrowed_receivers`])
    /// handed to a method taking `self` by value: a move out of a borrow
    /// (`docs/core-semantics.md` §3.7, C3).
    pub core_borrow_moves: Vec<crate::token::Span>,
    /// Places an escaping closure captures (so moves, §9.3) from behind a
    /// borrow, a `ref` or bare parameter, that are neither `Copy` nor a
    /// counted handle: a move out of the borrow (§3.7, B-2026-10-25-20). The
    /// place's span and its spelling.
    pub core_escaping_borrow_captures: Vec<(crate::token::Span, String)>,
    /// Consumed field projections (`h.o`), keyed by their root identifier's
    /// span: the projection's span and its source spelling.
    pub core_projection_consumes: FxHashMap<SpanKey, (crate::token::Span, String)>,
    /// Consumes that are one only because an escaping or task closure
    /// captures the binding by move, keyed by the use's span: the closure's
    /// span (see [`UseSite::capture_scope`]).
    pub core_capture_scopes: FxHashMap<SpanKey, SpanKey>,
    /// Reads of a `Copy` field that a by-move capture copies at the
    /// closure's creation (`hs.push(|| v.id)`), keyed by the read's span:
    /// recorded where the closure is made, not in its body, which runs
    /// later (core semantics §9.1, B-2026-11-19-97).
    pub core_capture_copies: rustc_hash::FxHashSet<SpanKey>,
    /// Closure literals passed to a method of a statement's receiver chain
    /// whose value holds no closure (`let n = h.iter().filter(|u| ..).count();`),
    /// keyed by the literal's span: the statement's offset and length. Every
    /// call of such a closure is over by the end of the statement
    /// (B-2026-10-29-43).
    pub statement_closures: FxHashMap<SpanKey, (usize, usize)>,
    /// Further uses of the same root identifier-leaf, keyed by its span: a
    /// destructuring pattern that takes several parts out of a local
    /// (`let P { a, b, .. } = p`) moves or reads each part, so the leaf
    /// stands for one use per part (core §3.6, B-2026-11-25-45). The leaf's
    /// own kind and place carry the first part.
    pub extra_uses: FxHashMap<SpanKey, Vec<(UseKind, PlacePath)>>,
    /// Root identifier-leaves whose consume is a destructuring pattern
    /// taking parts out of them ([`Self::extra_uses`]), keyed by span: a
    /// use after it names the part, and the repair is `ref` on the binding.
    pub core_pattern_part_roots: FxHashSet<SpanKey>,
}

/// A basic block in the CFG. Statements are not stored — only the use
/// sites in source order, which is all the dataflow pass needs.
#[derive(Debug, Clone, Default)]
pub struct BasicBlock {
    pub id: BlockId,
    pub uses: Vec<UseSite>,
    pub successors: Vec<BlockId>,
}

/// The control-flow graph for one function body.
#[derive(Debug, Clone)]
pub struct Cfg {
    pub blocks: Vec<BasicBlock>,
    pub entry: BlockId,
    pub exit: BlockId,
    /// B-2026-07-11-9: blocks that belong to a closure BODY (deferred execution).
    /// A use recorded in one of these can occur at the closure's unknown future
    /// invocation, so the terminal-return RC suppression excludes it.
    pub closure_body_blocks: FxHashSet<BlockId>,
    /// The continuation of each container-store sink block: the call's
    /// `after_call` sibling, where control really goes once the owned
    /// argument is stored (B-2026-10-15-20).
    pub sink_continuations: FxHashMap<BlockId, BlockId>,
    /// The block each closure literal is created in, keyed by its span: where
    /// an escaping or task closure moves its captures in (core semantics
    /// §9.3, B-2026-10-26-11).
    pub closure_creations: FxHashMap<SpanKey, BlockId>,
    /// For each closure-body block, the span of the outermost closure literal
    /// whose body holds it: that closure's invocations are when it runs.
    pub closure_body_owner: FxHashMap<BlockId, SpanKey>,
    /// For each closure-body block, the spans of every closure literal whose
    /// body holds it, outermost first: its closure nesting depth is the
    /// length (B-2026-11-27-66).
    pub closure_chain: FxHashMap<BlockId, Vec<SpanKey>>,
    /// The binding a `let f = |..| ..` gives each closure literal, keyed by
    /// the literal's span (B-2026-10-29-37).
    pub let_closures: FxHashMap<SpanKey, String>,
    /// [`Classification::statement_closures`].
    pub statement_closures: FxHashMap<SpanKey, (usize, usize)>,
    /// Each index assignment `p[k] = v`, keyed by its index `k`: `v`'s span,
    /// the span from `p[k]` to the end of `v`, and the statement with `v`
    /// hoisted into a binding first (two lines, split by a `\n`). A map key moves before `v` runs (core
    /// semantics §8.2), and a `v` that reads it is repaired this way
    /// (B-2026-11-01-46).
    pub index_assigns: FxHashMap<SpanKey, (Span, Span, String)>,
}

impl Cfg {
    pub fn block(&self, id: BlockId) -> &BasicBlock {
        &self.blocks[id]
    }

    /// How many closure literals' bodies hold block `b` (0 outside all).
    pub fn closure_depth(&self, b: BlockId) -> usize {
        self.closure_chain.get(&b).map_or(0, Vec::len)
    }

    /// This CFG as the body of the closure `depth` levels down sees it: a
    /// block is a closure body only when a closure nested deeper than that
    /// holds it, and its owner is the outermost such closure. A binding
    /// declared in a closure's body relates to the closures made in that
    /// body as a function's local relates to the closures made in the
    /// function (B-2026-11-27-66).
    pub fn relative_to(&self, depth: usize) -> Cfg {
        let mut c = self.clone();
        c.closure_body_blocks = self
            .closure_chain
            .iter()
            .filter(|(_, ch)| ch.len() > depth)
            .map(|(b, _)| *b)
            .collect();
        c.closure_body_owner = self
            .closure_chain
            .iter()
            .filter_map(|(b, ch)| ch.get(depth).map(|k| (*b, *k)))
            .collect();
        c.closure_chain = self
            .closure_chain
            .iter()
            .filter(|(_, ch)| ch.len() > depth)
            .map(|(b, ch)| (*b, ch[depth..].to_vec()))
            .collect();
        c
    }

    /// Iterate predecessors of `id` by scanning successor lists. Cheap
    /// enough for the small functions that appear in real code; if a hot
    /// path emerges, cache predecessors in a parallel Vec.
    pub fn predecessors(&self, id: BlockId) -> Vec<BlockId> {
        self.blocks
            .iter()
            .filter(|b| b.successors.contains(&id))
            .map(|b| b.id)
            .collect()
    }

    /// Total number of blocks (including the synthetic exit block).
    pub fn num_blocks(&self) -> usize {
        self.blocks.len()
    }
}

/// Build a CFG from a function body. The function entry is `cfg.entry`;
/// every `return` (and the falls-through-end-of-body case) flows to the
/// synthetic `cfg.exit` block. All `UseSite`s are recorded with
/// `UseKind::Read`; use `build_cfg_with_classification` to drive
/// per-use-position consume tagging from a classifier.
pub fn build_cfg(body: &Block) -> Cfg {
    build_cfg_with_classification(body, &Classification::default(), &[])
}

/// Build a CFG with a `Classification` driving (a) the `UseKind` of each
/// recorded `UseSite` and (b) the placement of selected method-call args
/// into sibling sink blocks. Spans absent from `classification.kinds`
/// default to `UseKind::Read`; spans absent from
/// `classification.sink_arg_spans` are lowered inline. The classifier is
/// produced by `crate::use_classifier::classify_function_body`.
///
/// `param_names` seeds the shadow-detection visibility set with the
/// function's parameter binding names so a body-level `let x = …` that
/// re-binds a parameter is recognized as a lexical shadow (fresh binding
/// identity) rather than sharing the parameter's CFG identity.
pub fn build_cfg_with_classification<'a>(
    body: &'a Block,
    classification: &'a Classification,
    param_names: &[String],
) -> Cfg {
    let mut builder = CfgBuilder::new(classification);
    builder.seen_names.extend(param_names.iter().cloned());
    let entry = builder.new_block();
    let exit = builder.new_block();

    let cur = builder.lower_block(body, entry, exit, &[]);
    builder.add_edge(cur, exit);

    Cfg {
        blocks: builder.blocks,
        entry,
        exit,
        closure_body_blocks: builder.closure_body_blocks,
        sink_continuations: builder.sink_continuations,
        closure_creations: builder.closure_creations,
        closure_body_owner: builder.closure_body_owner,
        closure_chain: builder.closure_chain,
        let_closures: builder.let_closures,
        statement_closures: classification.statement_closures.clone(),
        index_assigns: builder.index_assigns,
    }
}

/// State carried while we walk a loop body — tracks where `break` and
/// `continue` should jump within the enclosing loop.
#[derive(Debug, Clone)]
struct LoopFrame {
    label: Option<String>,
    /// Edge target for `break` / `break <label>`.
    break_target: BlockId,
    /// Edge target for `continue` / `continue <label>`.
    continue_target: BlockId,
    /// `defer_stack.len()` snapshot taken right before the loop body's
    /// scope frame was pushed. `break` / `continue` from inside the
    /// loop unwind every defer frame at index `>= defer_depth`,
    /// emitting each frame's `defer` bodies (LIFO) into the exit-edge
    /// path before flowing to the loop's `break_target` /
    /// `continue_target`. Frames at index `< defer_depth` belong to
    /// scopes outside this loop and are not unwound by break /
    /// continue (only by `return` / `?`-error).
    defer_depth: usize,
    /// A labeled block (`'b: { .. }`): only `break 'b` targets it, and an
    /// unlabeled `break` / `continue` passes it for the innermost loop.
    block: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeferKind {
    /// Plain `defer { ... }` — fires on every scope exit (success or
    /// error). Per design.md § Drop ordering item 2 the defer body's
    /// uses must be visible to the predicate at *exit* edges, not at
    /// the lexical declaration site.
    Defer,
    /// `errdefer { ... }` / `errdefer(e) { ... }` — fires only on
    /// non-success exits (per design.md § "errdefer" line 690): a `?`
    /// propagating `Err` / `None`, a `return Err(...)` / `return
    /// None`, or panic. Within the CFG model we conservatively fire
    /// errdefer on every `return` (we do not statically distinguish
    /// `return Ok(...)` from `return Err(...)`) and on every
    /// `?`-error edge; we do *not* fire on fall-through, `break`, or
    /// `continue`. The conservative model produces sound diagnostics
    /// — a defer/errdefer body may only *read* outer captures (per
    /// design.md "may not capture by move"), so spurious cleanup
    /// reads on a wrongly-classified `return Ok(...)` cannot manifest
    /// as a UAM.
    ErrDefer,
}

/// One entry in a scope's cleanup-on-exit list. We store a borrowed
/// reference to the AST body so the cleanup walker re-lowers the body
/// at every exit edge — see "Per-exit-site lowering" below.
#[derive(Clone)]
struct DeferItem<'a> {
    kind: DeferKind,
    body: &'a Block,
}

/// A single scope's defer/errdefer registry, in declaration order.
/// Frames are pushed by `lower_block` on entry and popped on
/// fall-through. Within a frame, `items` is appended-to as we walk
/// statements (so the items visible at any given point are exactly
/// those declared lexically *before* that point); cleanup emission
/// always drains in reverse declaration order (LIFO).
///
/// ## Per-exit-site lowering
///
/// Every exit edge that crosses a frame re-lowers the frame's items
/// into fresh CFG blocks: a `return` and a `?`-error lower the same
/// defer body into two separate cleanup chains, the same as a
/// `break` and a fall-through within the loop body. Sharing one
/// cleanup chain across exit sites is structurally impossible
/// because different exit sites have different downstream successors
/// (function exit, loop merge, parent fall-through). Per-site
/// lowering does duplicate use-site recording, but defer/errdefer
/// bodies may only *read* outer captures (design.md "may not capture
/// by move"), so the duplicates are reads — they cannot pair to fire
/// the formal RC predicate (which requires at least one Consume).
/// Inner-local Consume sites of the defer body itself remain a known
/// imprecision corner.
#[derive(Default)]
struct DeferFrame<'a> {
    items: Vec<DeferItem<'a>>,
}

/// One cleanup-rename frame pushed in `emit_scope_cleanup` around
/// each per-exit-site lowering of a defer/errdefer body. Inner-local
/// bindings introduced inside the body (via `let`, `let-uninit`,
/// `let-else`) are recorded in `bindings`; subsequent uses of those
/// names get `suffix` appended at `record_use` time so the formal RC
/// predicate sees each per-exit-site lowering's inner-locals as a
/// distinct binding. Without this, the duplicate Consume sites across
/// cleanup blocks would pair as dominance-incomparable and spuriously
/// fire RC for an inner-local that has only one live instance per
/// cleanup-site emission. Outer captures (referenced from the body but
/// defined in the enclosing scope) match no frame and keep their bare
/// name — the predicate correctly retains their cross-cleanup-block
/// identity, which is the legitimate defer-body shape per design.md
/// "defer/errdefer may only read outer captures".
#[derive(Default)]
struct CleanupRenameFrame {
    suffix: String,
    bindings: FxHashSet<String>,
}

struct CfgBuilder<'a> {
    blocks: Vec<BasicBlock>,
    classification: &'a Classification,
    /// Stack of defer/errdefer registries, one per active scope.
    /// `defer_stack[0]` is the function body's frame; each nested
    /// `lower_block` call pushes one frame. At any point the frame
    /// at the top of the stack is the innermost active scope.
    defer_stack: Vec<DeferFrame<'a>>,
    /// Stack of cleanup-rename frames; one is pushed in
    /// `emit_scope_cleanup` around each defer/errdefer body
    /// re-lowering and popped after. Inner-locals introduced inside
    /// the body get mangled per-cleanup-site so duplicate Consume
    /// sites don't pair across exit-edge cleanup blocks.
    cleanup_rename_stack: Vec<CleanupRenameFrame>,
    /// Monotonic counter used to mint a unique suffix per pushed
    /// cleanup-rename frame. Each per-exit-site emission of a defer
    /// body draws a fresh id; the suffix is `@cuN`.
    next_cleanup_id: usize,
    /// Every binding name introduced so far in this function's walk —
    /// parameters (seeded by `build_cfg_with_classification`) plus every
    /// `let` / `let`-uninit / `let-else` / match-arm / loop-var pattern
    /// binding (recorded via `note_local_introduced`). A `let` whose name
    /// is already in this set is a lexical *shadow* and gets its own
    /// rename frame (`push_shadow_rename_frame`). Never drained: a name
    /// whose scope has ended stays in the set, so a fresh sibling-scope
    /// binding of the same name is over-approximated as a shadow — that
    /// only splits binding identities the same way real shadowing does,
    /// which is sound for every predicate consumer (see the shadow-frame
    /// doc for the pairing argument).
    seen_names: FxHashSet<String>,
    /// B-2026-07-11-9: blocks lowered inside a closure BODY (round 12.11 forks
    /// the body into a sink block). A closure body executes at an unknown future
    /// time, so a use recorded here can happen after an outer consume even when
    /// that consume terminates the function — the terminal-return RC suppression
    /// must NOT fire for such uses. `closure_depth` counts active closure-body
    /// lowerings; every block minted while it is non-zero is recorded.
    closure_body_blocks: FxHashSet<BlockId>,
    closure_depth: usize,
    sink_continuations: FxHashMap<BlockId, BlockId>,
    closure_creations: FxHashMap<SpanKey, BlockId>,
    /// The closure literals being lowered, outermost first.
    closure_chain: FxHashMap<BlockId, Vec<SpanKey>>,
    closure_owner_stack: Vec<SpanKey>,
    closure_body_owner: FxHashMap<BlockId, SpanKey>,
    let_closures: FxHashMap<SpanKey, String>,
    index_assigns: FxHashMap<SpanKey, (Span, Span, String)>,
}

impl<'a> CfgBuilder<'a> {
    fn new(classification: &'a Classification) -> Self {
        CfgBuilder {
            blocks: Vec::new(),
            classification,
            defer_stack: Vec::new(),
            cleanup_rename_stack: Vec::new(),
            next_cleanup_id: 0,
            seen_names: FxHashSet::default(),
            closure_body_blocks: FxHashSet::default(),
            closure_depth: 0,
            sink_continuations: FxHashMap::default(),
            closure_creations: FxHashMap::default(),
            index_assigns: FxHashMap::default(),
            closure_owner_stack: Vec::new(),
            closure_chain: FxHashMap::default(),
            closure_body_owner: FxHashMap::default(),
            let_closures: FxHashMap::default(),
        }
    }

    fn push_cleanup_rename_frame(&mut self) {
        let id = self.next_cleanup_id;
        self.next_cleanup_id += 1;
        self.cleanup_rename_stack.push(CleanupRenameFrame {
            suffix: format!("@cu{id}"),
            bindings: FxHashSet::default(),
        });
    }

    /// Per-match-arm rename frame. Same device as the cleanup-body frame,
    /// with an `@armN` suffix. Sibling arms that bind the **same name**
    /// (`A(s)` / `B(s)`) are mutually exclusive but the CFG would otherwise
    /// give them one binding identity, so a Consume in one arm and a use in
    /// the sibling arm pair as dominance-incomparable and spuriously fire the
    /// formal RC predicate. Renaming each arm's pattern bindings per arm makes
    /// the cross-arm pair impossible; genuine *intra-arm* reuse keeps one
    /// identity and still fires. The `@armN` suffix is stripped before the
    /// binding name reaches any user-facing diagnostic or `rc_values` key
    /// (`ownership.rs::demangle_binding`).
    fn push_arm_rename_frame(&mut self) {
        let id = self.next_cleanup_id;
        self.next_cleanup_id += 1;
        self.cleanup_rename_stack.push(CleanupRenameFrame {
            suffix: format!("@arm{id}"),
            bindings: FxHashSet::default(),
        });
    }

    /// Per-`for`-loop rename frame (`@forN`). Same device as the match-arm
    /// frame: the loop variable is a fresh binding distinct from any outer
    /// binding of the same name. Without scoping it, a binding consumed
    /// BEFORE the loop whose name is reused as the loop variable pairs (as a
    /// dominance-incomparable Consume/use) with the loop body's uses of the
    /// loop var and spuriously fires the formal RC predicate — codegen then
    /// RC-boxes the shared name and mis-lowers the plain loop element as an
    /// Rc pointer (B-2026-06-14-13). The suffix is stripped by
    /// `demangle_binding` before any `rc_values` key / diagnostic.
    fn push_for_rename_frame(&mut self) {
        let id = self.next_cleanup_id;
        self.next_cleanup_id += 1;
        self.cleanup_rename_stack.push(CleanupRenameFrame {
            suffix: format!("@for{id}"),
            bindings: FxHashSet::default(),
        });
    }

    /// Per-shadowing-`let` rename frame (`@shN`). Pushed when a `let` /
    /// `let`-uninit / `let-else` re-binds a name that is already visible
    /// (a parameter, an earlier `let`, an arm or loop binding — tracked
    /// in `seen_names`) and popped when the *enclosing block's* lowering
    /// completes (`lower_block` truncates the rename stack), matching
    /// the lexical rule that a shadow persists to the end of its block.
    /// Without it, the old and new bindings share one CFG identity, so a
    /// Consume of the OLD value pairs with uses of the NEW one — the UAM
    /// predicate flags legal rebind-after-move (`let y = x; let x = 99;
    /// println(x);`) as use-after-move, and sibling-scope name reuse
    /// pairs across blocks (B-2026-07-02-32). Because the frame pops at
    /// block end, an inner-block shadow does NOT leak: uses of the outer
    /// binding after the block keep the bare name and a genuine
    /// use-after-move there still pairs and fires. The suffix is
    /// stripped by `ownership.rs::demangle_binding` like every other
    /// rename suffix.
    fn push_shadow_rename_frame(&mut self) {
        let id = self.next_cleanup_id;
        self.next_cleanup_id += 1;
        self.cleanup_rename_stack.push(CleanupRenameFrame {
            suffix: format!("@sh{id}"),
            bindings: FxHashSet::default(),
        });
    }

    fn pop_cleanup_rename_frame(&mut self) {
        self.cleanup_rename_stack.pop();
    }

    /// Register a binding as an inner-local introduction inside the
    /// active cleanup-rename frame (no-op when none is active — the
    /// function body's own introductions are not renamed). Also feeds
    /// `seen_names`, the visibility over-approximation that drives
    /// shadow detection for later `let`s of the same name.
    fn note_local_introduced(&mut self, name: &str) {
        self.seen_names.insert(name.to_string());
        if let Some(top) = self.cleanup_rename_stack.last_mut() {
            top.bindings.insert(name.to_string());
        }
    }

    /// Innermost-first lookup: if any active cleanup-rename frame
    /// introduced this binding, return the mangled form; else return
    /// the bare name. The deepest frame wins, matching scope shadow
    /// semantics for nested defer-in-defer.
    fn mangle_binding(&self, name: &str) -> String {
        for frame in self.cleanup_rename_stack.iter().rev() {
            if frame.bindings.contains(name) {
                return format!("{}{}", name, frame.suffix);
            }
        }
        name.to_string()
    }

    fn classify(&self, span: &Span) -> UseKind {
        self.classification
            .kinds
            .get(&SpanKey::from_span(span))
            .copied()
            .unwrap_or(UseKind::Read)
    }

    fn consume_origin(&self, span: &Span) -> ConsumeOrigin {
        self.classification
            .consume_origins
            .get(&SpanKey::from_span(span))
            .copied()
            .unwrap_or(ConsumeOrigin::Direct)
    }

    fn is_sink_arg(&self, span: &Span) -> bool {
        self.classification
            .sink_arg_spans
            .contains(&SpanKey::from_span(span))
    }

    fn new_block(&mut self) -> BlockId {
        let id = self.blocks.len();
        self.blocks.push(BasicBlock {
            id,
            uses: Vec::new(),
            successors: Vec::new(),
        });
        if self.closure_depth > 0 {
            self.closure_body_blocks.insert(id);
        }
        if let Some(k) = self.closure_owner_stack.first() {
            self.closure_body_owner.insert(id, *k);
            self.closure_chain
                .insert(id, self.closure_owner_stack.clone());
        }
        id
    }

    fn add_edge(&mut self, from: BlockId, to: BlockId) {
        let succs = &mut self.blocks[from].successors;
        if !succs.contains(&to) {
            succs.push(to);
        }
    }

    fn record_use(&mut self, block: BlockId, use_site: UseSite) {
        let UseSite {
            binding,
            kind,
            span,
            consume_origin,
            place,
            ..
        } = use_site;
        let capture_scope = self
            .classification
            .core_capture_scopes
            .get(&SpanKey::from_span(&span))
            .copied();
        let block = match capture_scope {
            Some(k)
                if self
                    .classification
                    .core_capture_copies
                    .contains(&SpanKey::from_span(&span)) =>
            {
                self.closure_creations.get(&k).copied().unwrap_or(block)
            }
            _ => block,
        };
        // Inner-locals of an active cleanup-site lowering get mangled
        // here so the formal RC predicate doesn't pair their
        // duplicated Consume sites across per-exit-site cleanup
        // blocks. Outer captures match no frame and are unchanged.
        let binding = self.mangle_binding(&binding);
        self.blocks[block].uses.push(UseSite {
            binding,
            kind,
            span,
            consume_origin,
            place,
            capture_scope,
        });
    }

    /// The place path recorded by the classifier for the use-leaf at
    /// `span` (empty = whole binding). Sparse: absent spans default to the
    /// whole binding, so ordinary whole-value uses overlap everything.
    fn place(&self, span: &Span) -> PlacePath {
        self.classification
            .consume_places
            .get(&SpanKey::from_span(span))
            .cloned()
            .unwrap_or_default()
    }

    /// Walk a statement-block, returning the block id where execution
    /// continues after the block. `cur` is the entry block for the block;
    /// `exit` is the function's exit block (for `return` lowering).
    ///
    /// The block pushes a fresh `DeferFrame` on entry; statements
    /// that are `defer` / `errdefer` register on that frame without
    /// walking the body inline (the body is re-walked at each exit
    /// edge that crosses this scope). On fall-through, the frame's
    /// `defer` bodies (NOT errdefers — fall-through is a success
    /// path) are emitted in LIFO order into `cur`, and the frame is
    /// popped.
    fn lower_block(
        &mut self,
        block: &'a Block,
        cur: BlockId,
        exit: BlockId,
        loops: &[LoopFrame],
    ) -> BlockId {
        self.defer_stack.push(DeferFrame::default());
        let rename_base = self.cleanup_rename_stack.len();
        let mut cur = cur;
        for stmt in &block.stmts {
            cur = self.lower_stmt(stmt, cur, exit, loops);
        }
        if let Some(final_expr) = &block.final_expr {
            cur = self.lower_expr(final_expr, cur, exit, loops);
        }
        // Fall-through is a success exit — only `defer` items fire
        // (errdefer is skipped on success per design.md). Emit the
        // current scope's frame LIFO before popping.
        cur = self.emit_scope_cleanup(self.defer_stack.len() - 1, cur, exit, loops, false);
        // Shadow rename frames pushed by this block's `let`s scope to the
        // end of the block; drop them only now — after the fall-through
        // defer emission above, whose bodies observe the binding live at
        // scope exit (the innermost shadow), and after nested constructs
        // restored their own balanced frames.
        self.cleanup_rename_stack.truncate(rename_base);
        self.defer_stack.pop();
        cur
    }

    /// Emit cleanup for one scope's `DeferFrame` (the frame at index
    /// `frame_idx` in `defer_stack`) by re-lowering its registered
    /// bodies in reverse declaration order. Returns the block id
    /// where cleanup-tail control continues.
    ///
    /// `error_path` selects whether `errdefer` items participate:
    /// `true` for error exits (`return`, `?`-error), `false` for
    /// success exits (fall-through, `break`, `continue`). On error
    /// paths every `errdefer` item fires LIFO *first*, then every
    /// `defer` item fires LIFO (per design.md § Unified drop+defer
    /// stack — `errdefer` group precedes the `defer` group). On
    /// success paths only `defer` items fire.
    ///
    /// Each body is lowered through the normal `lower_block`
    /// pathway, so it gets its own pushed frame and its own internal
    /// control-flow handling. Body uses are recorded into fresh CFG
    /// blocks downstream of `cur`.
    fn emit_scope_cleanup(
        &mut self,
        frame_idx: usize,
        cur: BlockId,
        exit: BlockId,
        loops: &[LoopFrame],
        error_path: bool,
    ) -> BlockId {
        // Clone the item list so we can drop the borrow on
        // `self.defer_stack` before recursing into `lower_block` (which
        // mutates the stack).
        let frame = self.defer_stack[frame_idx].items.clone();
        // The scope is being left, so its cleanup bodies lower without it
        // and the frames inside it: an exit written in one (refused by the
        // typechecker, design.md §10) then cannot run the same cleanup
        // again, which recursed without end.
        let left = self.defer_stack.split_off(frame_idx);
        let mut cur = cur;
        // Each body lowers into a fresh block so its uses are not
        // recorded into the caller's `cur` (which would conflate the
        // pre-exit "real" code with the cleanup chain). The fresh
        // block keeps the cleanup chain a clean sub-CFG of its own.
        if error_path {
            for item in frame.iter().rev() {
                if item.kind == DeferKind::ErrDefer {
                    let body_entry = self.new_block();
                    self.add_edge(cur, body_entry);
                    self.push_cleanup_rename_frame();
                    cur = self.lower_block(item.body, body_entry, exit, loops);
                    self.pop_cleanup_rename_frame();
                }
            }
        }
        for item in frame.iter().rev() {
            if item.kind == DeferKind::Defer {
                let body_entry = self.new_block();
                self.add_edge(cur, body_entry);
                self.push_cleanup_rename_frame();
                cur = self.lower_block(item.body, body_entry, exit, loops);
                self.pop_cleanup_rename_frame();
            }
        }
        self.defer_stack.extend(left);
        cur
    }

    /// Emit cleanup for every scope from `defer_stack.len() - 1`
    /// (innermost) down to (and including) `target_depth`, in that
    /// order. `error_path` selects whether `errdefer` items
    /// participate at each frame. Returns the cleanup-tail block id.
    ///
    /// `target_depth` is the *index* of the outermost frame to clean
    /// up. Use `0` for full unwinds (return, `?`-error). Use a loop
    /// frame's saved `defer_depth` for `break` / `continue` (clean
    /// frames inside the loop body but not the frames outside it).
    fn emit_unwind_chain(
        &mut self,
        target_depth: usize,
        cur: BlockId,
        exit: BlockId,
        loops: &[LoopFrame],
        error_path: bool,
    ) -> BlockId {
        let mut cur = cur;
        let top = self.defer_stack.len();
        for frame_idx in (target_depth..top).rev() {
            cur = self.emit_scope_cleanup(frame_idx, cur, exit, loops, error_path);
        }
        cur
    }

    fn lower_stmt(
        &mut self,
        stmt: &'a Stmt,
        cur: BlockId,
        exit: BlockId,
        loops: &[LoopFrame],
    ) -> BlockId {
        match &stmt.kind {
            StmtKind::MultiAssign { .. } => unreachable!(
                "StmtKind::MultiAssign is removed by the desugar pass before reaching this phase"
            ),
            StmtKind::Let { pattern, value, .. } => {
                // Lower the RHS — it may consume / read bindings — then
                // the let binding is just a definition (no use of itself).
                let after = self.lower_expr(value, cur, exit, loops);
                let names = pattern_bindings(pattern);
                // A `let` that re-binds an already-visible name is a
                // lexical shadow: from here to the end of the enclosing
                // block, the name denotes a NEW binding, so it must not
                // share a CFG identity with the old one (a Consume of the
                // old value would pair with uses of the new binding and
                // flag legal rebind-after-move as UAM — B-2026-07-02-32).
                // The frame is pushed AFTER the RHS lowering so `let a =
                // f(a)` records the old `a`'s consume under the old
                // identity, and pops at the enclosing block's end
                // (`lower_block`). Fresh names introduced by the same
                // pattern ride in the frame too — their lexical extent is
                // identical (to end of block), so the rename is
                // behavior-neutral for them.
                if names.iter().any(|n| self.seen_names.contains(n)) {
                    self.push_shadow_rename_frame();
                }
                // Register the introduced bindings against the active
                // cleanup-rename frame (if any). The function body's
                // own introductions are no-ops unless this statement
                // pushed a shadow frame; otherwise only defer/errdefer
                // body lowerings push a cleanup frame.
                //
                // Record a `Define` marker (after the RHS uses, in the
                // post-RHS block `after`) for each introduced name so
                // `loop_of_consume_candidates` can tell a loop-LOCAL
                // `let a = …` (fresh each iteration → consuming it is
                // safe) from a value defined OUTSIDE the loop and moved
                // inside (the genuine next-iteration use-after-move the
                // rule targets). B-2026-06-12-6 cluster 2.
                for name in names {
                    self.note_local_introduced(&name);
                    self.record_use(
                        after,
                        UseSite {
                            binding: name.clone(),
                            kind: UseKind::Define,
                            span: pattern.span,
                            consume_origin: ConsumeOrigin::Direct,
                            place: PlacePath::new(),
                            capture_scope: None,
                        },
                    );
                }
                // B-2026-10-29-37: `let f = |..| ..` names the closure, so its
                // body runs where `f` is called.
                if let (ExprKind::Closure { .. }, PatternKind::Binding(_)) =
                    (&value.kind, &pattern.kind)
                {
                    if let Some(def) = self.blocks[after].uses.last() {
                        self.let_closures
                            .insert(SpanKey::from_span(&value.span), def.binding.clone());
                    }
                }
                after
            }
            StmtKind::LetUninit { name, .. } => {
                // Same shadow rule as `Let` (a `let x;` re-declaring a
                // visible `x` starts a fresh binding identity).
                if self.seen_names.contains(name) {
                    self.push_shadow_rename_frame();
                }
                self.note_local_introduced(name);
                cur
            }
            StmtKind::LetElse {
                pattern,
                value,
                else_block,
                ..
            } => {
                // `let pat = expr else { diverge }` — the else branch
                // diverges (returns / break) and never falls through.
                let after = self.lower_expr(value, cur, exit, loops);
                let names = pattern_bindings(pattern);
                // Shadow detection must read `seen_names` before this
                // statement registers its own names below.
                let shadows = names.iter().any(|n| self.seen_names.contains(n));
                for name in &names {
                    self.note_local_introduced(name);
                }
                let else_entry = self.new_block();
                self.add_edge(after, else_entry);
                // The else block diverges — we still walk it for
                // use-collection but don't merge it back. It runs only
                // when the pattern FAILS, so the new bindings are not
                // visible inside it — the shadow frame is pushed after.
                self.lower_block(else_block, else_entry, exit, loops);
                // The rest of the enclosing block runs only when the
                // pattern MATCHES: a block of its own beside the else
                // branch. Continuing in `after` made the else branch a
                // successor of every later statement, so a move after the
                // `let .. else` read as reaching a use inside the else
                // block (B-2026-11-09-16).
                let after = {
                    let cont = self.new_block();
                    self.add_edge(after, cont);
                    cont
                };
                // Same shadow rule as `Let`: re-bound names start a
                // fresh binding identity for the rest of the enclosing
                // block (frame popped by `lower_block`).
                if shadows {
                    self.push_shadow_rename_frame();
                    for name in &names {
                        self.note_local_introduced(name);
                    }
                }
                // A `Define` marker for each binding, as `Let` records: a
                // `let .. else` in a loop binds afresh each iteration, so
                // moving what it bound is not a move of the previous
                // iteration's value (B-2026-11-07-14).
                for name in names {
                    self.record_use(
                        after,
                        UseSite {
                            binding: name,
                            kind: UseKind::Define,
                            span: pattern.span,
                            consume_origin: ConsumeOrigin::Direct,
                            place: PlacePath::new(),
                            capture_scope: None,
                        },
                    );
                }
                after
            }
            StmtKind::Defer { body } => {
                // Register on the innermost scope's defer frame; do
                // NOT walk the body inline. The body is re-lowered at
                // each exit edge that crosses this scope by
                // `emit_scope_cleanup`. Per design.md § Drop
                // ordering, the body's uses must appear at scope-exit
                // edges, not at the lexical declaration site.
                self.defer_stack
                    .last_mut()
                    .expect("defer outside any scope frame")
                    .items
                    .push(DeferItem {
                        kind: DeferKind::Defer,
                        body,
                    });
                cur
            }
            StmtKind::ErrDefer { body, .. } => {
                self.defer_stack
                    .last_mut()
                    .expect("errdefer outside any scope frame")
                    .items
                    .push(DeferItem {
                        kind: DeferKind::ErrDefer,
                        body,
                    });
                cur
            }
            // An index place's index runs before the value (core semantics
            // §8.2), so a map key the index moves (`m[key] = v` inserts) is
            // moved before `v` reads it (B-2026-11-01-46). The base stays
            // after the value: it is written through, not read.
            StmtKind::Assign {
                target:
                    target @ Expr {
                        kind: ExprKind::Index { object, index },
                        ..
                    },
                value,
            } if !matches!(index.kind, ExprKind::Range { .. }) => {
                self.record_index_assign(target, index, value);
                let after_index = self.lower_expr(index, cur, exit, loops);
                let after_rhs = self.lower_expr(value, after_index, exit, loops);
                self.lower_expr(object, after_rhs, exit, loops)
            }
            StmtKind::Assign { target, value } => {
                let after_rhs = self.lower_expr(value, cur, exit, loops);
                self.lower_expr(target, after_rhs, exit, loops)
            }
            StmtKind::CompoundAssign { target, value, .. } => {
                let after_rhs = self.lower_expr(value, cur, exit, loops);
                self.lower_expr(target, after_rhs, exit, loops)
            }
            StmtKind::Expr(e) => self.lower_expr(e, cur, exit, loops),
        }
    }

    /// Records `p[k] = v` for [`Cfg::index_assigns`].
    fn record_index_assign(&mut self, target: &Expr, index: &Expr, value: &Expr) {
        // From operators lowering made calls of back to operators, so
        // `t - at` is not offered as `i32.sub(t, at)` (kata 1396).
        let render = |e: &Expr| {
            let mut e = e.clone();
            crate::span_visitor::walk_expr_mut_with(&mut e, &mut crate::ownership::Resugar);
            crate::formatter::render_expr(&e)
        };
        let place = render(target);
        let v = render(value);
        let name = (0..)
            .map(|i| {
                if i == 0 {
                    "value".to_string()
                } else {
                    format!("value{i}")
                }
            })
            .find(|n| !place.contains(n.as_str()) && !v.contains(n.as_str()))
            .unwrap_or_default();
        let end = value.span.offset + value.span.length;
        let stmt = Span {
            length: end.saturating_sub(target.span.offset),
            ..target.span
        };
        self.index_assigns.insert(
            SpanKey::from_span(&index.span),
            (
                value.span,
                stmt,
                format!("let {name} = {v};\n{place} = {name};"),
            ),
        );
    }

    /// Lower an expression for use-collection. Returns the block id where
    /// execution continues. Leaves and most operators record uses in the
    /// current block; control-flow expressions (`if`, `match`, `while`,
    /// `loop`, `for`, `break`, `continue`, `return`, `?`) split the CFG.
    fn lower_expr(
        &mut self,
        expr: &'a Expr,
        cur: BlockId,
        exit: BlockId,
        loops: &[LoopFrame],
    ) -> BlockId {
        match &expr.kind {
            ExprKind::Identifier(name) => {
                let kind = self.classify(&expr.span);
                let consume_origin = self.consume_origin(&expr.span);
                let place = self.place(&expr.span);
                self.record_use(
                    cur,
                    UseSite {
                        binding: name.clone(),
                        kind,
                        span: expr.span,
                        consume_origin,
                        place,
                        capture_scope: None,
                    },
                );
                let extra = self
                    .classification
                    .extra_uses
                    .get(&SpanKey::from_span(&expr.span))
                    .cloned()
                    .unwrap_or_default();
                for (kind, place) in extra {
                    self.record_use(
                        cur,
                        UseSite {
                            binding: name.clone(),
                            kind,
                            span: expr.span,
                            consume_origin,
                            place,
                            capture_scope: None,
                        },
                    );
                }
                cur
            }
            ExprKind::SelfValue => {
                let kind = self.classify(&expr.span);
                let consume_origin = self.consume_origin(&expr.span);
                let place = self.place(&expr.span);
                self.record_use(
                    cur,
                    UseSite {
                        binding: "self".to_string(),
                        kind,
                        span: expr.span,
                        consume_origin,
                        place,
                        capture_scope: None,
                    },
                );
                cur
            }
            // Literals and pure-constant forms.
            ExprKind::Integer(..)
            | ExprKind::Float(..)
            | ExprKind::Bool(..)
            | ExprKind::CharLit(..)
            | ExprKind::StringLit(..)
            | ExprKind::Path { .. }
            | ExprKind::SelfType => cur,

            // B-2026-07-29-28: an f-string is NOT a pure-constant form — each
            // `{...}` hole holds an arbitrary expression, which may consume a
            // value. Grouping it with the literals above meant the holes were
            // never lowered, so the CFG had no node for anything inside them and
            // `direct_uam_candidates` had no witness to find: a consuming call
            // written `f"{consume(t)}"` did not move `t`, while the identical
            // call in statement position was correctly rejected.
            //
            // Two passes had to agree for the move to become visible again —
            // `use_classifier` classifies the uses, and this lowering gives them
            // CFG nodes to be classified AT. Fixing either alone changes
            // nothing, which is why the first attempt at this bug appeared to do
            // nothing at all.
            //
            // Holes are lowered left to right, threading `cur`, so evaluation
            // order matches the desugaring in design.md § String Interpolation
            // and a consume in an earlier slot dominates a use in a later one.
            ExprKind::InterpolatedStringLit(parts) => {
                let mut c = cur;
                for part in parts {
                    if let ParsedInterpolationPart::Expr(e, _) = part {
                        c = self.lower_expr(e, c, exit, loops);
                    }
                }
                c
            }

            ExprKind::Binary { left, right, .. }
            | ExprKind::Pipe { left, right }
            | ExprKind::NilCoalesce { left, right } => {
                let c = self.lower_expr(left, cur, exit, loops);
                self.lower_expr(right, c, exit, loops)
            }
            ExprKind::Unary { operand, .. } => self.lower_expr(operand, cur, exit, loops),

            ExprKind::Call { callee, args } => {
                let mut c = self.lower_expr(callee, cur, exit, loops);
                for arg in args {
                    c = self.lower_expr(&arg.value, c, exit, loops);
                }
                c
            }
            ExprKind::MethodCall { object, args, .. } => {
                let mut c = self.lower_expr(object, cur, exit, loops);
                // Lower non-sink args in source order into the pre-fork
                // block; collect sink args for a deferred sibling-sink
                // lowering. Source-order interleaving is preserved per
                // arg-bucket — the predicate is per-binding so the
                // relative position of disjoint reads/consumes between
                // buckets has no effect on RC detection.
                let mut sink_arg_exprs: Vec<&Expr> = Vec::new();
                for arg in args {
                    if self.is_sink_arg(&arg.value.span) {
                        sink_arg_exprs.push(&arg.value);
                    } else {
                        c = self.lower_expr(&arg.value, c, exit, loops);
                    }
                }
                if sink_arg_exprs.is_empty() {
                    c
                } else {
                    // Container-store call (round 12.12): the receiver is
                    // a `mut ref self` method, so each owned arg flows
                    // into a container that outlives the call. To make
                    // the consume dominance-incomparable with subsequent
                    // outer uses of the same binding, lower sink args
                    // into a sibling sink block that does not reach the
                    // outer continuation — mirrors round 12.11's
                    // closure-body lowering for trigger-2.
                    let sink_block = self.new_block();
                    let after_call = self.new_block();
                    self.add_edge(c, sink_block);
                    self.add_edge(c, after_call);
                    self.sink_continuations.insert(sink_block, after_call);
                    for sink_arg in sink_arg_exprs {
                        self.lower_expr(sink_arg, sink_block, exit, loops);
                    }
                    after_call
                }
            }
            ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
                self.lower_expr(object, cur, exit, loops)
            }
            ExprKind::Index { object, index } => {
                let c = self.lower_expr(object, cur, exit, loops);
                self.lower_expr(index, c, exit, loops)
            }

            ExprKind::Block(block) => self.lower_block(block, cur, exit, loops),

            ExprKind::If {
                condition,
                then_block,
                else_branch,
            } => {
                let after_cond = self.lower_expr(condition, cur, exit, loops);
                let then_entry = self.new_block();
                self.add_edge(after_cond, then_entry);
                let then_exit = self.lower_block(then_block, then_entry, exit, loops);

                let merge = self.new_block();
                self.add_edge(then_exit, merge);

                if let Some(eb) = else_branch {
                    let else_entry = self.new_block();
                    self.add_edge(after_cond, else_entry);
                    let else_exit = self.lower_expr(eb, else_entry, exit, loops);
                    self.add_edge(else_exit, merge);
                } else {
                    self.add_edge(after_cond, merge);
                }
                merge
            }
            ExprKind::IfLet {
                pattern,
                value,
                then_block,
                else_branch,
            } => {
                // v2 core: a place scrutinee is moved only where the pattern
                // matched and bound a part of it (core-semantics.md §4.6;
                // B-2026-10-15-32), so its use goes on the matching path.
                let on_match = crate::ownership::core_rules()
                    && crate::ownership::is_place_projection(value)
                    && binds_a_value(pattern);
                let after_scrutinee = if on_match {
                    cur
                } else {
                    self.lower_expr(value, cur, exit, loops)
                };
                let then_entry = self.new_block();
                self.add_edge(after_scrutinee, then_entry);
                let then_entry = if on_match {
                    self.lower_expr(value, then_entry, exit, loops)
                } else {
                    then_entry
                };
                // B-2026-09-25-1 — scope the pattern's bindings to an `@armN`
                // frame, exactly as a `match` arm's are: an `if let` binding
                // is a fresh name distinct from any outer binding it shadows.
                // Without the frame, `let doc = Some(m); if let Some(m) = doc
                // { m.len() }` paired the outer `m`'s consume with the inner
                // `m`'s read, drew a false `UseAfterMove`, and codegen's
                // defensive copy then cloned the outer `Map` into `doc` while
                // the original, counted as moved, was never freed.
                self.push_arm_rename_frame();
                // Record a `Define` for each `if let` pattern binding at the
                // then-branch entry (mirrors `Let` / the match-arm fix,
                // B-2026-07-22-13). Freshly bound each time the `if let`
                // succeeds, so a loop-body `if let Some(g) = … { … g … }`
                // consumed once is not a next-iteration use-after-move; the
                // `Define` lets `loop_of_consume_candidates` see the rebind.
                for name in pattern_bindings(pattern) {
                    self.note_local_introduced(&name);
                    self.record_use(
                        then_entry,
                        UseSite {
                            binding: name.clone(),
                            kind: UseKind::Define,
                            span: pattern.span,
                            consume_origin: ConsumeOrigin::Direct,
                            place: PlacePath::new(),
                            capture_scope: None,
                        },
                    );
                }
                let then_exit = self.lower_block(then_block, then_entry, exit, loops);
                self.pop_cleanup_rename_frame();

                let merge = self.new_block();
                self.add_edge(then_exit, merge);

                if let Some(eb) = else_branch {
                    let else_entry = self.new_block();
                    self.add_edge(after_scrutinee, else_entry);
                    let else_exit = self.lower_expr(eb, else_entry, exit, loops);
                    self.add_edge(else_exit, merge);
                } else {
                    self.add_edge(after_scrutinee, merge);
                }
                merge
            }
            ExprKind::Match { scrutinee, arms } => {
                // v2 core: a place scrutinee is moved only in the arms whose
                // pattern binds a part of it (core-semantics.md §4.6;
                // B-2026-10-15-32), so its use goes in those arms.
                let per_arm = crate::ownership::core_rules()
                    && crate::ownership::is_place_projection(scrutinee)
                    && arms.iter().any(|a| binds_a_value(&a.pattern));
                let after_scrut = if per_arm {
                    cur
                } else {
                    self.lower_expr(scrutinee, cur, exit, loops)
                };
                let merge = self.new_block();
                if arms.is_empty() {
                    self.add_edge(after_scrut, merge);
                } else {
                    for arm in arms {
                        let arm_entry = self.new_block();
                        self.add_edge(after_scrut, arm_entry);
                        // A unit variant (`None`, `E.Y`) or a constant,
                        // which the parser writes as a binding pattern,
                        // binds nothing and moves nothing: that arm leaves
                        // the scrutinee whole (B-2026-11-26-76).
                        let arm_entry = if per_arm && binds_a_value(&arm.pattern) {
                            self.lower_expr(scrutinee, arm_entry, exit, loops)
                        } else {
                            arm_entry
                        };
                        let mut arm_cur = arm_entry;
                        // Alpha-rename this arm's pattern bindings so a
                        // same-named binding in a sibling arm can't pair across
                        // arms in the RC predicate (see push_arm_rename_frame).
                        // The guard is lowered inside the frame too — it can
                        // reference the arm's bindings.
                        self.push_arm_rename_frame();
                        for name in pattern_bindings(&arm.pattern) {
                            self.note_local_introduced(&name);
                            // Record a `Define` for each arm pattern binding
                            // (mirrors `Let`, B-2026-07-22-13). A match-arm
                            // binding is freshly re-bound by the pattern match
                            // on every iteration, so a loop-body arm binding
                            // consumed once is NOT a next-iteration
                            // use-after-move — but without a `Define`
                            // use-site, `loop_of_consume_candidates`'s rebind
                            // check (which keys on `Reassign`/`Define`) never
                            // sees the fresh bind and spuriously RC-boxes it.
                            // `record_use` mangles the name through the active
                            // `@armN` frame, so the Define shares the arm
                            // body's Consume identity.
                            self.record_use(
                                arm_entry,
                                UseSite {
                                    binding: name.clone(),
                                    kind: UseKind::Define,
                                    span: arm.pattern.span,
                                    consume_origin: ConsumeOrigin::Direct,
                                    place: PlacePath::new(),
                                    capture_scope: None,
                                },
                            );
                        }
                        if let Some(guard) = &arm.guard {
                            arm_cur = self.lower_expr(guard, arm_cur, exit, loops);
                        }
                        let arm_exit = self.lower_expr(&arm.body, arm_cur, exit, loops);
                        self.pop_cleanup_rename_frame();
                        self.add_edge(arm_exit, merge);
                    }
                }
                merge
            }

            ExprKind::While {
                label,
                condition,
                body,
                ..
            } => {
                let header = self.new_block();
                self.add_edge(cur, header);
                let after_cond = self.lower_expr(condition, header, exit, loops);
                let body_entry = self.new_block();
                self.add_edge(after_cond, body_entry);
                let merge = self.new_block();
                self.add_edge(after_cond, merge);

                let frame = LoopFrame {
                    label: label.clone(),
                    break_target: merge,
                    continue_target: header,
                    defer_depth: self.defer_stack.len(),
                    block: false,
                };
                let mut new_loops = loops.to_vec();
                new_loops.push(frame);
                let body_exit = self.lower_block(body, body_entry, exit, &new_loops);
                self.add_edge(body_exit, header);
                merge
            }
            ExprKind::WhileLet {
                label,
                pattern,
                value,
                body,
                ..
            } => {
                let header = self.new_block();
                self.add_edge(cur, header);
                let after_scrut = self.lower_expr(value, header, exit, loops);
                let body_entry = self.new_block();
                self.add_edge(after_scrut, body_entry);
                let merge = self.new_block();
                self.add_edge(after_scrut, merge);
                // B-2026-09-25-1 — the `if let` frame's loop twin: the pattern
                // binds a fresh name on every iteration, so scope it and record
                // its `Define` exactly as the `for` arm does for its loop var.
                self.push_arm_rename_frame();
                for name in pattern_bindings(pattern) {
                    self.note_local_introduced(&name);
                    self.record_use(
                        body_entry,
                        UseSite {
                            binding: name.clone(),
                            kind: UseKind::Define,
                            span: pattern.span,
                            consume_origin: ConsumeOrigin::Direct,
                            place: PlacePath::new(),
                            capture_scope: None,
                        },
                    );
                }

                let frame = LoopFrame {
                    label: label.clone(),
                    break_target: merge,
                    continue_target: header,
                    defer_depth: self.defer_stack.len(),
                    block: false,
                };
                let mut new_loops = loops.to_vec();
                new_loops.push(frame);
                let body_exit = self.lower_block(body, body_entry, exit, &new_loops);
                self.add_edge(body_exit, header);
                self.pop_cleanup_rename_frame();
                merge
            }
            ExprKind::For {
                label,
                pattern,
                iterable,
                body,
                ..
            } => {
                // Iterable is evaluated once before the loop.
                let after_iter = self.lower_expr(iterable, cur, exit, loops);
                let header = self.new_block();
                self.add_edge(after_iter, header);
                let body_entry = self.new_block();
                self.add_edge(header, body_entry);
                let merge = self.new_block();
                self.add_edge(header, merge);

                // Scope the loop variable to a per-loop rename frame (`@forN`),
                // exactly like match arms (`@armN`). The loop var is a fresh
                // binding distinct from any outer binding of the same name;
                // without scoping it, a binding consumed BEFORE the loop (e.g.
                // moved into the Vec being iterated) whose name is REUSED as
                // the loop variable pairs (as a dominance-incomparable
                // Consume/use) with the loop body's uses of the loop var and
                // spuriously fires the formal RC predicate. Codegen then
                // RC-boxes the shared name and mis-lowers the plain loop
                // element as an Rc pointer (B-2026-06-14-13: `TaskHandle.join`
                // deadlock / segfault on `for handle in handles` after
                // `let handle = spawn(); push(handle)`). The frame also records
                // a `Define` for the loop var (fresh each iteration, before the
                // body's uses, as `StmtKind::Let` does) and marks it
                // loop-local so consuming it inside the body stays safe.
                self.push_for_rename_frame();
                for name in pattern_bindings(pattern) {
                    self.note_local_introduced(&name);
                    self.record_use(
                        body_entry,
                        UseSite {
                            binding: name.clone(),
                            kind: UseKind::Define,
                            span: pattern.span,
                            consume_origin: ConsumeOrigin::Direct,
                            place: PlacePath::new(),
                            capture_scope: None,
                        },
                    );
                }

                let frame = LoopFrame {
                    label: label.clone(),
                    break_target: merge,
                    continue_target: header,
                    defer_depth: self.defer_stack.len(),
                    block: false,
                };
                let mut new_loops = loops.to_vec();
                new_loops.push(frame);
                let body_exit = self.lower_block(body, body_entry, exit, &new_loops);
                self.add_edge(body_exit, header);
                self.pop_cleanup_rename_frame();
                merge
            }
            ExprKind::Loop { label, body, .. } => {
                let header = self.new_block();
                self.add_edge(cur, header);
                let merge = self.new_block();
                let frame = LoopFrame {
                    label: label.clone(),
                    break_target: merge,
                    continue_target: header,
                    defer_depth: self.defer_stack.len(),
                    block: false,
                };
                let mut new_loops = loops.to_vec();
                new_loops.push(frame);
                let body_exit = self.lower_block(body, header, exit, &new_loops);
                self.add_edge(body_exit, header);
                merge
            }

            ExprKind::Break { label, value } => {
                let mut c = cur;
                if let Some(v) = value {
                    c = self.lower_expr(v, c, exit, loops);
                }
                if let Some(frame) = resolve_loop_frame(loops, label.as_deref()) {
                    // Unwind every defer frame inside the loop body
                    // (LIFO across frames, LIFO within each frame),
                    // then route to the loop's break_target. Break
                    // is a success exit so errdefers do not fire.
                    c = self.emit_unwind_chain(
                        frame.defer_depth,
                        c,
                        exit,
                        loops,
                        /*error_path=*/ false,
                    );
                    self.add_edge(c, frame.break_target);
                }
                // Successor in the linear walk is a fresh sink — anything
                // after `break` in the same source-level block is
                // unreachable, but we still need a node to attach further
                // statements to (the parser may emit them; they get an
                // unreachable sub-CFG that just isn't part of any path
                // from entry).
                self.new_block()
            }
            ExprKind::Continue { label, .. } => {
                if let Some(frame) = resolve_loop_frame(loops, label.as_deref()) {
                    let c = self.emit_unwind_chain(
                        frame.defer_depth,
                        cur,
                        exit,
                        loops,
                        /*error_path=*/ false,
                    );
                    self.add_edge(c, frame.continue_target);
                }
                self.new_block()
            }
            ExprKind::Return(value) => {
                let mut c = cur;
                if let Some(v) = value {
                    c = self.lower_expr(v, c, exit, loops);
                }
                // Full unwind of every active defer frame, in
                // reverse declaration order (innermost first), with
                // errdefer items firing because `return` is
                // conservatively treated as a non-success exit (the
                // CFG model cannot statically distinguish `return
                // Ok(...)` from `return Err(...)`; the conservative
                // classification produces sound diagnostics — defer
                // bodies may only read outer captures, so spurious
                // cleanup reads on a wrongly-classified `return
                // Ok(...)` cannot manifest as a UAM).
                c = self.emit_unwind_chain(0, c, exit, loops, /*error_path=*/ true);
                self.add_edge(c, exit);
                self.new_block()
            }
            ExprKind::Question(inner) => {
                // `?` is a conditional return: if the inner is `Err`/`None`,
                // control transfers to the function exit; otherwise it
                // continues sequentially with the unwrapped value. The
                // error edge is a non-success exit — every active
                // defer frame unwinds with errdefer items firing
                // first (LIFO), then defer items (LIFO).
                let after = self.lower_expr(inner, cur, exit, loops);
                let err_tail =
                    self.emit_unwind_chain(0, after, exit, loops, /*error_path=*/ true);
                self.add_edge(err_tail, exit);
                let cont = self.new_block();
                self.add_edge(after, cont);
                cont
            }
            ExprKind::OptionalChain { object, args, .. } => {
                let mut c = self.lower_expr(object, cur, exit, loops);
                if let Some(arg_list) = args {
                    for arg in arg_list {
                        c = self.lower_expr(&arg.value, c, exit, loops);
                    }
                }
                c
            }

            ExprKind::Closure { params, body, .. } => {
                // Capture happens at the creation site; the body
                // executes at an unknown future time (zero, one, or
                // many invocations). For the formal RC predicate to
                // see capture-position consumes as RC trigger-2
                // candidates, the closure body and the outer
                // continuation must be *sibling* blocks of the
                // creation point — neither dominating the other.
                //
                // We therefore fork `cur` into two successors:
                //   - `closure_body_block` — the body is lowered
                //     here; its uses are observed but it is a sink
                //     (it does not flow back into the outer CFG).
                //   - `after_creation` — the outer continuation; the
                //     enclosing block continues straight through this.
                //
                // A capture-position consume inside the body and a
                // subsequent outer use both descend from `cur`, so
                // both are dominated by `cur` but neither dominates
                // the other — the predicate fires (round 12.11).
                let closure_body_block = self.new_block();
                let after_creation = self.new_block();
                self.closure_creations
                    .insert(SpanKey::from_span(&expr.span), cur);
                self.add_edge(cur, closure_body_block);
                self.add_edge(cur, after_creation);
                // Tag the body root + every block minted while lowering `body`
                // as closure-body (deferred execution). `after_creation` (the
                // outer continuation) is minted above and stays untagged. Block
                // IDs keep their original mint order so witness scan order is
                // unperturbed (B-2026-07-11-9).
                self.closure_body_blocks.insert(closure_body_block);
                let owner = SpanKey::from_span(&expr.span);
                let outermost = *self.closure_owner_stack.first().unwrap_or(&owner);
                self.closure_body_owner
                    .insert(closure_body_block, outermost);
                self.closure_owner_stack.push(owner);
                self.closure_chain
                    .insert(closure_body_block, self.closure_owner_stack.clone());
                self.closure_depth += 1;
                // B-2026-10-02-94 — scope the closure's params to a frame of
                // their own, as an `if let` or `match` arm's bindings are: a
                // param is a fresh binding per call, distinct from any outer
                // local it shadows. Without the frame, `|h: Hc| keepc(h)`'s
                // consume of the PARAM paired with a later outer `keepc(h)`,
                // drew a false use-after-move, and the outer `h` was promoted
                // to an RC box that codegen then also read the param through.
                self.push_arm_rename_frame();
                for p in params {
                    for name in pattern_bindings(&p.pattern) {
                        self.note_local_introduced(&name);
                        self.record_use(
                            closure_body_block,
                            UseSite {
                                binding: name,
                                kind: UseKind::Define,
                                span: p.pattern.span,
                                consume_origin: ConsumeOrigin::Direct,
                                place: PlacePath::new(),
                                capture_scope: None,
                            },
                        );
                    }
                }
                self.lower_expr(body, closure_body_block, exit, loops);
                self.pop_cleanup_rename_frame();
                self.closure_owner_stack.pop();
                self.closure_depth -= 1;
                after_creation
            }

            ExprKind::Cast { expr: inner, .. } => self.lower_expr(inner, cur, exit, loops),
            ExprKind::Range { start, end, .. } => {
                let mut c = cur;
                if let Some(s) = start {
                    c = self.lower_expr(s, c, exit, loops);
                }
                if let Some(e) = end {
                    c = self.lower_expr(e, c, exit, loops);
                }
                c
            }

            ExprKind::Tuple(es) | ExprKind::ArrayLiteral(es) => {
                let mut c = cur;
                for e in es {
                    c = self.lower_expr(e, c, exit, loops);
                }
                c
            }
            ExprKind::PrefixCollectionLiteral { items, .. } => {
                let mut c = cur;
                for e in items {
                    c = self.lower_expr(e, c, exit, loops);
                }
                c
            }
            ExprKind::RepeatLiteral { value, count, .. } => {
                let c = self.lower_expr(value, cur, exit, loops);
                self.lower_expr(count, c, exit, loops)
            }
            ExprKind::MapLiteral { entries, .. } => {
                let mut c = cur;
                for (k, v) in entries {
                    c = self.lower_expr(k, c, exit, loops);
                    c = self.lower_expr(v, c, exit, loops);
                }
                c
            }
            ExprKind::StructLiteral { fields, spread, .. } => {
                let mut c = cur;
                for f in fields {
                    c = self.lower_expr(&f.value, c, exit, loops);
                }
                if let Some(s) = spread {
                    c = self.lower_expr(s, c, exit, loops);
                }
                c
            }

            // Block-bodied "transparent" forms — `par`, `seq`, `unsafe`,
            // `lock`, `providers`. Each evaluates its body in the current
            // sequential thread of control from the dataflow perspective:
            // every statement inside is reachable from the form's entry.
            // For `par` the body's *internal* parallelism affects Phase 2
            // (Rc → Arc promotion) but not the Phase-1 trigger predicate,
            // which only cares whether use sites are visible to the CFG.
            // Without this arm these forms would fall through `_ => cur`
            // and silently drop their bodies' use sites — see parity test
            // `parity_t1_in_par_block_predicate_matches_legacy` for the
            // shape that exposed this gap.
            ExprKind::Par(body)
            | ExprKind::Seq(body)
            | ExprKind::Unsafe(body)
            | ExprKind::Try(body) => self.lower_block(body, cur, exit, loops),
            ExprKind::Lock { body, .. } => self.lower_block(body, cur, exit, loops),
            // A labeled block: its body runs in line, and each `break 'b`
            // joins the block's end at the code after it (B-2026-11-15-94).
            // Falling through `_ => cur` dropped the body's uses and its
            // breaks' paths.
            ExprKind::LabeledBlock { label, body, .. } => {
                let merge = self.new_block();
                let mut new_loops = loops.to_vec();
                new_loops.push(LoopFrame {
                    label: Some(label.clone()),
                    break_target: merge,
                    continue_target: merge,
                    defer_depth: self.defer_stack.len(),
                    block: true,
                });
                let body_exit = self.lower_block(body, cur, exit, &new_loops);
                self.add_edge(body_exit, merge);
                merge
            }
            ExprKind::Providers { bindings, body } => {
                let mut c = cur;
                for binding in bindings {
                    c = self.lower_expr(&binding.value, c, exit, loops);
                }
                self.lower_block(body, c, exit, loops)
            }

            // Catch-all for forms that are pure leaves or decay to no-ops
            // for use-collection (e.g. type annotations, error nodes).
            // Walking them is harmless: they emit no use sites.
            _ => cur,
        }
    }
}

/// Resolve a `break` / `continue` target's loop frame. With a label,
/// walk the loop stack until we find a matching frame; without a
/// label, target the innermost loop. Returns None if the program is
/// malformed (the resolver should have caught this earlier).
fn resolve_loop_frame<'f>(loops: &'f [LoopFrame], label: Option<&str>) -> Option<&'f LoopFrame> {
    match label {
        Some(l) => loops.iter().rev().find(|f| f.label.as_deref() == Some(l)),
        None => loops.iter().rev().find(|f| !f.block),
    }
}

/// Helper: extract the binding names introduced by a pattern. Used by
/// the cleanup-rename pass (defer/errdefer body lowering) to register
/// inner-local introductions, and exposed for the integrated dataflow
/// pass.
/// Whether `pattern` binds a name of its own. The parser writes a unit
/// variant (`None`, `Dir.Up`) and a constant as a binding pattern, but a
/// binding's name is Value-class (snake_case, design.md §3 CN-5), so those
/// bind nothing (B-2026-11-26-76).
fn binds_a_value(pattern: &Pattern) -> bool {
    pattern_bindings(pattern).iter().any(|n| {
        !n.contains('.') && crate::lexer::classify_ident(n) == crate::lexer::IdentClass::Value
    })
}

pub(crate) fn pattern_bindings(pattern: &Pattern) -> Vec<String> {
    fn walk(p: &Pattern, out: &mut Vec<String>) {
        match &p.kind {
            PatternKind::Binding(name) => out.push(name.clone()),
            PatternKind::Tuple(ps) => {
                for sp in ps {
                    walk(sp, out);
                }
            }
            PatternKind::Struct { fields, .. } => {
                for f in fields {
                    if let Some(p) = &f.pattern {
                        walk(p, out);
                    } else {
                        out.push(f.name.clone());
                    }
                }
            }
            PatternKind::TupleVariant { patterns, .. } => {
                for sp in patterns {
                    walk(sp, out);
                }
            }
            PatternKind::AtBinding { name, pattern, .. } => {
                out.push(name.clone());
                walk(pattern, out);
            }
            PatternKind::Or(alts) => {
                if let Some(first) = alts.first() {
                    walk(first, out);
                }
            }
            // A slice pattern binds too — `[first, ..rest]` introduces both
            // names. Until B-2026-08-18-44 these fell into the catch-all below
            // and were DROPPED, so the CFG recorded no `Define` for them and
            // `note_local_introduced` never saw them. A slice binding that
            // shadowed an already-consumed outer name of the same spelling then
            // read as a use of the MOVED value: `let t = s;` followed by
            // `match … { [s, ..rest] => … s … }` reported a false
            // use-after-move. Every other binding form was already here; slice
            // was the one gap.
            PatternKind::Slice {
                prefix,
                rest,
                suffix,
            } => {
                for sp in prefix.iter().chain(suffix.iter()) {
                    walk(sp, out);
                }
                if let Some(crate::ast::RestPattern::Bound(name, _)) = rest {
                    out.push(name.clone());
                }
            }
            // Exhaustive on purpose — no catch-all. The dropped-`Slice` bug
            // above is exactly what a `_` arm hides, so a new `PatternKind`
            // must break this build rather than silently bind nothing.
            PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::RangePattern { .. } => {}
        }
    }
    let mut v = Vec::new();
    walk(pattern, &mut v);
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse, resolve};

    fn cfg_of(src: &str) -> Cfg {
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
        let main = parsed
            .program
            .items
            .iter()
            .find_map(|i| {
                if let crate::ast::Item::Function(f) = i {
                    if f.name == "main" {
                        return Some(f);
                    }
                }
                None
            })
            .expect("no fn main in source");
        build_cfg(&main.body)
    }

    #[test]
    fn linear_program_is_one_real_block_plus_exit() {
        // No control-flow constructs — entry block flows directly to the
        // synthetic exit. (build_cfg always adds an implicit
        // fall-through edge to exit.)
        let cfg = cfg_of("fn main() { let x = 1; let y = x + 2; }");
        assert!(cfg.num_blocks() >= 2);
        assert_eq!(cfg.entry, 0);
        // Entry should reach exit.
        assert!(cfg.block(cfg.entry).successors.contains(&cfg.exit));
    }

    #[test]
    fn linear_program_records_reads_in_order() {
        let cfg = cfg_of("fn main() { let x = 1; let y = x + x; let _z = y; }");
        let entry = cfg.block(cfg.entry);
        // Filter to READ sites: `let`-introductions now also record a
        // `Define` rebind marker (B-2026-06-12-6 cluster 2), which is
        // not a read and would otherwise interleave here.
        let user_names: Vec<&str> = entry
            .uses
            .iter()
            .filter(|u| u.kind == UseKind::Read)
            .map(|u| u.binding.as_str())
            .filter(|n| matches!(*n, "x" | "y"))
            .collect();
        assert_eq!(user_names, vec!["x", "x", "y"]);
    }

    #[test]
    fn match_arm_and_if_let_bindings_record_define_use_sites() {
        // B-2026-07-22-13: a match-arm / `if let` pattern binding must record
        // a `Define` use-site (like `let`), so `loop_of_consume_candidates`
        // recognizes it as freshly re-bound each iteration and does NOT
        // spuriously RC-box a loop-body binding consumed exactly once. Before
        // the fix only `note_local_introduced` ran, leaving no `Define`.
        let cfg = cfg_of(
            "enum E { N, Some(String) }\n\
             fn take(s: String) -> i64 { s.len() as i64 }\n\
             fn main() {\n\
                 let e = Some(\"x\");\n\
                 match e { Some(g) => { take(g); } N => {} }\n\
                 let f = Some(\"y\");\n\
                 if let Some(h) = f { take(h); }\n\
             }",
        );
        let has_define = |prefix: &str| {
            (0..cfg.num_blocks()).any(|i| {
                cfg.block(i)
                    .uses
                    .iter()
                    .any(|u| u.kind == UseKind::Define && u.binding.starts_with(prefix))
            })
        };
        assert!(
            has_define("g"),
            "match-arm binding `g` must record a `Define` use-site"
        );
        assert!(
            has_define("h"),
            "`if let` binding `h` must record a `Define` use-site"
        );
    }

    #[test]
    fn sibling_match_arms_get_distinct_arm_renamed_bindings() {
        // Each arm's pattern bindings are alpha-renamed with a per-arm suffix,
        // so a same-named binding in sibling arms (`A(s)` / `B(s)`) becomes two
        // distinct internal names — no cross-arm pair can form in the RC
        // predicate. The bare `s` must not survive as a recorded use; instead
        // two distinct `s@armN` names appear.
        let cfg = cfg_of(
            "shared enum E { A(String), B(String) }\n\
             fn consume(s: String) -> i64 { s.len() as i64 }\n\
             fn main() {\n\
                 let e = A(\"x\");\n\
                 match e {\n\
                     A(s) => { consume(s); }\n\
                     B(s) => { consume(s); }\n\
                 }\n\
             }",
        );
        let binding_names: std::collections::HashSet<&str> = (0..cfg.num_blocks())
            .flat_map(|i| cfg.block(i).uses.iter())
            .map(|u| u.binding.as_str())
            .filter(|n| n.starts_with('s'))
            .collect();
        assert!(
            !binding_names.contains("s"),
            "the bare arm binding `s` must be renamed, got: {binding_names:?}"
        );
        let arm_renamed: Vec<&str> = binding_names
            .iter()
            .copied()
            .filter(|n| n.starts_with("s@arm"))
            .collect();
        assert!(
            arm_renamed.len() >= 2,
            "sibling arms must yield ≥2 distinct `s@armN` names, got: {binding_names:?}"
        );
    }

    #[test]
    fn if_else_creates_three_branches_meeting_at_merge() {
        // cond → then-entry, cond → else-entry, both reach merge.
        let cfg = cfg_of(
            "fn main() {\n\
                 let c = true;\n\
                 if c { let _a = 1; } else { let _b = 2; }\n\
             }",
        );
        // There should be at least: entry, then-entry, else-entry, merge,
        // exit — five distinct blocks.
        assert!(cfg.num_blocks() >= 5);

        // The entry block reads `c` and then forks.
        let entry_uses: Vec<&str> = cfg
            .block(cfg.entry)
            .uses
            .iter()
            .map(|u| u.binding.as_str())
            .collect();
        assert!(entry_uses.contains(&"c"), "entry reads c: {entry_uses:?}");
        assert_eq!(
            cfg.block(cfg.entry).successors.len(),
            2,
            "if-cond block must have two successors (then + else)"
        );

        // No use-after-move regression: every successor of entry should
        // eventually reach the exit block.
        assert!(reaches(&cfg, cfg.entry, cfg.exit));
    }

    #[test]
    fn while_loop_has_back_edge_to_header() {
        let cfg = cfg_of(
            "fn main() {\n\
                 let mut i = 0;\n\
                 while i < 3 { i = i + 1; }\n\
             }",
        );
        // The header has at least two successors — body-entry and merge.
        let header = cfg
            .blocks
            .iter()
            .find(|b| b.successors.len() >= 2 && b.id != cfg.entry)
            .expect("expected a header block with two successors");
        // Some block must have the header as a successor (the back edge).
        let has_back = cfg.blocks.iter().any(|b| b.successors.contains(&header.id));
        assert!(has_back, "expected a back edge into the loop header");
    }

    #[test]
    fn return_terminates_with_edge_to_exit() {
        let cfg = cfg_of(
            "fn main() {\n\
                 let x = 5;\n\
                 if x > 0 { return; }\n\
                 let _y = x;\n\
             }",
        );
        // Some block must point to exit — both the explicit `return` and
        // the function-end fall-through.
        let preds_of_exit: Vec<BlockId> = cfg
            .blocks
            .iter()
            .filter(|b| b.successors.contains(&cfg.exit))
            .map(|b| b.id)
            .collect();
        assert!(
            preds_of_exit.len() >= 2,
            "expected ≥2 preds of exit (return + fall-through), got {}",
            preds_of_exit.len()
        );
    }

    #[test]
    fn break_routes_to_loop_merge() {
        let cfg = cfg_of(
            "fn main() {\n\
                 loop { break; }\n\
             }",
        );
        // After lowering, the loop header has the body block, which
        // contains the break — it routes to the merge block (which then
        // falls through to exit).
        assert!(reaches(&cfg, cfg.entry, cfg.exit));
    }

    #[test]
    fn continue_routes_to_header() {
        let cfg = cfg_of(
            "fn main() {\n\
                 let mut i = 0;\n\
                 while i < 3 {\n\
                     i = i + 1;\n\
                     continue;\n\
                 }\n\
             }",
        );
        assert!(reaches(&cfg, cfg.entry, cfg.exit));
    }

    #[test]
    fn match_lowers_to_one_branch_per_arm() {
        let cfg = cfg_of(
            "fn main() {\n\
                 let n = 1;\n\
                 match n { 1 => { let _ = 1; }, 2 => { let _ = 2; }, _ => { let _ = 0; } }\n\
             }",
        );
        // The scrutinee block should have one successor per arm.
        let scrut_block = cfg
            .blocks
            .iter()
            .find(|b| b.successors.len() == 3)
            .expect("expected a 3-way match dispatch block");
        assert_eq!(scrut_block.successors.len(), 3);
        assert!(reaches(&cfg, cfg.entry, cfg.exit));
    }

    #[test]
    fn method_call_with_sink_arg_forks_into_sibling_sink() {
        // Round 12.12: when a method call's arg span is in
        // `sink_arg_spans`, the CFG lowers it into a sibling sink block
        // of the call site so its consume is dominance-incomparable
        // with subsequent outer uses. This test synthesizes a
        // Classification by hand to exercise the fork shape without
        // depending on the full classifier pipeline.
        let parsed = crate::parse(
            "struct Widget { value: i64 }\n\
             struct Bag { count: i64 }\n\
             impl Bag {\n\
                 fn insert(mut ref self, key: i64, value: Widget) { }\n\
             }\n\
             fn audit(w: Widget) { }\n\
             fn main() {\n\
                 let w = Widget { value: 42 };\n\
                 let mut bag = Bag { count: 0 };\n\
                 bag.insert(0, w);\n\
                 audit(w);\n\
             }",
        );
        assert!(
            parsed.errors.is_empty(),
            "parse errors: {:?}",
            parsed.errors
        );

        // Pull the `MethodCall` arg span for `w` out of the AST.
        let main = parsed
            .program
            .items
            .iter()
            .find_map(|i| {
                if let crate::ast::Item::Function(f) = i {
                    if f.name == "main" {
                        return Some(f);
                    }
                }
                None
            })
            .unwrap();

        // Drill: stmts[2] (zero-indexed) is `bag.insert(0, w);`.
        let mc_stmt = &main.body.stmts[2];
        let StmtKind::Expr(mc_expr) = &mc_stmt.kind else {
            panic!("expected expression statement");
        };
        let ExprKind::MethodCall { args, .. } = &mc_expr.kind else {
            panic!("expected method call");
        };
        // Synthesize a classification that marks the `w` arg (args[1])
        // as a sink-arg and tags its identifier-leaf use as Consume.
        let w_arg_span = args[1].value.span;
        let mut classification = Classification::default();
        classification
            .sink_arg_spans
            .insert(SpanKey::from_span(&w_arg_span));
        classification
            .kinds
            .insert(SpanKey::from_span(&w_arg_span), UseKind::Consume);

        let cfg = build_cfg_with_classification(&main.body, &classification, &[]);

        // Find the block that records the Consume of `w` — that's the
        // sink block. Its successor list must NOT include any block
        // that records the subsequent outer Read of `w` from `audit(w)`.
        let consume_block = cfg
            .blocks
            .iter()
            .find(|b| {
                b.uses
                    .iter()
                    .any(|u| u.binding == "w" && u.kind == UseKind::Consume)
            })
            .expect("expected a block with Consume of w");
        let read_blocks: Vec<BlockId> = cfg
            .blocks
            .iter()
            .filter(|b| {
                b.uses
                    .iter()
                    .any(|u| u.binding == "w" && u.kind == UseKind::Read)
            })
            .map(|b| b.id)
            .collect();
        for rb in &read_blocks {
            assert!(
                !consume_block.successors.contains(rb),
                "sink block {} should not flow directly to read block {}",
                consume_block.id,
                rb
            );
        }

        // The dominator predicate should fire — neither block dominates
        // the other.
        let dom = crate::dominator::compute_dominators(&cfg);
        for rb in &read_blocks {
            assert!(
                !dom.dominates(consume_block.id, *rb),
                "consume block must not dominate read block (sibling sink)"
            );
            assert!(
                !dom.dominates(*rb, consume_block.id),
                "read block must not dominate consume block (sibling sink)"
            );
        }
    }

    fn cfg_records_d_inside(form_src: &str) -> Cfg {
        // Build a small program where `d` is used inside the `form_src`
        // block-bodied form. Round 12.13's CFG arm should walk into the
        // body and record the use.
        let src = format!(
            "struct Data {{ value: i64 }}\n\
             fn use_d(d: Data) {{ }}\n\
             fn main() {{\n\
                 let d = Data {{ value: 0 }};\n\
                 {form_src}\n\
             }}"
        );
        cfg_of(&src)
    }

    fn assert_use_of_d_recorded(cfg: &Cfg, form_label: &str) {
        let total: usize = cfg
            .blocks
            .iter()
            .map(|b| b.uses.iter().filter(|u| u.binding == "d").count())
            .sum();
        assert!(
            total >= 1,
            "expected at least one CFG use of `d` inside `{form_label}` body — got {total}"
        );
    }

    #[test]
    fn par_block_body_uses_are_visible_in_cfg() {
        // Round 12.13: `par { ... }` no longer falls through `_ => cur`
        // — its body is walked and use sites become CFG `UseSite`s.
        // Without this round's arm, `total` would be 0 and the parity
        // test `parity_t1_in_par_block_predicate_matches_legacy` would
        // not see the second use of `d`.
        let cfg = cfg_records_d_inside("par { use_d(d); }");
        assert_use_of_d_recorded(&cfg, "par");
    }

    #[test]
    fn seq_block_body_uses_are_visible_in_cfg() {
        let cfg = cfg_records_d_inside("seq { use_d(d); }");
        assert_use_of_d_recorded(&cfg, "seq");
    }

    #[test]
    fn unsafe_block_body_uses_are_visible_in_cfg() {
        let cfg = cfg_records_d_inside("unsafe { use_d(d); }");
        assert_use_of_d_recorded(&cfg, "unsafe");
    }

    #[test]
    fn predecessors_match_successors() {
        let cfg = cfg_of(
            "fn main() {\n\
                 let c = true;\n\
                 if c { let _ = 1; } else { let _ = 2; }\n\
             }",
        );
        // For every edge (a → b) recorded as a successor of a, b must
        // list a as a predecessor.
        for b in &cfg.blocks {
            for s in &b.successors {
                let preds = cfg.predecessors(*s);
                assert!(
                    preds.contains(&b.id),
                    "edge {} → {} is not in the predecessor list of {}",
                    b.id,
                    s,
                    s
                );
            }
        }
    }

    /// Reachability check: BFS from `from` looking for `to`.
    fn reaches(cfg: &Cfg, from: BlockId, to: BlockId) -> bool {
        let mut seen = vec![false; cfg.num_blocks()];
        let mut stack = vec![from];
        while let Some(b) = stack.pop() {
            if b == to {
                return true;
            }
            if seen[b] {
                continue;
            }
            seen[b] = true;
            for s in &cfg.blocks[b].successors {
                stack.push(*s);
            }
        }
        false
    }

    // ── defer / errdefer cleanup-edge lowering ────────────────────

    #[test]
    fn defer_body_use_appears_after_subsequent_consume() {
        // `let x = ...; defer use(x); consume(x);` — the defer
        // body's read of `x` must appear in a cleanup block
        // downstream of the consume site (NOT at the lexical defer
        // declaration position). Pre-round-12.41 the body was
        // walked inline, so the read landed before the consume in
        // source order — masking the use-after-move (the defer
        // actually fires at scope exit, after the consume).
        let cfg = cfg_of(
            "struct Box { v: i64 }\n\
             fn use_x(b: ref Box) { }\n\
             fn drop_x(b: Box) { }\n\
             fn main() {\n\
                 let x = Box { v: 0 };\n\
                 defer { use_x(x); }\n\
                 drop_x(x);\n\
             }",
        );
        // Find the function-entry block (records `let x` and the
        // `drop_x(x)` arg). Then find any block reading `x` that is
        // a successor of (or downstream of) the entry — the defer
        // cleanup chain.
        let entry_uses: Vec<&str> = cfg
            .block(cfg.entry)
            .uses
            .iter()
            .map(|u| u.binding.as_str())
            .collect();
        // Entry should record the consume of `x` (passed to drop_x).
        assert!(
            entry_uses.contains(&"x"),
            "entry should record `x` use from drop_x(x): {entry_uses:?}"
        );
        // Some block strictly downstream of the entry must record a
        // read of `x` from the defer body's `use_x(x)` call.
        let downstream_x_uses: usize = cfg
            .blocks
            .iter()
            .filter(|b| b.id != cfg.entry)
            .map(|b| b.uses.iter().filter(|u| u.binding == "x").count())
            .sum();
        assert!(
            downstream_x_uses >= 1,
            "expected ≥1 use of `x` in a cleanup block downstream of entry, got {downstream_x_uses}"
        );
    }

    #[test]
    fn defer_body_does_not_walk_inline_at_declaration_site() {
        // The defer body's content must NOT appear inline in the
        // block where the `defer` statement was declared. Post
        // round-12.41 the body lowers onto exit edges, so a
        // function whose only use of `x` is inside a defer body
        // should record `x` only in cleanup blocks — not in the
        // function-entry block. (Without the round, the inline
        // walk would record `x` directly in the entry block,
        // failing this assertion.)
        let cfg = cfg_of(
            "struct Box { v: i64 }\n\
             fn use_x(b: ref Box) { }\n\
             fn main() {\n\
                 let x = Box { v: 0 };\n\
                 defer { use_x(x); }\n\
             }",
        );
        let entry_x_uses = cfg
            .block(cfg.entry)
            .uses
            .iter()
            // Exclude the `let x = …` introduction's `Define` marker
            // (B-2026-06-12-6 cluster 2) — it legitimately lives in the
            // declaration block; this test is about the DEFER body's
            // read of `x` not being walked inline.
            .filter(|u| u.binding == "x" && u.kind != UseKind::Define)
            .count();
        assert_eq!(
            entry_x_uses, 0,
            "defer body must not be walked inline in declaration block; entry has {entry_x_uses} uses of `x`"
        );
        // It must appear somewhere though — in a cleanup block
        // downstream of entry.
        let total_x: usize = cfg
            .blocks
            .iter()
            .map(|b| b.uses.iter().filter(|u| u.binding == "x").count())
            .sum();
        assert!(
            total_x >= 1,
            "defer body's read of `x` must appear in some cleanup block, got {total_x}"
        );
    }

    #[test]
    fn errdefer_body_is_emitted_on_question_error_edge() {
        // `errdefer` fires on error paths: a `?`-error edge must
        // route through a cleanup block that contains the
        // errdefer body's uses. (Compare to fall-through, which
        // does NOT include errdefer items.)
        let cfg = cfg_of(
            "struct E { msg: i64 }\n\
             struct T { v: i64 }\n\
             fn try_op() -> Result[T, E] { Ok(T { v: 0 }) }\n\
             fn cleanup(b: ref T) { }\n\
             fn main() -> Result[T, E] {\n\
                 let x = T { v: 0 };\n\
                 errdefer { cleanup(x); }\n\
                 let y = try_op()?;\n\
                 Ok(y)\n\
             }",
        );
        // Some block must read `x` (the errdefer body fires on ?-error).
        let x_reads: usize = cfg
            .blocks
            .iter()
            .map(|b| b.uses.iter().filter(|u| u.binding == "x").count())
            .sum();
        assert!(
            x_reads >= 1,
            "errdefer body must place a read of `x` in the ?-error cleanup chain, got {x_reads}"
        );
    }

    #[test]
    fn defer_body_inner_locals_alpha_renamed_per_cleanup_site() {
        // Round 12.41 lowers each defer body per-exit-site. Inner-
        // locals introduced inside the body (here `local`) appear in
        // every cleanup block — without per-cleanup-site renaming
        // those duplicates would pair as dominance-incomparable
        // Consume sites and spuriously fire the formal RC predicate
        // for a binding that has only one live instance per emission.
        // The CFG builder mangles each inner-local with a suffix
        // unique to its cleanup-site lowering.
        let cfg = cfg_of(
            "struct Box { v: i64 }\n\
             fn use_local(b: ref Box) { }\n\
             fn main() {\n\
                 let x = 1;\n\
                 defer { let local = Box { v: 0 }; use_local(local); }\n\
                 if x > 0 { return; }\n\
             }",
        );
        let mut local_bare = 0;
        let mut local_mangled: std::collections::HashSet<String> = Default::default();
        for block in &cfg.blocks {
            for u in &block.uses {
                if u.binding == "local" {
                    local_bare += 1;
                } else if u.binding.starts_with("local@") {
                    local_mangled.insert(u.binding.clone());
                }
            }
        }
        assert_eq!(
            local_bare, 0,
            "bare `local` must not appear in any UseSite after renaming"
        );
        assert!(
            local_mangled.len() >= 2,
            "at least two distinct mangled `local` names must appear (one per cleanup site); got {local_mangled:?}"
        );
    }

    #[test]
    fn defer_body_outer_capture_keeps_bare_name() {
        // The renaming targets inner-locals introduced inside the
        // body; outer captures (referenced from the body but defined
        // in the enclosing scope) keep their bare name. The formal
        // RC predicate must continue to see all cleanup-block reads
        // of the same outer capture as one binding.
        let cfg = cfg_of(
            "struct Box { v: i64 }\n\
             fn use_x(b: ref Box) { }\n\
             fn main() {\n\
                 let x = Box { v: 0 };\n\
                 defer { use_x(x); }\n\
                 if x.v > 0 { return; }\n\
             }",
        );
        let mut x_bare = 0;
        for block in &cfg.blocks {
            for u in &block.uses {
                if u.binding == "x" {
                    x_bare += 1;
                }
                assert!(
                    !u.binding.starts_with("x@"),
                    "outer capture `x` must not be renamed; got `{}`",
                    u.binding
                );
            }
        }
        assert!(
            x_bare > 0,
            "outer-capture `x` reads must appear under their bare name"
        );
    }

    #[test]
    fn defer_lifo_order_in_fall_through_cleanup() {
        // Two defers in declaration order A then B; fall-through
        // cleanup must walk B's body before A's body. Encode this
        // by reading two distinct outer bindings and checking the
        // cleanup-block order.
        let cfg = cfg_of(
            "struct Box { v: i64 }\n\
             fn use_a(b: ref Box) { }\n\
             fn use_b(b: ref Box) { }\n\
             fn main() {\n\
                 let a = Box { v: 1 };\n\
                 let b = Box { v: 2 };\n\
                 defer { use_a(a); }\n\
                 defer { use_b(b); }\n\
             }",
        );
        // Walk forward from entry, collecting bindings read in source
        // order across blocks. The first cleanup block should read
        // `b` (last-declared defer fires first), a later block reads `a`.
        let mut seen_a_first = false;
        let mut a_block: Option<BlockId> = None;
        let mut b_block: Option<BlockId> = None;
        for blk in &cfg.blocks {
            for u in &blk.uses {
                // Skip the `let a`/`let b` introduction `Define` markers
                // (B-2026-06-12-6 cluster 2) — they sit in the declaration
                // block; this test tracks the DEFER-body reads, whose LIFO
                // ordering across cleanup blocks is the property under test.
                if u.kind == UseKind::Define {
                    continue;
                }
                if u.binding == "a" && a_block.is_none() {
                    a_block = Some(blk.id);
                    if b_block.is_none() {
                        seen_a_first = true;
                    }
                }
                if u.binding == "b" && b_block.is_none() {
                    b_block = Some(blk.id);
                }
            }
        }
        let (a_block, b_block) = (
            a_block.expect("defer body for `a` must record a use"),
            b_block.expect("defer body for `b` must record a use"),
        );
        // In LIFO order (b's defer fires first), `b`'s use should
        // appear in a block dominating `a`'s use, OR at minimum
        // `b`'s block id is less than `a`'s block id (block ids
        // are allocated in walk order, and the cleanup walker
        // emits LIFO). Check the latter as a robust ordering
        // signal that does not depend on the dominator computation.
        assert!(
            !seen_a_first,
            "expected b's defer to fire first (LIFO), but `a` was recorded earlier"
        );
        assert!(
            b_block < a_block,
            "expected b's cleanup block ({b_block}) to come before a's ({a_block}) in LIFO order"
        );
    }
}
