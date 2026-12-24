//! Formal RC-condition evaluator on top of the structured CFG and
//! dominator tree built in `src/cfg.rs` and `src/dominator.rs`.
//!
//! Per design.md § Part 4 RC Dataflow Specification, a binding requires
//! RC fallback when there exist two use-sites C and U (with C ≠ U) such
//! that C is a *consume* and neither block(C) dominates block(U) nor
//! block(U) dominates block(C):
//!
//! ```text
//!     ∃C, U.  C ≠ U  ∧  kind(C) = Consume
//!                    ∧  ¬dom(block(C), block(U))
//!                    ∧  ¬dom(block(U), block(C))
//! ```
//!
//! This is a *necessary* condition for trigger 1 (branch-divergent
//! re-use after consume); the loop-of-consume rule and the trigger-2/3
//! flavors layer in via the use classifier, which is staged for a
//! subsequent round.
//!
//! ## Status
//!
//! Round 12.8 ships the predicate evaluator with synthesized-CFG unit
//! tests. The use classifier (which uses `TypeCheckResult` to mark
//! Consume positions) and the wiring into `src/ownership.rs` follow in
//! later rounds — until then, the linear forward state machine in
//! `ownership.rs` continues to drive live RC fallback decisions.

use crate::ast::{Function, ImplBlock, ImplItem, Item, Program};
use crate::cfg::{
    build_cfg_with_classification, place_paths_disjoint, place_rebind_covers, BlockId, Cfg,
    ConsumeOrigin, PlacePath, UseKind, UseSite,
};
use crate::dominator::{compute_dominators, DominatorTree};
use crate::token::Span;
use crate::typechecker::TypeCheckResult;
use crate::use_classifier::{
    classify_function_body_with, param_types_for_function, ClassifierPrelude,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::HashMap;

/// Witness pair for a binding that satisfies the formal RC condition.
/// `consume_span` is the Consume use-site C; `other_use_span` is some
/// other use-site U (Read or Consume) where neither block dominates the
/// other. The first witness encountered per binding is kept.
///
/// `consume_origin` is the flavor tag carried on the Consume site C
/// (round 12.14): `Direct` for branch-divergent shapes, `ClosureCapture`
/// for capture-position consumes inside a closure body, `ContainerStore`
/// for sink-args of `mut ref self` method calls. The eventual in-place
/// integration into `OwnershipChecker::check_function_body` will map
/// this onto the legacy `RcTrigger` enum so `RcEntry` records carry the
/// same flavor labels the linear forward state machine produces today.
#[derive(Debug, Clone)]
pub struct RcWitness {
    pub binding: String,
    pub consume_span: Span,
    pub other_use_span: Span,
    pub consume_block: BlockId,
    pub other_block: BlockId,
    pub consume_origin: ConsumeOrigin,
}

/// Evaluate the formal RC predicate over every binding referenced in the
/// CFG. Returns one witness per binding satisfying the predicate (the
/// first such pair encountered in block-id / source order). Bindings
/// with no Consume sites, or whose Consume sites all dominate / are
/// dominated by every other use, are absent from the map.
pub fn rc_candidates(cfg: &Cfg, dom: &DominatorTree) -> HashMap<String, RcWitness> {
    rc_candidates_from_sites(&collect_use_sites(cfg), cfg, dom)
}

/// Every `(block, intra-block index, use)` triple bucketed by binding
/// name, BY REFERENCE into the CFG. Source order is preserved within
/// each bucket because `cfg.blocks` is iterated in ascending id order
/// and `block.uses` is in source order. Built once per CFG and shared
/// by the candidate passes — the four per-pass builds this replaces
/// each cloned every binding String and every `UseSite` (DHAT: ~6.5%
/// of all front-end allocation bytes).
pub(crate) type UseSitesByBinding<'a> = FxHashMap<&'a str, Vec<(BlockId, usize, &'a UseSite)>>;

pub(crate) fn collect_use_sites(cfg: &Cfg) -> UseSitesByBinding<'_> {
    let mut sites: UseSitesByBinding<'_> = FxHashMap::default();
    for block in &cfg.blocks {
        for (idx, u) in block.uses.iter().enumerate() {
            sites
                .entry(u.binding.as_str())
                .or_default()
                .push((block.id, idx, u));
        }
    }
    sites
}

pub(crate) fn rc_candidates_from_sites(
    sites: &UseSitesByBinding<'_>,
    cfg: &Cfg,
    dom: &DominatorTree,
) -> HashMap<String, RcWitness> {
    let mut witnesses = HashMap::new();
    for (binding, uses) in sites {
        let w = match declared_in_closure_with_nested_sites(uses, cfg) {
            Some(depth) => first_witness(binding, uses, &cfg.relative_to(depth), dom),
            None => first_witness(binding, uses, cfg, dom),
        };
        if let Some(w) = w {
            witnesses.insert(binding.to_string(), w);
        }
    }
    witnesses
}

/// The closure depth a binding is declared at, when that is inside some
/// closure's body and a site of it sits in a closure nested deeper still
/// (`|| { let s = ..; let k = || take(s); s.len() }`). Seen from the body
/// that declares it, the binding is a plain local and the nested closure a
/// closure, so the predicate judges it against [`Cfg::relative_to`] that
/// depth, where the inner closure's body runs at its invocation. Judged
/// against the whole CFG every site is in some closure body, and the
/// inner closure's move was paired as an ordinary statement whose block
/// reaches nothing (B-2026-11-27-66).
fn declared_in_closure_with_nested_sites(
    uses: &[(BlockId, usize, &UseSite)],
    cfg: &Cfg,
) -> Option<usize> {
    let depth = uses
        .iter()
        .filter(|(_, _, u)| u.kind == UseKind::Define)
        .map(|(b, _, _)| cfg.closure_depth(*b))
        .min()?;
    (depth > 0 && uses.iter().any(|(b, _, _)| cfg.closure_depth(*b) > depth)).then_some(depth)
}

/// Strict-precedence relation over `(block, intra-block-index)` pairs.
/// Site A precedes site B iff A and B are in the same block and A's
/// intra-block index is strictly less than B's, OR A's block strictly
/// dominates B's. The relation is transitive: if A precedes M and
/// M precedes B then A precedes B (same-block index ordering composes
/// trivially; cross-block dominance is transitive; mixed cases reduce
/// to `dom(bA, bB)` since the same-block side either tightens to
/// `bA == bB` or feeds into the dominance check). Round 12.19 uses
/// this for the reassign-kill check.
fn precedes(ab: BlockId, ai: usize, bb: BlockId, bi: usize, dom: &DominatorTree) -> bool {
    if ab == bb {
        ai < bi
    } else {
        dom.dominates(ab, bb)
    }
}

/// True iff some Reassign R among `uses` lies strictly between C and U
/// in the precedence order — i.e. C precedes R and R precedes U. Such
/// an R rebinds the binding before U executes on every path that runs
/// both C and U, so the consume at C does not reach U.
///
/// Soundness for the RC predicate: when (C, U) are dominance-incomparable
/// (the formal RC shape — `¬dom(C,U) ∧ ¬dom(U,C)`), no R can satisfy
/// both `precedes(C, R)` and `precedes(R, U)` because precedence is
/// transitive (it would imply `precedes(C, U)`, contradicting
/// incomparability). The kill is therefore vacuous for `first_witness`;
/// it bites for the UAM check, where (C, U) are dominance-comparable.
fn reassign_kills(
    uses: &[(BlockId, usize, &UseSite)],
    cb: BlockId,
    ci: usize,
    ub: BlockId,
    ui: usize,
    dom: &DominatorTree,
    consumed: &PlacePath,
) -> bool {
    uses.iter().any(|(rb, ri, r)| {
        r.kind == UseKind::Reassign
            // B-2026-08-04-18: a projection reassign (`t.0 = e`) rebinds
            // only its own element, so it kills a consume of that element
            // or deeper — never a consume of the whole aggregate. Bare
            // reassigns carry the empty place and still cover everything.
            && place_rebind_covers(&r.place, consumed)
            && precedes(cb, ci, *rb, *ri, dom)
            && precedes(*rb, *ri, ub, ui, dom)
    })
}

/// True iff EVERY CFG path from the consume at `(cb, ci)` to the use at
/// `(ub, ui)` threads a Reassign of the binding that rebinds it after the
/// consume — so the consumed value is provably dead before U reads it.
///
/// This is the reachability-precise companion to [`reassign_kills`]. That
/// dominance-based check is (per its own doc) *vacuous* for the RC shape,
/// where (C, U) are dominance-incomparable: no reassign R can `precedes(C,
/// R) ∧ precedes(R, U)` because precedence is transitive. But a loop makes
/// (C, U) incomparable while still routing every real C→U path through an
/// in-loop reassign: the back-edge gives the loop header (hence the exit)
/// an *entry* predecessor, so the reassign block does not *dominate* the
/// exit even though control can only leave the loop after threading it
/// (`let mut buf; loop { let x = match buf {..}; buf = ..; }; buf`). Pure
/// dominance misses that and the formal predicate spuriously RC-boxes
/// `buf`; boxing a *reassigned* Option/enum local then miscompiles (the
/// value-typed store smashes the box-pointer slot — B-2026-07-10-4).
///
/// CFG reachability catches it: a block that reassigns the binding kills
/// the consumed value on every path threading it, so removing those
/// blocks and asking "is U still reachable from C?" is exactly "can the
/// consumed value reach U?". Reachable ⇒ a live path exists ⇒ NOT killed
/// (the genuine RC / UAM shapes, which carry no reassign, always stay
/// reachable and keep firing). `cb != ub` is guaranteed by the caller's
/// dominance-comparability filter (a block dominates itself).
fn reassign_kills_by_reachability(
    uses: &[(BlockId, usize, &UseSite)],
    cfg: &Cfg,
    cb: BlockId,
    ci: usize,
    ub: BlockId,
    ui: usize,
    consumed: &PlacePath,
) -> bool {
    // A `let x = …` re-declaration inside a loop re-initialises the binding
    // each iteration, so from a consume C's perspective the next iteration's
    // Define kills the consumed value just as a `x = …` Reassign would. Both
    // are rebinds; the three sibling predicates (loop-of-consume, trigger-2/3)
    // already treat `Reassign | Define` alike, so this reachability companion
    // must too — otherwise the natural "build a nested Vec row-by-row in a
    // loop" shape (`while … { let mut row = Vec.new(); …; outer.push(row) }`)
    // spuriously RC-boxes `row`, because the loop-body `let` isn't recognised
    // as the kill that disconnects the back-edge C→U path (B-2026-07-17-…).
    // B-2026-08-04-18: scoped exactly as in `reassign_kills` — a rebind
    // only disconnects the C->U path when it re-initializes what C took.
    // `Define` is a whole-binding `let`, so its empty place always covers.
    let is_rebind = |u: &UseSite| {
        matches!(u.kind, UseKind::Reassign | UseKind::Define)
            && place_rebind_covers(&u.place, consumed)
    };
    // A rebind in C's own block, after C, kills the value on exit.
    let cb_kills = uses
        .iter()
        .any(|(rb, ri, r)| is_rebind(r) && *rb == cb && *ri > ci);
    if cb_kills {
        return true;
    }
    // A rebind in U's own block, before U, kills the value before the read.
    let ub_kills = uses
        .iter()
        .any(|(rb, ri, r)| is_rebind(r) && *rb == ub && *ri < ui);
    if ub_kills {
        return true;
    }
    // Any OTHER block that rebinds the binding kills every path threading it.
    let forbidden: FxHashSet<BlockId> = uses
        .iter()
        .filter(|(rb, _, r)| is_rebind(r) && *rb != cb && *rb != ub)
        .map(|(rb, _, _)| *rb)
        .collect();
    // Nothing rebinds the value between C and U → the pure-dominance
    // predicate already had the final say; never kill here. (Guards the
    // ClosureCapture / ContainerStore RC shapes, whose C and U are not in
    // a forward C→U CFG relation at all — a reachability answer there is
    // meaningless, not a kill.)
    if forbidden.is_empty() {
        return false;
    }
    // The kill is only meaningful when reassigns are what disconnect an
    // otherwise-connected path: U must be forward-reachable from C in the
    // FULL CFG, yet unreachable once the reassigning blocks are removed.
    // If U is not forward-reachable from C even with every block present
    // (mutually-exclusive branches — the genuine two-arm RC shape), the
    // reassigns are irrelevant and we must not suppress.
    // A container-store sink is a dead end by construction, so the value it
    // took is followed from the call's continuation instead: within one loop
    // iteration a use BEFORE the store is reached only through the next
    // iteration's `let`, which kills it (B-2026-10-15-20).
    let start = match cfg.sink_continuations.get(&cb) {
        Some(&k) => vec![k],
        None => cfg.block(cb).successors.clone(),
    };
    let reach = |blocked: &FxHashSet<BlockId>| -> bool {
        let mut seen: FxHashSet<BlockId> = FxHashSet::default();
        let mut stack: Vec<BlockId> = start.clone();
        while let Some(n) = stack.pop() {
            if n == ub {
                return true;
            }
            if blocked.contains(&n) || !seen.insert(n) {
                continue;
            }
            stack.extend(cfg.block(n).successors.iter().copied());
        }
        false
    };
    let empty = FxHashSet::default();
    // reachable-in-full ∧ ¬reachable-without-reassigns ⇒ every C→U path
    // threads a reassign ⇒ the consumed value is dead before U.
    reach(&empty) && !reach(&forbidden)
}

/// Forward CFG reachability: is `to` reachable from `from` by following
/// successor edges (excluding the trivial `from == to`, which the caller's
/// dominance filter has already ruled out)?
///
/// Back-edges are ordinary successors here, so a loop body is reachable from
/// itself — which is exactly what [`first_witness`]'s check needs: two
/// `if`/`else` arms inside a loop CAN both run (in different iterations) and
/// must keep triggering RC, while the same two arms outside a loop cannot. It
/// is also what keeps a consume INSIDE a loop firing against a use earlier in
/// the same body, which the next iteration reaches.
/// Whether `to` is reachable from `from` along a path that does not pass
/// through a block of `kills` (one that rebinds the value).
fn reaches_avoiding(cfg: &Cfg, from: BlockId, to: BlockId, kills: &FxHashSet<BlockId>) -> bool {
    let mut seen: FxHashSet<BlockId> = FxHashSet::default();
    let mut stack: Vec<BlockId> = cfg.block(from).successors.clone();
    while let Some(n) = stack.pop() {
        if n == to {
            return true;
        }
        if kills.contains(&n) || !seen.insert(n) {
            continue;
        }
        stack.extend(cfg.block(n).successors.iter().copied());
    }
    false
}

fn cfg_reaches(cfg: &Cfg, from: BlockId, to: BlockId) -> bool {
    let mut seen: FxHashSet<BlockId> = FxHashSet::default();
    let mut stack: Vec<BlockId> = cfg.block(from).successors.clone();
    while let Some(n) = stack.pop() {
        if n == to {
            return true;
        }
        if !seen.insert(n) {
            continue;
        }
        stack.extend(cfg.block(n).successors.iter().copied());
    }
    false
}

/// Find the first (C, U) pair for `binding` that satisfies the RC
/// predicate, scanning consume sites in source order and the partner U
/// in source order too. Returns `None` if no such pair exists.
/// v2 core §9.3: an escaping or task closure moves a capture in once, at
/// its creation, so a read of it in the body (`c`, a consume only for that
/// reason) does not move it from a later use `u` in the same body
/// (B-2026-10-25-14).
fn in_capture_scope(c: &UseSite, u: &UseSite) -> bool {
    c.capture_scope
        .is_some_and(|k| k.0 <= u.span.offset && u.span.offset < k.0 + k.1)
}

/// B-2026-11-03-6: the `let`-bound closure whose body holds the witness's
/// use, when that closure is used again after the consume. The pair is
/// then a move of a place a live closure borrows (core semantics §5.6,
/// §9.1), not a move carried around a loop: the closure's body only looks
/// like an earlier use because it is written before the move.
pub(crate) fn live_closure_over_consume(
    cfg: &Cfg,
    dom: &DominatorTree,
    w: &RcWitness,
) -> Option<String> {
    let f = cfg
        .closure_body_owner
        .get(&w.other_block)
        .and_then(|k| cfg.let_closures.get(k))?;
    let cb = w.consume_block;
    let ci = cfg
        .block(cb)
        .uses
        .iter()
        .position(|u| u.kind == UseKind::Consume && u.span.offset == w.consume_span.offset)?;
    cfg.blocks.iter().enumerate().find_map(|(b, block)| {
        if cfg.closure_body_blocks.contains(&b) {
            return None;
        }
        block
            .uses
            .iter()
            .enumerate()
            .any(|(i, u)| {
                u.binding == *f && u.kind != UseKind::Define && precedes(cb, ci, b, i, dom)
            })
            .then(|| f.clone())
    })
}

/// B-2026-11-20-7: the witness's use is in the body of a closure that no
/// `let` names (`keep(|| s.len())`), made before the consume and not again
/// after it. The pair is a move of a place that closure borrows, which is
/// what the error names; the body only looks like an earlier use because
/// it is written before the move. A consume that reaches the closure's
/// creation again is a loop's, and keeps that wording.
pub(crate) fn unnamed_closure_over_consume(cfg: &Cfg, w: &RcWitness) -> bool {
    let Some(key) = cfg.closure_body_owner.get(&w.other_block) else {
        return false;
    };
    if cfg.let_closures.contains_key(key) {
        return false;
    }
    let Some(&made) = cfg.closure_creations.get(key) else {
        return false;
    };
    made != w.consume_block && !cfg_reaches(cfg, w.consume_block, made)
}

/// B-2026-10-29-37: whether the body of the `let`-bound closure holding
/// block `ub` runs only before the consume at `(cb, ci)`: the closure
/// binding is never moved (a moved closure can be called from wherever it
/// went) and no use of it, a call included, is reachable from the consume
/// or sits in another closure's body.
fn let_closure_runs_before(cfg: &Cfg, cb: BlockId, ci: usize, ub: BlockId) -> bool {
    let Some(f) = cfg
        .closure_body_owner
        .get(&ub)
        .and_then(|k| cfg.let_closures.get(k))
    else {
        return false;
    };
    for (b, block) in cfg.blocks.iter().enumerate() {
        for (i, u) in block.uses.iter().enumerate() {
            if u.binding != *f || u.kind == UseKind::Define {
                continue;
            }
            let after = if b == cb {
                i > ci || cfg_reaches(cfg, cb, cb)
            } else {
                cfg_reaches(cfg, cb, b)
            };
            if u.kind == UseKind::Consume || after || cfg.closure_body_blocks.contains(&b) {
                return false;
            }
        }
    }
    true
}

/// B-2026-10-29-43: whether the body of a closure handed to a method of a
/// statement's receiver chain, whose value holds no closure, runs only
/// before the consume at `(cb, ci)`: every call of it is over when the
/// statement ends, so the consume must lie outside the statement and the
/// statement must not be reachable from it.
fn statement_closure_runs_before(cfg: &Cfg, cb: BlockId, c: &UseSite, ub: BlockId) -> bool {
    let Some(k) = cfg.closure_body_owner.get(&ub) else {
        return false;
    };
    let (Some(&(off, len)), Some(&made)) =
        (cfg.statement_closures.get(k), cfg.closure_creations.get(k))
    else {
        return false;
    };
    let inside = off <= c.span.offset && c.span.offset < off + len;
    !inside && made != cb && !cfg_reaches(cfg, cb, made)
}

/// Core semantics §9.3 (B-2026-11-15-95): a closure whose body consumes a
/// captured binding moves it in when the closure is made, so every site of
/// the binding in that body acts at the creation, on the closure's own
/// value. Returns `(creation block, creation offset)` for such a site.
fn move_capture_point(
    uses: &[(BlockId, usize, &UseSite)],
    cfg: &Cfg,
    b: BlockId,
    site: &UseSite,
) -> Option<(BlockId, usize)> {
    let owner = site
        .capture_scope
        .or_else(|| cfg.closure_body_owner.get(&b).copied())?;
    let moves_in = uses.iter().any(|(xb, _, x)| {
        x.kind == UseKind::Consume
            && (x.capture_scope == Some(owner) || cfg.closure_body_owner.get(xb) == Some(&owner))
    });
    let at = *cfg.closure_creations.get(&owner)?;
    (moves_in && !cfg.closure_body_blocks.contains(&at)).then_some((at, owner.0))
}

/// Whether a (C, U) pair, one side of which sits in the body of a closure
/// that moved the binding in, is no re-use once that side is put at the
/// closure's creation: the creation comes before C and C cannot reach it
/// again, or a rebind of the whole binding outside every closure lies
/// between C and the creation (`let c = || eat(a); a = D {..}; eat(a)`).
fn move_capture_pair_clears(
    uses: &[(BlockId, usize, &UseSite)],
    cfg: &Cfg,
    dom: &DominatorTree,
    (cb, c): (BlockId, &UseSite),
    (ub, u): (BlockId, &UseSite),
) -> bool {
    let at = |b: BlockId, x: &UseSite| -> Option<(BlockId, usize, bool)> {
        if let Some((m, off)) = move_capture_point(uses, cfg, b, x) {
            return Some((m, off, true));
        }
        (!cfg.closure_body_blocks.contains(&b)).then_some((b, x.span.offset, false))
    };
    let (Some((mc, oc, c_in)), Some((mu, ou, u_in))) = (at(cb, c), at(ub, u)) else {
        return false;
    };
    if !c_in && !u_in {
        return false;
    }
    let before = |ab: BlockId, ao: usize, bb: BlockId, bo: usize| {
        if ab == bb {
            ao < bo && !cfg_reaches(cfg, ab, ab)
        } else {
            dom.dominates(ab, bb) && !cfg_reaches(cfg, bb, ab)
        }
    };
    // U acts at a creation that precedes C and that C cannot reach again.
    if u_in && !c_in && before(mu, ou, mc, oc) {
        return true;
    }
    // A rebind between the two, in that order.
    uses.iter().any(|(rb, _, r)| {
        r.kind == UseKind::Reassign
            && place_rebind_covers(&r.place, &c.place)
            && !cfg.closure_body_blocks.contains(rb)
            && before(mc, oc, *rb, r.span.offset)
            && before(*rb, r.span.offset, mu, ou)
    })
}

fn first_witness(
    binding: &str,
    uses: &[(BlockId, usize, &UseSite)],
    cfg: &Cfg,
    dom: &DominatorTree,
) -> Option<RcWitness> {
    // B-2026-10-14-8: a binding declared INSIDE a closure body (every site
    // of it, its `Define` included, sits in closure-body blocks) is made
    // afresh by each invocation, so the CFG edges within the body do model
    // whether one of its sites can run after another. The closure gates
    // below exist for a CAPTURED binding, whose body runs at an invocation
    // the edges do not show; a closure-local takes the directional check
    // like any other local.
    let closure_local = uses.iter().any(|(_, _, u)| u.kind == UseKind::Define)
        && uses
            .iter()
            .all(|(b, _, _)| cfg.closure_body_blocks.contains(b));
    let outside_closures = |b: &BlockId| closure_local || !cfg.closure_body_blocks.contains(b);
    for (i, (cb, ci, c)) in uses.iter().enumerate() {
        if c.kind != UseKind::Consume {
            continue;
        }
        let mut capture_fallback: Option<RcWitness> = None;
        for (j, (ub, ui, u)) in uses.iter().enumerate() {
            if i == j {
                continue;
            }
            // Reassign / Define markers are rebind signals — never the
            // U partner (a `let`/assign introduction is not a use).
            // B-2026-08-04-18: skip it only when the rebind actually
            // re-initializes what C took. A projection reassign that does
            // NOT cover the consume (`let a = t; t.0 = e;` — writing into
            // an aggregate that owns nothing) is still a real use of
            // moved-from memory and must stay reportable.
            if matches!(u.kind, UseKind::Reassign | UseKind::Define)
                && place_rebind_covers(&u.place, &c.place)
            {
                continue;
            }
            // B-2026-07-02-25: partial moves of provably-disjoint sub-
            // places (`b.left` vs `b.right`, `t.0` vs `t.1`) don't touch
            // each other, so they are not an RC pair. Whole-value uses
            // carry the empty place, which overlaps everything.
            if place_paths_disjoint(&c.place, &u.place) {
                continue;
            }
            if in_capture_scope(c, u) {
                continue;
            }
            if dom.dominates(*cb, *ub) || dom.dominates(*ub, *cb) {
                continue;
            }
            if reassign_kills(uses, *cb, *ci, *ub, *ui, dom, &c.place) {
                continue;
            }
            // Reachability-precise kill: suppress when every C→U path
            // threads a reassign (the loop-carried `buf` shape pure
            // dominance misses — B-2026-07-10-4).
            if reassign_kills_by_reachability(uses, cfg, *cb, *ci, *ub, *ui, &c.place) {
                continue;
            }
            // B-2026-07-11-9: the terminal-`return` consume shape — e.g. the
            // loop-branch accumulator `while … { if … { return out } … } out`,
            // whose two mutually-exclusive returns of `out` (the early one and
            // the tail) pair as (C, U). The consume C sits in a block that
            // TERMINATES the function (its only successor is the synthetic CFG
            // exit — a `return <value>`), so there is no C → U path: control
            // leaves the function on that path, and U runs only when C did not.
            // With no reuse-after-consume, RC is spurious.
            //
            // Excluded — a use U inside a CLOSURE BODY (`closure_body_blocks`):
            // the body executes at the closure's unknown future invocation, so a
            // captured value consumed in the terminating outer scope IS a genuine
            // trigger-2 RC (the closure may run after the consume). Gated to
            // `Direct`; ClosureCapture / ContainerStore escapes keep firing.
            if c.consume_origin == ConsumeOrigin::Direct {
                let succ = &cfg.block(*cb).successors;
                let c_terminates = !succ.is_empty() && succ.iter().all(|s| *s == cfg.exit);
                if c_terminates && !cfg.closure_body_blocks.contains(ub) {
                    continue;
                }
            }
            // B-2026-07-31-28 — MUTUAL EXCLUSION. Dominance-incomparability is
            // a NECESSARY condition for the RC shape, not a sufficient one: two
            // blocks can be incomparable because neither precedes the other on
            // any path, i.e. they are on mutually exclusive branches. `if b {
            // takes(l) } else { takes(l) }` consumes `l` exactly once on every
            // path and needs no RC, but each arm is the other's dominance-
            // incomparable partner, so the bare predicate fired and inserted a
            // real retain/release — plus a perf lint telling the author to
            // restructure already-correct code (restructuring does not clear it;
            // `#[allow(rc_fallback)]` was the only escape).
            //
            // The check is DIRECTIONAL, which is what also settles this entry's
            // second, undiagnosed instance. RC fallback for trigger 1 means
            // "re-use AFTER consume", so what matters is whether U can execute
            // after C — not whether the two blocks are dominance-incomparable.
            // If U is not forward-reachable from C, no execution runs U after C
            // and the RC is spurious, whether that is because the two sites are
            // mutually exclusive (the `if`/`else` shape above) or because U
            // always runs BEFORE C and only looks incomparable because a loop
            // header sits between them:
            //
            //     while i < 64 { inner.push(..) }   // U — every iteration
            //     let d = sha256(inner);            // C — once, after the loop
            //
            // The loop body does not dominate the post-loop consume (the CFG
            // admits zero iterations), so dominance called them incomparable and
            // fired — reporting an "other use" that PRECEDES the consume in
            // source order, which is what made that report so hard to read.
            //
            // The reverse direction is deliberately NOT part of the suppression:
            // if C is reachable from U that is fine, but if U is reachable from
            // C the pair is a genuine re-use after consume and must fire.
            //
            // This SUBSUMES the terminal-`return` case above (a block whose only
            // successor is exit reaches nothing), which is left in place rather
            // than folded in: it is separately gated and separately tested, and
            // this check is deliberately purely ADDITIVE — it only ever
            // suppresses, never re-fires something that was suppressed.
            //
            // What it must NOT suppress, and does not:
            //   * the real trigger-1 shape, `if b { takes(l) } … use(l)` after
            //     the join — U is reachable from C, so the pair survives;
            //   * the same two arms INSIDE A LOOP — the back-edge makes each arm
            //     reachable from the other, so iteration 1's consume really can
            //     precede iteration 2's use and RC is genuine;
            //   * a sequential double consume — dominance-comparable, filtered
            //     out above and reported as use-after-move, not RC.
            //
            // Gated to `Direct` and to non-closure blocks for the same reason
            // the terminal-`return` case is: a closure body runs at its
            // invocation, which CFG edges do not model, so reachability carries
            // no information about whether the two sites can both execute.
            if c.consume_origin == ConsumeOrigin::Direct
                && outside_closures(cb)
                && outside_closures(ub)
                && !cfg_reaches(cfg, *cb, *ub)
            {
                continue;
            }
            if !closure_local && move_capture_pair_clears(uses, cfg, dom, (*cb, c), (*ub, u)) {
                continue;
            }
            // B-2026-11-04-34: a closure that takes a captured value moves it
            // in when the closure is made (core semantics §9.3, §9.6), and a
            // use in another closure's body happens no earlier than that
            // closure is made. When the two closures are made on mutually
            // exclusive paths (one `if` arm each, no loop around them), no
            // run makes both, so nothing uses the value after the move.
            // The same holds for a plain move on one path and a closure that
            // reads the value made on another (`match k { "a" => find(|s|
            // s.name == opt), _ => Mailer { from: opt } }`, B-2026-11-07-4): a
            // closure that borrows its capture dies with the frame, so it can
            // run after the move only if it is made on a path through it.
            if !closure_local
                && (c.capture_scope.is_some()
                    || cfg.closure_body_blocks.contains(cb)
                    || cfg.closure_body_blocks.contains(ub))
            {
                let made = |site: &UseSite, b: BlockId| -> Option<BlockId> {
                    let owner = site
                        .capture_scope
                        .or_else(|| cfg.closure_body_owner.get(&b).copied());
                    // A closure made inside another closure's body is made
                    // when that one runs, which the edges do not show.
                    let at = match owner {
                        Some(k) => cfg.closure_creations.get(&k).copied()?,
                        None => b,
                    };
                    (!cfg.closure_body_blocks.contains(&at)).then_some(at)
                };
                // A path through a fresh `let` of the binding (the next turn
                // of a loop whose body declares it) reaches a new value.
                let kills: FxHashSet<BlockId> = uses
                    .iter()
                    .filter(|(b, _, x)| {
                        matches!(x.kind, UseKind::Define | UseKind::Reassign)
                            && place_rebind_covers(&x.place, &c.place)
                            && !cfg.closure_body_blocks.contains(b)
                    })
                    .map(|(b, _, _)| *b)
                    .collect();
                if let (Some(mc), Some(mu)) = (made(c, *cb), made(u, *ub)) {
                    if mc != mu
                        && !reaches_avoiding(cfg, mc, mu, &kills)
                        && !reaches_avoiding(cfg, mu, mc, &kills)
                    {
                        continue;
                    }
                }
            }
            // B-2026-10-29-37: a read in the body of `let f = |..| ..` runs at
            // a call of `f`, so it follows the consume only if `f` is used
            // after it (or moved, and called from wherever it went).
            if c.consume_origin == ConsumeOrigin::Direct
                && !cfg.closure_body_blocks.contains(cb)
                && cfg.closure_body_blocks.contains(ub)
                && let_closure_runs_before(cfg, *cb, *ci, *ub)
            {
                continue;
            }
            // B-2026-10-29-43: a read in the body of a closure an adaptor
            // chain consumes within its statement runs before that
            // statement ends.
            if c.consume_origin == ConsumeOrigin::Direct
                && !cfg.closure_body_blocks.contains(cb)
                && cfg.closure_body_blocks.contains(ub)
                && statement_closure_runs_before(cfg, *cb, c, *ub)
            {
                continue;
            }
            // B-2026-09-24-15 — the same MUTUAL EXCLUSION for a CONTAINER-STORE
            // consume, asked from the block the sink hangs off. The sink block
            // is a dead end by construction (`cfg.rs`, round 12.12), so the
            // question "can U run after C" is whether U is reachable from the
            // call site, i.e. from the sink's predecessor. A later use in the
            // same arm, a second store after the first, and the same call in a
            // loop are all reachable from there and keep firing. Two arms that
            // each hand the binding to a `mut ref self` method
            // (`match t { 0 => self.a(doc), _ => self.b(doc) }`) are not, and
            // were RC-boxed anyway -- and the box's scope-exit `Option` cleanup
            // reads the box-pointer slot as the `Option` itself, so the
            // payload of any callee that COPIES its argument leaked, 29 B per
            // call on main (`fn look(mut ref self, doc: Option[String])`).
            if c.consume_origin == ConsumeOrigin::ContainerStore
                && !cfg.closure_body_blocks.contains(cb)
                && !cfg.closure_body_blocks.contains(ub)
            {
                let preds = cfg.predecessors(*cb);
                if !preds.is_empty()
                    && preds
                        .iter()
                        .all(|p| *p != *ub && !cfg_reaches(cfg, *p, *ub))
                {
                    continue;
                }
            }
            let witness = RcWitness {
                binding: binding.to_string(),
                consume_span: c.span,
                other_use_span: u.span,
                consume_block: *cb,
                other_block: *ub,
                consume_origin: c.consume_origin,
            };
            // B-2026-11-17-150: of a capture's partners, the one named is a
            // use that can run after the capture when there is one, not the
            // first in source order (a table's init loop before the loop that
            // captures and then writes it). Which pair fires is unchanged.
            // Asked from where the closure is made: its body's blocks are
            // not ordered against the code around it.
            // A closure made in another's body is made when that one is,
            // outermost first.
            let mut made_at = c
                .capture_scope
                .and_then(|k| cfg.closure_creations.get(&k).copied())
                .unwrap_or(*cb);
            for _ in 0..16 {
                match cfg
                    .closure_body_owner
                    .get(&made_at)
                    .and_then(|k| cfg.closure_creations.get(k))
                {
                    Some(&outer) if outer != made_at => made_at = outer,
                    _ => break,
                }
            }
            if c.consume_origin == ConsumeOrigin::ClosureCapture && !cfg_reaches(cfg, made_at, *ub)
            {
                capture_fallback.get_or_insert(witness);
                continue;
            }
            return Some(witness);
        }
        if let Some(w) = capture_fallback.take() {
            return Some(w);
        }
    }
    None
}

// ── Whole-program driver ──────────────────────────────────────────
//
// Round 12.10: end-to-end pipeline runner. For every function in
// `program` (including impl methods), build the use classification,
// then the classification-aware CFG, then the dominator tree, then
// evaluate `rc_candidates`. Returns one `RcWitness` per (function,
// binding) pair that satisfies the formal RC predicate.
//
// Function keys mirror `OwnershipChecker::check_function`: free
// functions are keyed by bare name (`"my_fn"`); impl methods are
// keyed by `"Type.method"`. This shape is what the parity tests
// against `OwnershipCheckResult::rc_values` consume directly.
//
// Status: this driver does NOT yet replace the live RC routing in
// `src/ownership.rs`. Triggers 1 / 2 / 3 are now all detected
// structurally (rounds 12.10 / 12.11 / 12.12) — the legacy linear
// forward state machine remains authoritative for live diagnostics
// pending in-place integration. See `tests/rc_predicate_parity.rs`
// for the per-trigger parity matrix.

/// Run the predicate pipeline over `function_body` with the given
/// `param_types`, producing the `(Cfg, DominatorTree, witnesses)`
/// triple. Exposed for tests that want the intermediate artifacts.
///
/// The returned witness map merges three sources: the formal RC
/// predicate (`rc_candidates`), the loop-of-consume rule (round
/// 12.22 — `loop_of_consume_candidates`), and per-binding mutual
/// exclusivity with the direct-UAM predicate (`direct_uam_candidates`).
/// Formal RC wins on collisions; loop-of-consume only fires on
/// bindings the formal predicates leave silent. The merge ensures a
/// downstream consumer (`OwnershipChecker::populate_predicate_outputs`)
/// gets one canonical RC list per function, with UAM emitted
/// independently and never colliding with RC on the same binding.
pub fn run_predicate_for_function(
    program: &Program,
    tc: &TypeCheckResult,
    f: &Function,
) -> (Cfg, DominatorTree, HashMap<String, RcWitness>) {
    let prelude = ClassifierPrelude::new(program, tc);
    run_predicate_for_function_with(&prelude, tc, f)
}

/// Collect the binding names of every parameter of `f` (patterns
/// flattened). Seeds the CFG builder's shadow-detection visibility set
/// so a body-level `let` re-binding a parameter gets a fresh binding
/// identity (B-2026-07-02-32).
fn param_binding_names(f: &Function) -> Vec<String> {
    f.params
        .iter()
        .flat_map(|p| p.pattern.binding_names())
        .collect()
}

/// As [`run_predicate_for_function`] but against a pre-built
/// [`ClassifierPrelude`]. Whole-program drivers build the prelude once
/// and call this per function so the classifier's whole-program tables
/// are not recollected for every body.
pub fn run_predicate_for_function_with(
    prelude: &ClassifierPrelude,
    tc: &TypeCheckResult,
    f: &Function,
) -> (Cfg, DominatorTree, HashMap<String, RcWitness>) {
    let (cfg, dom, witnesses, _) = run_predicate_classified(prelude, tc, f);
    (cfg, dom, witnesses)
}

/// As [`run_predicate_for_function_with`], also returning the body's
/// classification, for a caller that would otherwise classify the
/// same body again (the ownership walk does, B-2026-12-04-75).
pub fn run_predicate_classified(
    prelude: &ClassifierPrelude,
    tc: &TypeCheckResult,
    f: &Function,
) -> (
    Cfg,
    DominatorTree,
    HashMap<String, RcWitness>,
    crate::cfg::Classification,
) {
    let param_types = param_types_for_function(f, tc);
    let classification = classify_function_body_with(prelude, tc, &f.body, param_types);
    let param_names = param_binding_names(f);
    let cfg = build_cfg_with_classification(&f.body, &classification, &param_names);
    let dom = compute_dominators(&cfg);
    // One shared sites build for all three candidate passes.
    let (mut witnesses, uam_keys, loop_witnesses) = {
        let sites = collect_use_sites(&cfg);
        let witnesses = rc_candidates_from_sites(&sites, &cfg, &dom);
        let uam_keys: FxHashSet<String> = direct_uam_candidates_from_sites(&sites, &cfg, &dom)
            .into_keys()
            .collect();
        let loop_witnesses = loop_of_consume_candidates_from_sites(&sites, &cfg, &dom);
        (witnesses, uam_keys, loop_witnesses)
    };
    for (binding, w) in loop_witnesses {
        if witnesses.contains_key(&binding) || uam_keys.contains(&binding) {
            continue;
        }
        witnesses.insert(binding, w);
    }
    (cfg, dom, witnesses, classification)
}

/// Whole-program driver: run the predicate pipeline for every
/// function and every impl method, returning `function_key →
/// binding_name → witness`. Functions with no qualifying binding are
/// absent from the outer map (matching the shape of
/// `OwnershipCheckResult::rc_values`).
pub fn predicate_rc_candidates_for_program(
    program: &Program,
    tc: &TypeCheckResult,
) -> HashMap<String, HashMap<String, RcWitness>> {
    let prelude = ClassifierPrelude::new(program, tc);
    let mut out: HashMap<String, HashMap<String, RcWitness>> = HashMap::new();
    for item in &program.items {
        match item {
            Item::Function(f) => {
                let (_, _, witnesses) = run_predicate_for_function_with(&prelude, tc, f);
                if !witnesses.is_empty() {
                    out.insert(f.name.clone(), witnesses);
                }
            }
            Item::ImplBlock(impl_block) => {
                let Some(target_name) = impl_target_head(impl_block) else {
                    continue;
                };
                for impl_item in &impl_block.items {
                    if let ImplItem::Method(method) = impl_item {
                        let (_, _, witnesses) =
                            run_predicate_for_function_with(&prelude, tc, method);
                        if !witnesses.is_empty() {
                            out.insert(format!("{target_name}.{}", method.name), witnesses);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn impl_target_head(impl_block: &ImplBlock) -> Option<String> {
    if let crate::ast::TypeKind::Path(path) = &impl_block.target_type.kind {
        path.segments.last().cloned()
    } else {
        None
    }
}

// ── Direct use-after-move predicate (round 12.15) ─────────────────
//
// Companion to `rc_candidates`. Detects the *error* case the formal
// RC predicate explicitly excludes: a Consume site C that
// strictly precedes another use U of the same binding on every path
// — the use is unreachable without first consuming. The formal
// predicate filters this shape out (dom(C, U) holds), so the linear
// forward state machine has been authoritative for it. With this
// predicate the in-place ownership.rs integration round can route
// both RC fallback recording and use-after-move detection through
// the same (CFG, dominator) artifact.
//
// Predicate (per binding): ∃C, U with U ≠ C, kind(C) = Consume, and
// either
//   • block(C) == block(U) and C precedes U in source order within
//     that block's `uses` vector, OR
//   • block(C) ≠ block(U) and dom(block(C), block(U)).
//
// The dom(U, C) shape is *not* a UAM error (read-then-consume is the
// fine sequential case); the formal RC predicate excludes both
// dominance directions, so the residue is exactly direct-error UAM.

/// Witness pair for a binding that satisfies the direct UAM
/// predicate. Same shape as `RcWitness` minus the flavor tag — UAM
/// errors are always direct (no closure / container layering).
#[derive(Debug, Clone)]
pub struct UamWitness {
    pub binding: String,
    pub consume_span: Span,
    pub other_use_span: Span,
    pub consume_block: BlockId,
    pub other_block: BlockId,
}

/// Evaluate the direct UAM predicate over every binding in the CFG.
/// Returns one witness per binding satisfying the predicate (the
/// first such pair encountered in source order). Bindings with no
/// Consume sites — or whose Consumes are all dominance-incomparable
/// (RC fallback shape) or read-then-consumed (sequentially fine) —
/// are absent from the map.
pub fn direct_uam_candidates(cfg: &Cfg, dom: &DominatorTree) -> HashMap<String, UamWitness> {
    direct_uam_candidates_from_sites(&collect_use_sites(cfg), cfg, dom)
}

pub(crate) fn direct_uam_candidates_from_sites(
    sites: &UseSitesByBinding<'_>,
    cfg: &Cfg,
    dom: &DominatorTree,
) -> HashMap<String, UamWitness> {
    let mut witnesses = HashMap::new();
    for (binding, uses) in sites {
        if let Some(w) = first_uam_witness(binding, uses, cfg, dom) {
            witnesses.insert(binding.to_string(), w);
        }
    }
    witnesses
}

/// First (C, U) pair where C is a Consume that strictly precedes U
/// (same-block source order or cross-block dominance) AND no
/// reassignment of the binding rebinds it between C and U.
fn first_uam_witness(
    binding: &str,
    uses: &[(BlockId, usize, &UseSite)],
    cfg: &Cfg,
    dom: &DominatorTree,
) -> Option<UamWitness> {
    uam_witnesses_for_binding(binding, uses, cfg, dom, true)
        .into_iter()
        .next()
}

/// Every (C, U) witness for one binding — or just the first, when
/// `first_only`. Shared body of [`first_uam_witness`] (the diagnostic,
/// which reports one witness per binding) and
/// [`direct_uam_all_consume_sites`] (the defensive-copy planner, which
/// must see every reused consume). One function so the two consumers can
/// never drift on the filter set — the drift IS B-2026-08-16-7.
fn uam_witnesses_for_binding(
    binding: &str,
    uses: &[(BlockId, usize, &UseSite)],
    cfg: &Cfg,
    dom: &DominatorTree,
    first_only: bool,
) -> Vec<UamWitness> {
    let mut out = Vec::new();
    for (i, (cb, ci, c)) in uses.iter().enumerate() {
        if c.kind != UseKind::Consume {
            continue;
        }
        for (j, (ub, ui, u)) in uses.iter().enumerate() {
            if i == j {
                continue;
            }
            // Reassign / Define markers are rebind signals — never the U
            // partner (a `let`/assign introduction is not a use, so it
            // must not be reported as a "used again" UAM site).
            // B-2026-08-04-18: skip it only when the rebind actually
            // re-initializes what C took. A projection reassign that does
            // NOT cover the consume (`let a = t; t.0 = e;` — writing into
            // an aggregate that owns nothing) is still a real use of
            // moved-from memory and must stay reportable.
            if matches!(u.kind, UseKind::Reassign | UseKind::Define)
                && place_rebind_covers(&u.place, &c.place)
            {
                continue;
            }
            // B-2026-07-02-25: provably-disjoint sub-place partial moves
            // (`b.left` then `b.right`) are not a use-after-move — they
            // touch different sub-places. A whole-value use (empty place)
            // after a partial move still pairs (empty overlaps everything).
            if place_paths_disjoint(&c.place, &u.place) {
                continue;
            }
            if in_capture_scope(c, u) {
                continue;
            }
            if !precedes(*cb, *ci, *ub, *ui, dom) {
                continue;
            }
            if reassign_kills(uses, *cb, *ci, *ub, *ui, dom, &c.place) {
                continue;
            }
            // A rebind on every path from C to U, none of which dominates
            // U on its own: `let t = s; if k > 0 { s = a } else { s = b };
            // s` is initialized again at the join (core semantics §3.4,
            // B-2026-11-02-34). The same block is `reassign_kills`'s.
            if cb != ub && reassign_kills_by_reachability(uses, cfg, *cb, *ci, *ub, *ui, &c.place) {
                continue;
            }
            out.push(UamWitness {
                binding: binding.to_string(),
                consume_span: c.span,
                other_use_span: u.span,
                consume_block: *cb,
                other_block: *ub,
            });
            break; // one witness per consume site C — the next C, not the next U
        }
        if first_only && !out.is_empty() {
            return out;
        }
    }
    out
}

/// The consume span of EVERY (C, U) witness in the function — every move
/// whose source is read again afterwards, not merely the first per
/// binding.
///
/// B-2026-08-16-7 — this distinction is load-bearing for the
/// `UseAfterMove` defensive copy, and conflating it was the bug. The
/// DIAGNOSTIC dedups to one witness per binding (the first in source
/// order), which is right for a human reading warnings. The copy
/// planner inherited that dedup by harvesting the diagnostics, so a
/// binding moved twice with reuse after each (`let cur = e.doc; …
/// apply(mut e.doc, ..); let after = e.doc; render(e.doc)`) got a copy
/// at the FIRST move only; the second move ran the source-zeroing
/// suppression with no copy, and the reuse after it read a zeroed Vec —
/// length intact, contents gone, on both compiled backends.
pub fn direct_uam_all_consume_sites(cfg: &Cfg, dom: &DominatorTree) -> Vec<crate::token::Span> {
    direct_uam_all_consume_sites_from_sites(&collect_use_sites(cfg), cfg, dom)
}

/// Every (C, U) witness in the function, one per reused consume site.
/// The strict commands report all of them, so `karac fix` clones every
/// reused move in one pass instead of one per binding per pass.
pub(crate) fn direct_uam_all_witnesses_from_sites(
    sites: &UseSitesByBinding<'_>,
    cfg: &Cfg,
    dom: &DominatorTree,
) -> Vec<(String, UamWitness)> {
    let mut out = Vec::new();
    for (binding, uses) in sites {
        for w in uam_witnesses_for_binding(binding, uses, cfg, dom, false) {
            out.push((binding.to_string(), w));
        }
    }
    out
}

pub(crate) fn direct_uam_all_consume_sites_from_sites(
    sites: &UseSitesByBinding<'_>,
    cfg: &Cfg,
    dom: &DominatorTree,
) -> Vec<crate::token::Span> {
    let mut spans = Vec::new();
    for (binding, uses) in sites {
        for w in uam_witnesses_for_binding(binding, uses, cfg, dom, false) {
            spans.push(w.consume_span);
        }
    }
    spans
}

// ── Loop-of-consume rule (round 12.22) ────────────────────────────
//
// The formal RC predicate fires only when two distinct use sites C
// and U are dominance-incomparable. A *single* Consume of a binding
// inside a loop body has no second use site in source order — the
// formal predicate cannot fire. But the back-edge re-enters the
// same Consume on the next iteration, and a value moved on
// iteration N is moved when iteration N+1 reaches the same site.
// Trigger-1-style detection for this pattern needs a separate rule
// that pairs the in-loop Consume with the implicit "next iteration
// of the same site" partner.
//
// Predicate: ∃C such that
//   • kind(C) = Consume, AND
//   • ∃ natural loop L with block(C) ∈ L AND no Reassign of C's
//     binding sits in L's blocks — i.e. the inner back-edge re-
//     enters C's site without the binding having been rebound.
//
// The reassign-suppression handles `let mut x; while c { let _ = x;
// x = next(); }` (the common consuming-iterator shape — clean code
// that rebinds before the back-edge fires) without flagging it.
// Per-loop precision (matched to the consume's containing natural
// loop, not the union of every loop in the function) ensures a
// rebind in a sibling or non-containing loop does not spuriously
// suppress the rule: sibling loops do not close the consume's
// back-edge, so the loop-of-consume condition still holds there.
//
// The witness has `consume_span == other_use_span` (both point at
// the in-loop Consume site). `consume_origin` carries the
// classifier's flavor tag, so
// `OwnershipChecker::populate_predicate_outputs` produces a
// flavor-correct `RcEntry`.

/// Compute each natural loop's body block set. A back edge is
/// `(b → v)` where `v` dominates `b`; the natural loop with header
/// `v` and back-edge source `b` is `{v}` plus every block that
/// reaches `b` along predecessor edges without crossing `v`. One
/// entry per back-edge; nested loops appear as separate entries
/// (the inner loop's set is a subset of its enclosing loop's set).
fn natural_loops(cfg: &Cfg, dom: &DominatorTree) -> Vec<(BlockId, FxHashSet<BlockId>)> {
    let mut loops: Vec<(BlockId, FxHashSet<BlockId>)> = Vec::new();
    for b in 0..cfg.num_blocks() {
        for &v in &cfg.block(b).successors {
            if !dom.dominates(v, b) {
                continue;
            }
            // Back edge `b → v`. Walk predecessors backwards from
            // `b`, accumulating the natural loop's body blocks.
            // Never traverse past `v`: when popping `v` itself
            // (only possible when `b == v`, the self-loop case),
            // do not walk its predecessors — they sit outside the
            // loop and would be wrongly absorbed.
            let mut visited: FxHashSet<BlockId> = FxHashSet::default();
            visited.insert(v);
            visited.insert(b);
            let mut stack = vec![b];
            while let Some(n) = stack.pop() {
                if n == v {
                    continue;
                }
                for p in cfg.predecessors(n) {
                    if visited.insert(p) {
                        stack.push(p);
                    }
                }
            }
            loops.push((v, visited));
        }
    }
    loops
}

/// v2 core §3.3: can control get from just after the use at `(cb, ci)` back
/// to `header` without passing a rebind of `binding` that covers `place`?
fn reaches_header_unrebound(
    cfg: &Cfg,
    nloop: &FxHashSet<BlockId>,
    header: BlockId,
    (cb, ci): (BlockId, usize),
    place: &PlacePath,
) -> bool {
    let binding = &cfg.block(cb).uses[ci].binding;
    let rebinds = |u: &UseSite| {
        &u.binding == binding
            && matches!(u.kind, UseKind::Reassign | UseKind::Define)
            && place_rebind_covers(&u.place, place)
    };
    if cfg.block(cb).uses[ci + 1..].iter().any(rebinds) {
        return false;
    }
    successors_reach_header_unrebound(cfg, nloop, header, cb, binding, place)
}

/// Whether a path from `from`'s successors reaches the loop `header` with
/// no rebind of `binding`'s `place` on the way.
fn successors_reach_header_unrebound(
    cfg: &Cfg,
    nloop: &FxHashSet<BlockId>,
    header: BlockId,
    from: BlockId,
    binding: &str,
    place: &PlacePath,
) -> bool {
    let rebinds = |u: &UseSite| {
        u.binding == binding
            && matches!(u.kind, UseKind::Reassign | UseKind::Define)
            && place_rebind_covers(&u.place, place)
    };
    let mut seen: FxHashSet<BlockId> = FxHashSet::default();
    let mut stack: Vec<BlockId> = cfg.block(from).successors.clone();
    while let Some(b) = stack.pop() {
        if b == header {
            return true;
        }
        if !nloop.contains(&b) || !seen.insert(b) {
            continue;
        }
        if cfg.block(b).uses.iter().any(rebinds) {
            continue;
        }
        stack.extend(cfg.block(b).successors.iter().copied());
    }
    false
}

/// Find each binding's first in-loop Consume site that fires the
/// loop-of-consume rule. Returns one witness per binding with
/// `consume_span == other_use_span` (both point at the in-loop
/// Consume). A Consume qualifies iff at least one natural loop
/// contains it AND that loop has no Reassign of the same binding
/// — sibling-loop and non-containing-loop rebinds do not suppress.
pub fn loop_of_consume_candidates(cfg: &Cfg, dom: &DominatorTree) -> HashMap<String, RcWitness> {
    loop_of_consume_candidates_from_sites(&collect_use_sites(cfg), cfg, dom)
}

pub(crate) fn loop_of_consume_candidates_from_sites(
    sites: &UseSitesByBinding<'_>,
    cfg: &Cfg,
    dom: &DominatorTree,
) -> HashMap<String, RcWitness> {
    let loops = natural_loops(cfg, dom);
    if loops.is_empty() {
        return HashMap::new();
    }

    let mut witnesses = HashMap::new();
    for (binding, uses) in sites {
        for (cb, _ci, c) in uses.iter() {
            if c.kind != UseKind::Consume {
                continue;
            }
            // A read an escaping or task closure's capture makes a consume
            // moves nothing on its own: the capture moved in at the
            // closure's creation, outside every loop its body holds
            // (B-2026-10-25-14). A loop around the creation moves it in
            // again each iteration (B-2026-10-26-11).
            let creation = match c.capture_scope {
                Some(k) => match cfg.closure_creations.get(&k) {
                    Some(b) if crate::ownership::core_rules() => Some(*b),
                    _ => continue,
                },
                None => None,
            };
            // Per-loop precision: the Consume fires loop-of-consume
            // iff at least one natural loop contains its block AND
            // that same loop has no Reassign of the binding. A
            // rebind in a sibling loop (or in an enclosing loop
            // outside the inner body) does not close the inner
            // back-edge — it leaves the Consume re-entering its
            // already-moved value on the next iteration.
            // A container-store consume sits in a dead-end sink block hung
            // off the call (`cfg.rs`, round 12.12), outside every loop; the
            // call site is the sink's predecessor, which the loop holds.
            let call_site = match cfg.predecessors(*cb).as_slice() {
                _ if creation.is_some() => creation,
                [p] if c.consume_origin == ConsumeOrigin::ContainerStore => Some(*p),
                _ => None,
            };
            let fires = loops.iter().any(|(header, nloop)| {
                if let Some(p) = call_site {
                    if !nloop.contains(&p) {
                        return false;
                    }
                    if crate::ownership::core_rules() {
                        let local = uses
                            .iter()
                            .any(|(rb, _, u)| u.kind == UseKind::Define && nloop.contains(rb));
                        return !local
                            && successors_reach_header_unrebound(
                                cfg, nloop, *header, p, binding, &c.place,
                            );
                    }
                    return false;
                }
                if !nloop.contains(cb) {
                    return false;
                }
                // v2 core §3.3: the move is an error unless EVERY path back
                // to the loop head initializes the place again; a rebind
                // earlier in the body does not count. A loop-local `let`
                // still declares the place inside the loop.
                if crate::ownership::core_rules() {
                    let local = uses
                        .iter()
                        .any(|(rb, _, u)| u.kind == UseKind::Define && nloop.contains(rb));
                    return !local
                        && reaches_header_unrebound(cfg, nloop, *header, (*cb, *_ci), &c.place);
                }
                // A rebind of the binding INSIDE the same natural loop
                // suppresses the rule: either a `name = …` reassignment
                // (`Reassign`) or a loop-local `let name = …` binding
                // (`Define`, B-2026-06-12-6 cluster 2). Both give the
                // consume a fresh value each iteration, so it is not a
                // next-iteration use-after-move. A `Define` OUTSIDE the
                // loop (`let v = make(); loop { consume(v) }`) is not in
                // `nloop`, so the rule still fires there — the genuine RC
                // case is preserved.
                let has_rebind = uses.iter().any(|(rb, _, u)| {
                    matches!(u.kind, UseKind::Reassign | UseKind::Define)
                        // B-2026-08-04-18: a `t.0 = e` in the loop gives
                        // only `t.0` a fresh value each iteration.
                        && place_rebind_covers(&u.place, &c.place)
                        && nloop.contains(rb)
                });
                !has_rebind
            });
            if !fires {
                continue;
            }
            witnesses.insert(
                binding.to_string(),
                RcWitness {
                    binding: binding.to_string(),
                    consume_span: c.span,
                    other_use_span: c.span,
                    consume_block: *cb,
                    other_block: *cb,
                    consume_origin: c.consume_origin,
                },
            );
            break;
        }
    }
    witnesses
}

/// Whole-program direct-UAM driver. Mirrors
/// `predicate_rc_candidates_for_program` shape for consistency with
/// the parity-test scaffolding.
pub fn predicate_uam_candidates_for_program(
    program: &Program,
    tc: &TypeCheckResult,
) -> HashMap<String, HashMap<String, UamWitness>> {
    let prelude = ClassifierPrelude::new(program, tc);
    let mut out: HashMap<String, HashMap<String, UamWitness>> = HashMap::new();
    for item in &program.items {
        match item {
            Item::Function(f) => {
                let param_types = param_types_for_function(f, tc);
                let classification =
                    classify_function_body_with(&prelude, tc, &f.body, param_types);
                let param_names = param_binding_names(f);
                let cfg = build_cfg_with_classification(&f.body, &classification, &param_names);
                let dom = compute_dominators(&cfg);
                let witnesses = direct_uam_candidates(&cfg, &dom);
                if !witnesses.is_empty() {
                    out.insert(f.name.clone(), witnesses);
                }
            }
            Item::ImplBlock(impl_block) => {
                let Some(target_name) = impl_target_head(impl_block) else {
                    continue;
                };
                for impl_item in &impl_block.items {
                    if let ImplItem::Method(method) = impl_item {
                        let param_types = param_types_for_function(method, tc);
                        let classification =
                            classify_function_body_with(&prelude, tc, &method.body, param_types);
                        let param_names = param_binding_names(method);
                        let cfg = build_cfg_with_classification(
                            &method.body,
                            &classification,
                            &param_names,
                        );
                        let dom = compute_dominators(&cfg);
                        let witnesses = direct_uam_candidates(&cfg, &dom);
                        if !witnesses.is_empty() {
                            out.insert(format!("{target_name}.{}", method.name), witnesses);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cfg::{build_cfg, Cfg, UseKind};
    use crate::dominator::compute_dominators;
    use crate::{parse, resolve};

    /// Build a CFG from the body of `fn main` in `src`.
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

    /// Mark every use of `binding` whose source line matches `line` as
    /// `UseKind::Consume`. The CFG builder emits everything as Read by
    /// default (the classifier that uses TypeCheckResult is a separate
    /// pass, staged for a later round); these tests inject Consume
    /// classifications by hand to exercise the predicate alone.
    fn mark_consume_at_line(cfg: &mut Cfg, binding: &str, line: usize) {
        let mut hit = false;
        for block in &mut cfg.blocks {
            for u in &mut block.uses {
                if u.binding == binding && u.span.line == line {
                    u.kind = UseKind::Consume;
                    hit = true;
                }
            }
        }
        assert!(
            hit,
            "no use of {binding:?} found at line {line} — test setup bug"
        );
    }

    // ── Trigger-1 shape: consume in one branch, read in another ────

    #[test]
    fn two_branch_consume_then_outer_use_satisfies_predicate() {
        // Line 3: `if c { consume(x); }`  — consume.
        // Line 4: `let _ = x;`            — outer read after merge.
        // The two arms are siblings, neither dominating the other; the
        // outer read is in the merge block, dominated by entry but not
        // by the consume's branch-arm. Predicate fires.
        let src = "fn main() {\n\
                       let c = true; let x = 5;\n\
                       if c { let _a = x; }\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        // The `let _a = x;` on line 3 is the consume in this synthesis.
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = rc_candidates(&cfg, &dom);
        assert!(
            cands.contains_key("x"),
            "expected 'x' to satisfy the RC predicate; got {:?}",
            cands.keys().collect::<Vec<_>>()
        );
        let w = &cands["x"];
        assert_eq!(w.consume_span.line, 3);
        assert_eq!(w.other_use_span.line, 4);
    }

    #[test]
    fn match_arm_consume_with_outer_read_satisfies_predicate() {
        let src = "fn main() {\n\
                       let n = 1; let x = 2;\n\
                       match n { 0 => { let _a = x; }, _ => {} }\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = rc_candidates(&cfg, &dom);
        assert!(cands.contains_key("x"));
    }

    // ── Linear shapes: predicate must NOT fire ─────────────────────

    #[test]
    fn linear_sequential_consume_does_not_satisfy_predicate() {
        // `let x = ...; consume(x); use(x);` — both uses on the same
        // straight-line path; the consume's block dominates the read's
        // block (or they share a block). Predicate must not fire.
        let src = "fn main() {\n\
                       let x = 5;\n\
                       let _a = x;\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = rc_candidates(&cfg, &dom);
        assert!(
            !cands.contains_key("x"),
            "linear sequential consume must not produce a witness; got {:?}",
            cands.get("x")
        );
    }

    #[test]
    fn reads_only_no_consume_no_witness() {
        // No Consume site at all → predicate trivially false.
        let src = "fn main() {\n\
                       let c = true; let x = 5;\n\
                       if c { let _a = x; } else { let _b = x; }\n\
                       let _c = x;\n\
                   }";
        let cfg = cfg_of(src);
        let dom = compute_dominators(&cfg);
        let cands = rc_candidates(&cfg, &dom);
        assert!(
            cands.is_empty(),
            "no Consume sites → no witnesses; got {cands:?}"
        );
    }

    #[test]
    fn single_use_only_no_witness() {
        // One Consume site, no other use → no partner U exists.
        let src = "fn main() {\n\
                       let x = 5;\n\
                       let _a = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = rc_candidates(&cfg, &dom);
        assert!(!cands.contains_key("x"));
    }

    #[test]
    fn two_consumes_in_same_block_no_witness() {
        // Two Consumes in the same straight-line block: the block
        // dominates itself, so dom(C, U) holds for the trailing one.
        // Predicate fails (real-life: this is a use-after-move error,
        // handled by a separate rule).
        let src = "fn main() {\n\
                       let x = 5;\n\
                       let _a = x;\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        mark_consume_at_line(&mut cfg, "x", 4);
        let dom = compute_dominators(&cfg);
        let cands = rc_candidates(&cfg, &dom);
        assert!(!cands.contains_key("x"));
    }

    // ── Multi-binding mix ──────────────────────────────────────────

    #[test]
    fn multi_binding_only_rc_ones_appear() {
        // `x` satisfies the predicate (consume in arm + outer read);
        // `y` is read-only on both branches → no witness.
        let src = "fn main() {\n\
                       let c = true; let x = 1; let y = 2;\n\
                       if c { let _a = x; let _ay = y; }\n\
                       else { let _by = y; }\n\
                       let _bx = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = rc_candidates(&cfg, &dom);
        assert!(cands.contains_key("x"), "x should be RC");
        assert!(!cands.contains_key("y"), "y is read-only — no RC");
    }

    // ── Loop body single-Consume — predicate alone does not fire ──

    #[test]
    fn loop_body_single_consume_no_witness_from_predicate() {
        // `while cond { consume(x); }` — the body is a single block
        // with one Consume of `x`. There's no second use site U for
        // the formal predicate to pair against. The existing pass
        // catches this via a separate "consume in loop body of an
        // outer-scope binding" rule, not via the dom-tree predicate.
        let src = "fn main() {\n\
                       let mut i = 0; let x = 5;\n\
                       while i < 3 { let _a = x; i = i + 1; }\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = rc_candidates(&cfg, &dom);
        assert!(
            !cands.contains_key("x"),
            "single Consume in loop body: predicate alone produces no witness (separate rule handles it)"
        );
    }

    #[test]
    fn loop_body_consume_with_pre_loop_read_satisfies_predicate() {
        // `let _ = x; while cond { consume(x); }` — pre-loop read in
        // entry, Consume in loop body. The body is reached only when
        // the loop runs ≥ once; entry is always reached. Entry
        // dominates body (loop header reachable only through entry),
        // but body does NOT dominate entry. dom(C,U)? body→entry: no.
        // dom(U,C)? entry→body: yes. So predicate fails for this pair.
        // This shape is correct: the read happened before the consume,
        // sequentially, so it isn't RC fallback.
        let src = "fn main() {\n\
                       let mut i = 0; let x = 5;\n\
                       let _pre = x;\n\
                       while i < 3 { let _a = x; i = i + 1; }\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 4);
        let dom = compute_dominators(&cfg);
        let cands = rc_candidates(&cfg, &dom);
        assert!(
            !cands.contains_key("x"),
            "pre-loop read + in-loop consume is sequential consume — predicate must not fire"
        );
    }

    #[test]
    fn loop_body_consume_with_post_loop_read_satisfies_predicate() {
        // `while cond { consume(x); }; let _ = x;` — the consume runs
        // only when the loop executes; the post-loop read always runs.
        // Neither dominates the other (you can reach post-loop without
        // executing the body). Predicate fires.
        let src = "fn main() {\n\
                       let mut i = 0; let x = 5;\n\
                       while i < 3 { let _a = x; i = i + 1; }\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = rc_candidates(&cfg, &dom);
        assert!(
            cands.contains_key("x"),
            "post-loop read after in-loop consume should fire predicate; got {:?}",
            cands.keys().collect::<Vec<_>>()
        );
    }

    // ── Witness selection: first consume × first partner ──────────

    #[test]
    fn witness_picks_first_consume_in_source_order() {
        // Two consumes both qualify; the first one (lower block id /
        // earlier source position) should be picked.
        let src = "fn main() {\n\
                       let c = true; let x = 5;\n\
                       if c { let _a = x; } else { let _b = x; }\n\
                       let _c = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        // Mark both arm-uses as Consume.
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = rc_candidates(&cfg, &dom);
        let w = cands.get("x").expect("expected witness for x");
        // Both Consumes are on line 3; the partner U is line 4 (post-merge read).
        assert_eq!(w.consume_span.line, 3);
        assert_eq!(w.other_use_span.line, 4);
    }

    // ── Round 12.14: witness consume_origin propagation ────────────

    #[test]
    fn synthesized_consume_witness_has_direct_origin() {
        // The synthetic-CFG tests in this module mark sites as Consume
        // by hand on a CFG built without classification — every UseSite
        // therefore carries `ConsumeOrigin::Direct`. Witnesses produced
        // by `rc_candidates` must surface that origin verbatim.
        let src = "fn main() {\n\
                       let c = true; let x = 5;\n\
                       if c { let _a = x; }\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let w = rc_candidates(&cfg, &dom)
            .remove("x")
            .expect("expected witness for x");
        assert_eq!(w.consume_origin, ConsumeOrigin::Direct);
    }

    // ── Round 12.15: direct use-after-move predicate ───────────────

    #[test]
    fn uam_same_block_consume_then_use_fires() {
        // `let x = 5; consume(x); use(x);` — both uses in the entry
        // block, in source order. Direct UAM.
        let src = "fn main() {\n\
                       let x = 5;\n\
                       let _a = x;\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = direct_uam_candidates(&cfg, &dom);
        let w = cands.get("x").expect("expected UAM witness for x");
        assert_eq!(w.consume_span.line, 3);
        assert_eq!(w.other_use_span.line, 4);
    }

    #[test]
    fn uam_two_consumes_same_block_first_dominates_second() {
        // Two Consumes in the same block; the first strictly precedes
        // the second in source order — the FIRST is the consume in
        // the witness, the SECOND is the partner use.
        let src = "fn main() {\n\
                       let x = 5;\n\
                       let _a = x;\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        mark_consume_at_line(&mut cfg, "x", 4);
        let dom = compute_dominators(&cfg);
        let cands = direct_uam_candidates(&cfg, &dom);
        let w = cands.get("x").expect("expected UAM witness for x");
        assert_eq!(w.consume_span.line, 3);
        assert_eq!(w.other_use_span.line, 4);
    }

    #[test]
    fn uam_cross_block_strict_dominance_fires() {
        // Pre-loop consume + in-loop use: entry block dominates loop
        // body, so the consume on line 3 strictly dominates the use
        // on line 4 — Direct UAM.
        let src = "fn main() {\n\
                       let mut i = 0; let x = 5;\n\
                       let _pre = x;\n\
                       while i < 3 { let _a = x; i = i + 1; }\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = direct_uam_candidates(&cfg, &dom);
        assert!(
            cands.contains_key("x"),
            "pre-loop consume + in-loop use must fire UAM; got {:?}",
            cands.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn uam_branch_divergent_consume_does_not_fire() {
        // Trigger-1 RC fallback shape: consume in one arm, read after
        // merge. Neither dominates the other → not Direct UAM (this
        // is the RC predicate's domain).
        let src = "fn main() {\n\
                       let c = true; let x = 5;\n\
                       if c { let _a = x; }\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = direct_uam_candidates(&cfg, &dom);
        assert!(
            !cands.contains_key("x"),
            "branch-divergent shape is RC fallback, not UAM; got {:?}",
            cands.get("x")
        );
    }

    #[test]
    fn uam_read_then_consume_does_not_fire() {
        // `let _ = x; consume(x);` — read precedes consume; the
        // consume is the LAST use, no partner U after it. UAM
        // predicate must not fire.
        let src = "fn main() {\n\
                       let x = 5;\n\
                       let _a = x;\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 4);
        let dom = compute_dominators(&cfg);
        let cands = direct_uam_candidates(&cfg, &dom);
        assert!(
            !cands.contains_key("x"),
            "read-then-consume is sequentially fine — no UAM; got {:?}",
            cands.get("x")
        );
    }

    #[test]
    fn uam_no_consume_no_witness() {
        // Reads only — UAM trivially false.
        let src = "fn main() {\n\
                       let c = true; let x = 5;\n\
                       if c { let _a = x; } else { let _b = x; }\n\
                       let _c = x;\n\
                   }";
        let cfg = cfg_of(src);
        let dom = compute_dominators(&cfg);
        let cands = direct_uam_candidates(&cfg, &dom);
        assert!(cands.is_empty());
    }

    #[test]
    fn uam_single_consume_no_other_use_no_witness() {
        // One Consume, nothing else — no partner U.
        let src = "fn main() {\n\
                       let x = 5;\n\
                       let _a = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = direct_uam_candidates(&cfg, &dom);
        assert!(!cands.contains_key("x"));
    }

    #[test]
    fn uam_post_loop_use_after_in_loop_consume_does_not_fire() {
        // `while c { consume(x); }; let _ = x;` — in-loop consume
        // does NOT dominate the post-loop use (the loop body may
        // execute zero times). RC predicate handles this shape; UAM
        // predicate must not fire.
        let src = "fn main() {\n\
                       let mut i = 0; let x = 5;\n\
                       while i < 3 { let _a = x; i = i + 1; }\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = direct_uam_candidates(&cfg, &dom);
        assert!(
            !cands.contains_key("x"),
            "post-loop use after in-loop consume is RC fallback, not UAM"
        );
    }

    // ── Round 12.19: reassignment-resets-state kill behavior ────────

    /// Mark every use of `binding` whose source line matches `line` as
    /// `UseKind::Reassign`. Pairs with `mark_consume_at_line` so kill
    /// scenarios can be exercised on a synthesized CFG without going
    /// through the real classifier.
    fn mark_reassign_at_line(cfg: &mut Cfg, binding: &str, line: usize) {
        let mut hit = false;
        for block in &mut cfg.blocks {
            for u in &mut block.uses {
                if u.binding == binding && u.span.line == line {
                    u.kind = UseKind::Reassign;
                    hit = true;
                }
            }
        }
        assert!(
            hit,
            "no use of {binding:?} found at line {line} — test setup bug"
        );
    }

    #[test]
    fn uam_same_block_reassign_between_kills_consume() {
        // The documented `test_reassignment_resets_state` shape:
        //   let mut x; consume(x); x = ...; consume(x);
        // C at line 3, R at line 4, U at line 5 — all in the same
        // straight-line block. The Reassign R sits between C and U, so
        // C does not reach U; UAM predicate must not fire.
        let src = "fn main() {\n\
                       let mut x = 1;\n\
                       let _a = x;\n\
                       x = 2;\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        mark_reassign_at_line(&mut cfg, "x", 4);
        mark_consume_at_line(&mut cfg, "x", 5);
        let dom = compute_dominators(&cfg);
        let cands = direct_uam_candidates(&cfg, &dom);
        assert!(
            !cands.contains_key("x"),
            "same-block reassign between consumes must kill UAM; got {:?}",
            cands.get("x")
        );
    }

    #[test]
    fn uam_same_block_no_reassign_still_fires() {
        // Regression sentinel: identical shape minus the reassign — UAM
        // must fire so we know the kill check is doing real work and
        // not silently disabling everything.
        let src = "fn main() {\n\
                       let x = 1;\n\
                       let _a = x;\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        mark_consume_at_line(&mut cfg, "x", 4);
        let dom = compute_dominators(&cfg);
        let cands = direct_uam_candidates(&cfg, &dom);
        assert!(
            cands.contains_key("x"),
            "two consumes back-to-back with no reassign IS UAM"
        );
    }

    #[test]
    fn uam_reassign_in_else_branch_does_not_kill() {
        // `if c { x = ...; } use(x);` after an earlier consume — the
        // reassign is on the then-branch only; on the else path, x is
        // still moved when used. Reassign does NOT dominate the use.
        // Kill check must NOT trigger here.
        let src = "fn main() {\n\
                       let mut c = true;\n\
                       let mut x = 1;\n\
                       let _a = x;\n\
                       if c { x = 2; }\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 4);
        mark_reassign_at_line(&mut cfg, "x", 5);
        let dom = compute_dominators(&cfg);
        let cands = direct_uam_candidates(&cfg, &dom);
        // `x` on line 6 is dominance-comparable with line 4 (post-if
        // dominates… actually line-4 dominates line-6 directly). Kill
        // check evaluates `dom(bC, bR) ∧ dom(bR, bU)` — bR is the
        // then-block and dom(bR=then-block, bU=after-if) is FALSE
        // because the else branch reaches bU without bR. So kill does
        // NOT apply, UAM fires.
        assert!(
            cands.contains_key("x"),
            "branch-only reassign must not kill the cross-branch UAM; got {:?}",
            cands.get("x")
        );
    }

    #[test]
    fn uam_cross_block_reassign_dominates_kills() {
        // Linear control flow with a reassign in a dominated position.
        // Round 12.19's CFG lowering keeps `consume(x); x = ...;
        // consume(x);` in a single block, so the kill is same-block —
        // synthesize a multi-block shape via `if c { /*nop*/ };` to
        // exercise the cross-block leg of the precedence relation.
        // After the `if`, the after-if block dominates the trailing use,
        // and the reassign placed there dominates the use. With no
        // branching strictly between C and U beyond the no-op `if`,
        // the reassign on the after-if join line kills C.
        let src = "fn main() {\n\
                       let mut c = true;\n\
                       let mut x = 1;\n\
                       let _a = x;\n\
                       if c { let _z = 0; }\n\
                       x = 2;\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 4);
        mark_reassign_at_line(&mut cfg, "x", 6);
        mark_consume_at_line(&mut cfg, "x", 7);
        let dom = compute_dominators(&cfg);
        let cands = direct_uam_candidates(&cfg, &dom);
        assert!(
            !cands.contains_key("x"),
            "cross-block reassign that dominates the second consume kills UAM; got {:?}",
            cands.get("x")
        );
    }

    #[test]
    fn same_branch_reassign_after_consume_kills_rc_witness() {
        // Branch-divergent shape whose then-branch reassigns `x` AFTER
        // consuming it: `if c { let _a = x; x = 2; } let _b = x;`. The
        // pure-dominance `reassign_kills` is vacuous here (C in the then-
        // branch and U after the merge are dominance-incomparable, so no
        // R can `precedes(C, R) ∧ precedes(R, U)`), which used to leave a
        // spurious RC witness. But on EVERY execution `_b` reads a
        // reassigned-or-untouched `x`, never the consumed value: on the
        // taken path the `x = 2` between C and U rebinds it, on the
        // skipped path C never ran. The reachability-precise kill
        // (`reassign_kills_by_reachability`) removes the reassigning block
        // and finds U no longer reachable from C, so no RC is required —
        // the consumed value is dead before U. (B-2026-07-10-4.)
        let src = "fn main() {\n\
                       let mut c = true;\n\
                       let mut x = 1;\n\
                       if c {\n\
                           let _a = x;\n\
                           x = 2;\n\
                       }\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 5);
        mark_reassign_at_line(&mut cfg, "x", 6);
        let dom = compute_dominators(&cfg);
        let cands = rc_candidates(&cfg, &dom);
        assert!(
            !cands.contains_key("x"),
            "a reassign after the consume that every C→U path threads must \
             kill the RC witness; got {:?}",
            cands.get("x")
        );
    }

    #[test]
    fn branch_divergent_consume_without_reassign_still_fires_rc() {
        // The companion to the kill test: the SAME branch-divergent shape
        // WITHOUT the post-consume reassign keeps its RC witness. With no
        // reassigning block to remove, U stays reachable from C, so the
        // reachability kill never bites and the genuine RC condition (the
        // consumed value can reach the outer use) still holds.
        let src = "fn main() {\n\
                       let mut c = true;\n\
                       let x = 1;\n\
                       if c {\n\
                           let _a = x;\n\
                       }\n\
                       let _b = x;\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 5);
        let dom = compute_dominators(&cfg);
        let cands = rc_candidates(&cfg, &dom);
        assert!(
            cands.contains_key("x"),
            "branch-divergent consume with no intervening reassign stays an \
             RC witness; got {:?}",
            cands.keys().collect::<Vec<_>>()
        );
    }

    // ── Round 12.22: loop-of-consume rule ────────────────────────────

    #[test]
    fn loop_of_consume_fires_for_in_loop_consume() {
        // Single Consume of an outer-scope binding inside a loop body.
        // The formal RC predicate cannot fire (only one use site in
        // source), but the back-edge re-enters the same site on every
        // iteration. Loop-of-consume rule supplies the witness.
        let src = "fn main() {\n\
                       let x = 5;\n\
                       let mut i = 0;\n\
                       while i < 3 { let _a = x; i = i + 1; }\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 4);
        let dom = compute_dominators(&cfg);
        let cands = loop_of_consume_candidates(&cfg, &dom);
        assert!(
            cands.contains_key("x"),
            "in-loop consume of outer-scope binding must fire loop-of-consume; got {:?}",
            cands.keys().collect::<Vec<_>>()
        );
        let w = &cands["x"];
        // Witness fields point at the same in-loop consume site —
        // there is no second source-level use to pair against.
        assert_eq!(w.consume_span.line, 4);
        assert_eq!(w.other_use_span.line, 4);
        assert_eq!(w.consume_block, w.other_block);
    }

    #[test]
    fn loop_of_consume_does_not_fire_outside_loops() {
        // Sanity: a Consume outside any loop produces no
        // loop-of-consume witness, even when other in-loop activity
        // exists in the function. Pins that the rule's gating on
        // `block(C) ∈ loop_blocks` is doing real work.
        let src = "fn main() {\n\
                       let x = 5;\n\
                       let _a = x;\n\
                       let mut i = 0;\n\
                       while i < 3 { i = i + 1; }\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = loop_of_consume_candidates(&cfg, &dom);
        assert!(
            !cands.contains_key("x"),
            "consume outside loop must not fire loop-of-consume; got {:?}",
            cands.get("x")
        );
    }

    #[test]
    fn loop_of_consume_suppressed_for_match_arm_binding_in_loop() {
        // B-2026-07-22-13: a match-arm payload binding consumed once inside a
        // loop is freshly re-bound by the pattern each iteration, so it must
        // NOT fire loop-of-consume. The CFG builder now records a `Define`
        // for the arm binding (like `let`), which the rule's rebind check
        // reads. The arm binding is alpha-renamed (`g@armN`), so locate it
        // dynamically and mark its consume.
        let src = "fn maybe(i: i64) -> Option[String] {\n\
                       if i > 0 { Some(\"x\".to_string()) } else { None }\n\
                   }\n\
                   fn take(s: String) -> i64 { s.len() as i64 }\n\
                   fn main() {\n\
                       let mut i = 0;\n\
                       while i < 3 {\n\
                           match maybe(i) { Some(g) => { take(g); } None => {} }\n\
                           i = i + 1;\n\
                       }\n\
                   }";
        let mut cfg = cfg_of(src);
        // Find the renamed arm binding (starts with `g`) and mark its
        // non-Define use (the `take(g)` consume) as Consume.
        let renamed: String = cfg
            .blocks
            .iter()
            .flat_map(|b| b.uses.iter())
            .find(|u| u.binding.starts_with('g') && u.kind != UseKind::Define)
            .map(|u| u.binding.clone())
            .expect("arm binding `g` use not found — test setup bug");
        for block in &mut cfg.blocks {
            for u in &mut block.uses {
                if u.binding == renamed && u.kind != UseKind::Define {
                    u.kind = UseKind::Consume;
                }
            }
        }
        let dom = compute_dominators(&cfg);
        let cands = loop_of_consume_candidates(&cfg, &dom);
        assert!(
            !cands.contains_key(&renamed),
            "a match-arm binding freshly bound each iteration must not fire \
             loop-of-consume; got {:?}",
            cands.get(&renamed)
        );
    }

    #[test]
    fn loop_of_consume_suppressed_by_in_loop_reassign() {
        // `while c { consume(x); x = next(); }` — the rebind closes
        // the loop-of-consume gap. v1 coarse rule suppresses on any
        // in-loop reassign, regardless of position relative to the
        // consume; pins the suppression catches the common rebind
        // shape.
        let src = "fn main() {\n\
                       let mut x = 5;\n\
                       let mut i = 0;\n\
                       while i < 3 { let _a = x; x = i; i = i + 1; }\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 4);
        mark_reassign_at_line(&mut cfg, "x", 4);
        let dom = compute_dominators(&cfg);
        let cands = loop_of_consume_candidates(&cfg, &dom);
        assert!(
            !cands.contains_key("x"),
            "in-loop reassign must suppress loop-of-consume; got {:?}",
            cands.get("x")
        );
    }

    #[test]
    fn loop_of_consume_fires_for_sibling_loop_reassign() {
        // Per-loop precision: consume in loop L1, reassign in
        // sibling loop L2 (sequential, not nested) — the reassign
        // does NOT close L1's back-edge, so the rule must fire.
        // Under the prior coarse rule, any in-loop reassign of the
        // binding suppressed the rule for the whole function.
        let src = "fn main() {\n\
                       let mut x = 5;\n\
                       let mut i = 0;\n\
                       while i < 3 { let _a = x; i = i + 1; }\n\
                       while i < 6 { x = i; i = i + 1; }\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 4);
        mark_reassign_at_line(&mut cfg, "x", 5);
        let dom = compute_dominators(&cfg);
        let cands = loop_of_consume_candidates(&cfg, &dom);
        assert!(
            cands.contains_key("x"),
            "sibling-loop reassign must not suppress consume in a different loop; got {:?}",
            cands.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn loop_of_consume_fires_when_reassign_is_outside_inner_loop() {
        // Per-loop precision: nested loops where the consume sits
        // in the inner body and the reassign sits in the outer
        // body before the inner header. The inner loop's natural
        // blocks do not contain the reassign, so the inner back-
        // edge re-enters the consume on an already-moved value —
        // rule must fire. (The outer loop's natural blocks do
        // contain the rebind, so the outer scope alone would
        // suppress; the inner-scope firing is what the precision
        // improvement surfaces.)
        let src = "fn main() {\n\
                       let mut x = 5;\n\
                       let mut i = 0;\n\
                       while i < 3 {\n\
                           x = i;\n\
                           while i < 5 { let _a = x; i = i + 1; }\n\
                       }\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 6);
        mark_reassign_at_line(&mut cfg, "x", 5);
        let dom = compute_dominators(&cfg);
        let cands = loop_of_consume_candidates(&cfg, &dom);
        assert!(
            cands.contains_key("x"),
            "inner-loop consume must fire when only the enclosing-loop body rebinds; got {:?}",
            cands.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn loop_of_consume_fires_for_for_loop_body() {
        // `for` loops lower with the same back-edge shape as `while`
        // — make sure the rule fires on for-body consumes too.
        let src = "fn main() {\n\
                       let x = 5;\n\
                       for _i in 0..3 { let _a = x; }\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = loop_of_consume_candidates(&cfg, &dom);
        assert!(
            cands.contains_key("x"),
            "for-loop body consume must fire loop-of-consume; got {:?}",
            cands.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn loop_of_consume_fires_for_loop_keyword_body() {
        // `loop { ... if c { break; } }` — bare `loop` form with a
        // conditional break preserves a reachable back-edge from the
        // else-path of the break-`if` to the header. The consume on
        // line 3 sits in a block that lies on that back-edge cycle,
        // so the rule fires.
        let src = "fn main() {\n\
                       let mut c = true; let x = 5;\n\
                       loop { let _a = x; if c { break; } }\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = loop_of_consume_candidates(&cfg, &dom);
        assert!(
            cands.contains_key("x"),
            "loop body consume with reachable back-edge must fire loop-of-consume; got {:?}",
            cands.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn loop_of_consume_does_not_fire_for_one_shot_loop_with_unconditional_break() {
        // `loop { let _a = x; break; }` — the body runs exactly once;
        // the back-edge from the post-break sink to the header is
        // unreachable from entry. No "next iteration's same use"
        // semantically exists, so the rule must not fire.
        let src = "fn main() {\n\
                       let x = 5;\n\
                       loop { let _a = x; break; }\n\
                   }";
        let mut cfg = cfg_of(src);
        mark_consume_at_line(&mut cfg, "x", 3);
        let dom = compute_dominators(&cfg);
        let cands = loop_of_consume_candidates(&cfg, &dom);
        assert!(
            !cands.contains_key("x"),
            "one-shot loop (unconditional break) has no live back-edge — must not fire; got {:?}",
            cands.get("x")
        );
    }

    #[test]
    fn run_predicate_merges_loop_of_consume_with_formal_rc() {
        // End-to-end: `run_predicate_for_function` returns merged
        // witnesses. Verify via the program-level driver that a
        // function combining a formal-RC binding and a
        // loop-of-consume binding lists both. (Uses real
        // classifier — picks non-Copy types so consume sites are
        // emitted naturally.)
        let src = "struct Data { value: i64 }\n\
                   fn consume(d: Data) { }\n\
                   fn main() {\n\
                       let d = Data { value: 1 };\n\
                       let mut i = 0;\n\
                       while i < 3 { consume(d); i = i + 1; }\n\
                   }";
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
        let tc = crate::typecheck(&parsed.program, &resolved);
        let by_fn = predicate_rc_candidates_for_program(&parsed.program, &tc);
        let main = by_fn.get("main").expect("main should have an RC entry");
        assert!(
            main.contains_key("d"),
            "main.d must be flagged as loop-of-consume; got {:?}",
            main.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn defer_body_inner_local_does_not_fire_formal_rc() {
        // Round 12.41 lowers each defer body per-exit-site. Inner-
        // locals introduced inside the body are duplicated across
        // cleanup blocks (one per exit edge). Without per-cleanup-site
        // alpha-renaming in `cfg.rs`, those duplicates would pair as
        // dominance-incomparable Consume sites and spuriously fire
        // the formal RC predicate for an inner-local that has only
        // one live instance per cleanup-site emission. The renaming
        // gives each emission its own binding name so no pairing
        // occurs.
        let src = "struct Data { value: i64 }\n\
                   fn use_data(d: Data) {}\n\
                   fn main() {\n\
                       let x = 1;\n\
                       defer { let local = Data { value: 0 }; use_data(local); }\n\
                       if x > 0 { return; }\n\
                   }";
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
        let tc = crate::typecheck(&parsed.program, &resolved);
        let by_fn = predicate_rc_candidates_for_program(&parsed.program, &tc);
        if let Some(main) = by_fn.get("main") {
            assert!(
                !main.contains_key("local"),
                "defer-body inner-local `local` must not produce an RC witness; got {:?}",
                main.keys().collect::<Vec<_>>()
            );
            for k in main.keys() {
                assert!(
                    !k.starts_with("local@"),
                    "no mangled `local@cuN` may produce an RC witness; got {k:?}"
                );
            }
        }
    }

    #[test]
    fn loop_of_consume_yields_to_uam_on_same_binding() {
        // Pre-loop consume + in-loop consume → formal UAM fires for
        // `d`. The loop-of-consume rule must yield (UAM is a hard
        // error; firing RC alongside would be redundant noise).
        // Check via the merged `run_predicate_for_function` output.
        let src = "struct Data { value: i64 }\n\
                   fn consume(d: Data) { }\n\
                   fn main() {\n\
                       let d = Data { value: 1 };\n\
                       consume(d);\n\
                       while true { consume(d); }\n\
                   }";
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
        let tc = crate::typecheck(&parsed.program, &resolved);
        let main_fn = parsed
            .program
            .items
            .iter()
            .find_map(|i| match i {
                Item::Function(f) if f.name == "main" => Some(f),
                _ => None,
            })
            .expect("no main");
        let (_cfg, _dom, witnesses) = run_predicate_for_function(&parsed.program, &tc, main_fn);
        assert!(
            !witnesses.contains_key("d"),
            "RC must not fire when UAM has flagged the same binding; got {:?}",
            witnesses.keys().collect::<Vec<_>>()
        );
    }
}
