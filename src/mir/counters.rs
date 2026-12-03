//! Overflow checks a counting loop proves dead.
//!
//! Kāra traps on integer overflow, so `cnt = cnt + 1` checks. Inside a
//! guarded counting loop the check is what stops LLVM turning
//! `if bit { cnt = cnt + 1 }` into a branchless add: a checked add may
//! trap, so it cannot be speculated, and a data-dependent branch stays.
//! The legacy backend removes the same check for the same shape
//! (`codegen/accum_overflow.rs`, where the measurements are).
//!
//! The shape, on an elaborated body, for a loop with header `h`:
//!
//! - a guard block `G`, run once per trip and on every trip (it dominates
//!   every latch and sits in no loop nested in this one), whose switch
//!   leaves the loop when `i < bound` is false;
//! - `i` an integer local written twice in the whole body: `i = k` with
//!   `k >= 0` just before the loop, and `i = i + c` (checked, `c >= 1`)
//!   in a block that dominates every latch;
//! - `acc`, of `i`'s type, written twice: `acc = 0` just before the loop,
//!   and `acc = acc + 1` in a block `G` dominates, in no nested loop.
//!
//! "Just before" means on the chain of single-predecessor blocks that
//! ends at the loop's one entry edge, so every entry resets both.
//!
//! Then `i` is at least `k >= 0` and grows on every trip, and every trip
//! that reaches the increment passed `i < bound <= MAX`, so there are at
//! most `MAX` such trips and `acc <= MAX` throughout: the increment's
//! overflow branch is dead, and becomes a `goto` to its no-overflow side.
//! The guard may also be one arm of a short-circuit `and`
//! (`while i < n and k < m`), whose false side leaves through the
//! condition's flag (B-2026-12-02-262).
//!
//! Separately, any checked `i + 1` in a loop that every path through the
//! loop reaches having tested `i < b`, with nothing writing `i` since,
//! cannot pass `b <= MAX`, and its check goes; under `i <= b` it can only
//! at `b == MAX`, and its check narrows to that ([`own_steps`]). A step
//! above one keeps its check.

use super::syntax::*;
use super::ty::{TyInterner, TyKind};

/// Turns the dead overflow branches of `body`'s counting loops into gotos.
pub fn elide_counter_checks(body: &mut Body, tys: &TyInterner) {
    let n = body.blocks.len();
    if n == 0 {
        return;
    }
    let preds = predecessors(body);
    let idom = dominators(body, &preds);
    let loops = natural_loops(body, &preds, &idom);
    let writes = local_writes(body);
    let mut dead = Vec::new();
    for lp in &loops {
        dead.extend(counter_branches(
            body, tys, &preds, &idom, &loops, lp, &writes,
        ));
    }
    // A counter's own `+ 1` under a test of it (B-2026-12-02-262).
    let (own, guarded) = own_steps(body, tys, &loops);
    let guarded: Vec<_> = guarded
        .into_iter()
        .filter(|(cb, ..)| !dead.iter().chain(&own).any(|(d, _)| d == cb))
        .collect();
    dead.extend(own);
    for (bb, ok) in dead {
        body.blocks[bb].terminator.kind = TerminatorKind::Goto { target: ok };
    }
    guard_steps(body, tys, guarded);
}

/// The blocks of `body` whose switch tests a checked operation's overflow
/// flag, each with the target taken when it is set: codegen weighs those
/// edges as rare. An overflow that aborts is rare to LLVM already, as a
/// path to a `noreturn` call; one a body recovers from is not, and its
/// recovery's values then take registers on the path that never runs
/// (an auto-par wide sum's fold, B-2026-10-28-35).
pub fn overflow_tests(body: &Body) -> Vec<(usize, BasicBlock)> {
    let mut pairs = std::collections::HashSet::new();
    let mut flags = std::collections::HashSet::new();
    for block in &body.blocks {
        for s in &block.statements {
            let StatementKind::Assign(p, rv) = &s.kind else {
                continue;
            };
            if !p.projection.is_empty() {
                continue;
            }
            match rv {
                Rvalue::CheckedBinaryOp(..) => {
                    pairs.insert(p.local);
                }
                Rvalue::Use(Operand::Copy(q) | Operand::Move(q))
                    if pairs.contains(&q.local)
                        && matches!(q.projection.as_slice(), [ProjElem::Field(FieldIdx(1), _)]) =>
                {
                    flags.insert(p.local);
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    for (i, block) in body.blocks.iter().enumerate() {
        let TerminatorKind::SwitchInt {
            discr: Operand::Copy(d) | Operand::Move(d),
            targets,
        } = &block.terminator.kind
        else {
            continue;
        };
        let flag = match d.projection.as_slice() {
            [] => flags.contains(&d.local),
            [ProjElem::Field(FieldIdx(1), _)] => pairs.contains(&d.local),
            _ => false,
        };
        let set = match targets.values.as_slice() {
            [(0, _)] => targets.otherwise,
            [(1, bb)] => *bb,
            _ => continue,
        };
        if flag {
            out.push((i, set));
        }
    }
    out
}

/// The largest bound a loop hinted by [`unroll_full_latches`] may count
/// to, and the most statements its blocks may hold: the legacy backend's
/// gates for the same hint (`codegen/control_flow_bce.rs`,
/// `UNROLL_FULL_MAX_BOUND`, where the measurements are), its statement
/// limit scaled to MIR's several statements per source one.
const UNROLL_FULL_MAX_BOUND: u128 = 32;
const UNROLL_FULL_MAX_STATEMENTS: usize = 48;
/// The statement limit for a loop that calls a leaf or itself, a leaf's
/// statements counted in: kata 36's row scan and kata 37's digit loop fit,
/// and at this limit no bench of the 1016 screened for B-2026-10-31-44
/// changed but those two.
const UNROLL_FULL_MAX_CALLING_STATEMENTS: usize = 128;
/// The largest bound, and the most statements, of a loop hinted because
/// it reads a constant table by its counter ([`const_tables`]): `for (dx,
/// dy) in MOVES` over a grid's eight knight moves or four directions.
/// Unrolled, each trip's reads fold to constants, so such a loop may call
/// anything and build any value; kata 1197's search ran 7.34G instructions
/// with the loop rolled, 5.09G unrolled (checked Rust's twin: 4.94G),
/// B-2026-11-18-39. `KARAC_MIR_CONST_ARRAYS=0` leaves these out.
const UNROLL_TABLE_MAX_BOUND: u128 = 8;
const UNROLL_TABLE_MAX_STATEMENTS: usize = 128;

/// The latches of `body`'s small counting loops, whose back edges codegen
/// marks `llvm.loop.unroll.full`: a guard `i < K` or `i <= K` counting to
/// at most 32, `i` set to a constant `>= 0` just before the loop and grown
/// by a constant `>= 1` once per trip, and a body of scalar statements,
/// element accesses and calls to a small leaf or to `body` itself, with no
/// other call, no drop and no loop inside it. `callee` finds a called
/// function's body. `default<O2>`'s unroller
/// declines a 32-trip loop a little over its cost threshold (kata 190's
/// bit reversal, which unrolled becomes one `llvm.bitreverse`); the hint
/// is advisory, so a loop LLVM cannot count stays as it was.
pub fn unroll_full_latches<'b>(
    body: &Body,
    tys: &TyInterner,
    callee: impl Fn(&str) -> Option<&'b Body>,
) -> Vec<usize> {
    let mut out = Vec::new();
    if body.blocks.is_empty() {
        return out;
    }
    let preds = predecessors(body);
    let idom = dominators(body, &preds);
    let loops = natural_loops(body, &preds, &idom);
    let writes = local_writes(body);
    let tables = if std::env::var("KARAC_MIR_CONST_ARRAYS").as_deref() == Ok("0") {
        vec![false; body.locals.len()]
    } else {
        const_tables(body, &writes)
    };
    let scalar = |t: super::ty::Ty| unroll_scalar(tys, t);
    for lp in &loops {
        let inner = loops
            .iter()
            .any(|o| o.header != lp.header && lp.blocks[o.header]);
        if inner {
            continue;
        }
        let in_loop = || {
            lp.blocks
                .iter()
                .enumerate()
                .filter(|(_, &b)| b)
                .map(|(b, _)| &body.blocks[b])
        };
        // A loop over a constant table: any call that returns, any
        // statement, no drop.
        let table_loop = in_loop().any(|data| {
            data.statements.iter().any(|s| match &s.kind {
                StatementKind::Assign(_, Rvalue::Use(Operand::Copy(p) | Operand::Move(p))) => {
                    tables[p.local.index()]
                        && matches!(p.projection.first(), Some(ProjElem::Index(_)))
                }
                _ => false,
            })
        }) && in_loop().all(|data| {
            matches!(
                &data.terminator.kind,
                TerminatorKind::Goto { .. }
                    | TerminatorKind::SwitchInt { .. }
                    | TerminatorKind::Abort { .. }
                    | TerminatorKind::Unreachable
                    | TerminatorKind::Call {
                        target: Some(_),
                        ..
                    }
            )
        }) && in_loop().map(|d| d.statements.len()).sum::<usize>()
            <= UNROLL_TABLE_MAX_STATEMENTS;
        let mut statements = 0;
        let mut calls = false;
        let cheap = lp
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, &b)| b)
            .all(|(b, _)| {
                let data = &body.blocks[b];
                statements += data.statements.len();
                let term = match &data.terminator.kind {
                    TerminatorKind::Goto { .. }
                    | TerminatorKind::SwitchInt { .. }
                    | TerminatorKind::Abort { .. }
                    | TerminatorKind::Unreachable => true,
                    // An element access, which codegen open-codes as a
                    // bounds check and an address (kata 265's rows).
                    //
                    // A call to a small leaf (kata 36's `box_index`), which
                    // inlining folds into the trip, or to the function itself
                    // (kata 37's backtracking `go` over the nine digits).
                    // Any other call is a kernel the loop repeats: unrolled,
                    // a benchmark's outer pass loop only grows (B-2026-10-31-44).
                    TerminatorKind::Call {
                        func,
                        destination,
                        target: Some(_),
                        ..
                    } if scalar(body.local(destination.local).ty) => {
                        if element_access(func) {
                            true
                        } else if let Some(name) = fn_name(func) {
                            if name == body.instance.name {
                                calls = true;
                                true
                            } else if let Some(n) = callee(name).and_then(|c| leaf_size(c, tys)) {
                                calls = true;
                                statements += n;
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    }
                    _ => false,
                };
                term && data.statements.iter().all(|s| match &s.kind {
                    // A store into a scalar element (`cur[t] = ..`) is as
                    // cheap to replicate as one into a scalar local.
                    StatementKind::Assign(p, _) => {
                        super::place_ty::place_ty(body, tys, p).is_ok_and(|pt| scalar(pt.ty))
                    }
                    StatementKind::StorageLive(_)
                    | StatementKind::StorageDead(_)
                    | StatementKind::Nop => true,
                    _ => false,
                })
            });
        let max = if calls {
            UNROLL_FULL_MAX_CALLING_STATEMENTS
        } else {
            UNROLL_FULL_MAX_STATEMENTS
        };
        let bound_max = if cheap && statements <= max {
            UNROLL_FULL_MAX_BOUND
        } else if table_loop {
            UNROLL_TABLE_MAX_BOUND
        } else {
            continue;
        };
        let Some(chain) = entry_chain(body, &preds, lp) else {
            continue;
        };
        let counted = body.blocks.iter().enumerate().any(|(g, gb)| {
            if !lp.blocks[g] || !lp.latches.iter().all(|&t| dominates(&idom, g, t)) {
                return false;
            }
            let Some((i, (bits, signed))) = guard_by(body, tys, lp, gb, true) else {
                return false;
            };
            let Some((k, le)) = guard_bound(body, &writes, gb) else {
                return false;
            };
            let nonneg = |v: u128| !signed || mask(v, bits) >> (bits - 1) == 0;
            // `i <= K` counts to `K + 1`.
            if !nonneg(k) || mask(k, bits) + u128::from(le) > bound_max {
                return false;
            }
            if writes.other[i.index()] || writes.assigns[i.index()].len() != 2 {
                return false;
            }
            let init = writes.assigns[i.index()].iter().any(|&(bi, si)| {
                chain.contains(&(bi, si))
                    && matches!(
                        &body.blocks[bi].statements[si].kind,
                        StatementKind::Assign(_, Rvalue::Use(Operand::Const(Const {
                            kind: ConstKind::Scalar(v),
                            ..
                        }))) if nonneg(*v)
                    )
            });
            let step = increment(body, &writes, i).is_some_and(|(cb, _, c)| {
                let c = mask(c, bits);
                c != 0 && nonneg(c) && lp.latches.iter().all(|&t| dominates(&idom, cb, t))
            });
            // A `for` over an array steps its index with an unchecked add.
            let plain = table_loop
                && plain_increment(body, &writes, i).is_some_and(|(cb, c)| {
                    let c = mask(c, bits);
                    c != 0 && nonneg(c) && lp.latches.iter().all(|&t| dominates(&idom, cb, t))
                });
            init && (step || plain)
        });
        if counted {
            out.extend(lp.latches.iter().copied());
        }
    }
    out
}

/// The block of `l = Add(copy l, const c)` and `c`, when that is one of
/// `l`'s writes.
fn plain_increment(body: &Body, writes: &Writes, l: Local) -> Option<(usize, u128)> {
    writes.assigns[l.index()].iter().find_map(|&(bi, si)| {
        match &body.blocks[bi].statements[si].kind {
            StatementKind::Assign(_, Rvalue::BinaryOp(BinOp::Add, a, b)) => match (a, b) {
                (Operand::Copy(p), Operand::Const(k)) | (Operand::Const(k), Operand::Copy(p))
                    if *p == Place::local(l) =>
                {
                    match k.kind {
                        ConstKind::Scalar(c) => Some((bi, c)),
                        _ => None,
                    }
                }
                _ => None,
            },
            _ => None,
        }
    })
}

/// The locals of `body` that hold a constant table: written once, by an
/// array literal whose every element is a constant, or a tuple, array or
/// struct of them built in a local written once and nowhere else (how a
/// `const MOVES: Array[(i64, i64), 8]` reaches its use). Codegen builds
/// such a literal from a constant global (`backend/mir/body.rs`'s
/// `const_array_global`), so LLVM folds what a trip reads from it.
fn const_tables(body: &Body, writes: &Writes) -> Vec<bool> {
    fn constant(body: &Body, writes: &Writes, op: &Operand, depth: u32) -> bool {
        match op {
            Operand::Const(c) => matches!(c.kind, ConstKind::Scalar(_) | ConstKind::Float(_)),
            Operand::Copy(p) | Operand::Move(p) if p.projection.is_empty() && depth < 4 => {
                literal(body, writes, p.local)
                    .is_some_and(|ops| ops.iter().all(|o| constant(body, writes, o, depth + 1)))
            }
            _ => false,
        }
    }
    fn literal<'b>(body: &'b Body, writes: &Writes, l: Local) -> Option<&'b [Operand]> {
        let i = l.index();
        if writes.other[i] || writes.assigns[i].len() != 1 || i <= body.arg_count {
            return None;
        }
        let (bi, si) = writes.assigns[i][0];
        match &body.blocks[bi].statements[si].kind {
            StatementKind::Assign(_, Rvalue::Aggregate(_, ops)) => Some(ops),
            _ => None,
        }
    }
    (0..body.locals.len())
        .map(|i| {
            let (bi, si) = match writes.assigns[i].as_slice() {
                [one] => *one,
                _ => return false,
            };
            matches!(
                &body.blocks[bi].statements[si].kind,
                StatementKind::Assign(_, Rvalue::Aggregate(AggregateKind::Array(_), ops))
                    if ops.len() >= 2 && ops.iter().all(|o| constant(body, writes, o, 0))
            ) && !writes.other[i]
        })
        .collect()
}

/// The most statements a loop hinted by [`unroll_partial_latches`] may hold:
/// the full-unroll limit, since a pure-scalar body is small anyway.
const UNROLL_PARTIAL_MAX_STATEMENTS: usize = UNROLL_FULL_MAX_STATEMENTS;

/// The latches of `body`'s pure-scalar counting loops, whose back edges
/// codegen marks `llvm.loop.unroll.count 4`: the legacy backend's partial
/// unroll (`while_loop_wants_partial_unroll`, B-2026-07-08-24), ported for
/// B-2026-10-28-39. A guard `i < n` or `i <= n` with any bound, `i` written
/// twice (its start and a constant step `>= 1` once per trip), and a body
/// that touches nothing but scalar locals: no call, no element access, no
/// borrow and no place through a pointer. That is a loop-carried scalar
/// recurrence such as kata 70's `next = a + b`, which LLVM 18's cost model
/// declines to unroll; four copies drop the `mov` shuffles and the branch
/// per trip (5.19G to 3.90G instructions on kata 70, legacy 3.74G). A loop
/// that touches memory is left to the cost model, which serves it: forcing
/// a count there only bloats it. [`unroll_full_latches`] takes precedence.
pub fn unroll_partial_latches(body: &Body, tys: &TyInterner) -> Vec<usize> {
    let mut out = Vec::new();
    if body.blocks.is_empty() {
        return out;
    }
    let preds = predecessors(body);
    let idom = dominators(body, &preds);
    let loops = natural_loops(body, &preds, &idom);
    let writes = local_writes(body);
    let scalar_ty = |t: super::ty::Ty| match tys.kind(t) {
        TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_) | TyKind::Unit => true,
        // A checked operation's `(result, overflowed)` pair.
        TyKind::Tuple(ts) => ts.iter().all(|t| {
            matches!(
                tys.kind(*t),
                TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_)
            )
        }),
        _ => false,
    };
    // A scalar local, or a field of one: never a place reached through a
    // pointer or an index, which is memory.
    let scalar_place = |p: &Place| {
        scalar_ty(body.local(p.local).ty)
            && p.projection
                .iter()
                .all(|e| matches!(e, ProjElem::Field(..)))
    };
    let scalar_operand = |o: &Operand| match o {
        Operand::Copy(p) | Operand::Move(p) => scalar_place(p),
        Operand::Const(_) => true,
    };
    let scalar_rvalue = |rv: &Rvalue| match rv {
        Rvalue::Use(a) | Rvalue::UnaryOp(_, a) | Rvalue::Cast(_, a, _) => scalar_operand(a),
        Rvalue::BinaryOp(_, a, b) | Rvalue::CheckedBinaryOp(_, a, b) => {
            scalar_operand(a) && scalar_operand(b)
        }
        _ => false,
    };
    for lp in &loops {
        let inner = loops
            .iter()
            .any(|o| o.header != lp.header && lp.blocks[o.header]);
        if inner {
            continue;
        }
        let mut statements = 0;
        let scalar = lp
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, &b)| b)
            .all(|(b, _)| {
                let data = &body.blocks[b];
                statements += data.statements.len();
                matches!(
                    data.terminator.kind,
                    TerminatorKind::Goto { .. }
                        | TerminatorKind::SwitchInt { .. }
                        | TerminatorKind::Abort { .. }
                        | TerminatorKind::Unreachable
                ) && data.statements.iter().all(|s| match &s.kind {
                    StatementKind::Assign(p, rv) => scalar_place(p) && scalar_rvalue(rv),
                    StatementKind::StorageLive(_)
                    | StatementKind::StorageDead(_)
                    | StatementKind::Nop => true,
                    _ => false,
                })
            });
        if !scalar || statements > UNROLL_PARTIAL_MAX_STATEMENTS {
            continue;
        }
        let counted = body.blocks.iter().enumerate().any(|(g, gb)| {
            if !lp.blocks[g] || !lp.latches.iter().all(|&t| dominates(&idom, g, t)) {
                return false;
            }
            let Some((i, (bits, signed))) = guard_by(body, tys, lp, gb, true) else {
                return false;
            };
            if writes.other[i.index()] || writes.assigns[i.index()].len() != 2 {
                return false;
            }
            let nonneg = |v: u128| !signed || mask(v, bits) >> (bits - 1) == 0;
            increment(body, &writes, i).is_some_and(|(cb, _, c)| {
                let c = mask(c, bits);
                c != 0 && nonneg(c) && lp.latches.iter().all(|&t| dominates(&idom, cb, t))
            })
        });
        if counted {
            out.extend(lp.latches.iter().copied());
        }
    }
    out
}

/// Whether `func` is a `Vec`'s, slice's or array's element access.
fn element_access(func: &Operand) -> bool {
    let Operand::Const(Const {
        kind: ConstKind::FnDef(inst),
        ..
    }) = func
    else {
        return false;
    };
    let Some((ty, method)) = inst.name.rsplit_once('.') else {
        return false;
    };
    matches!(method, "index" | "index_mut")
        && ["Vec[", "Slice[", "MutSlice[", "Array["]
            .iter()
            .any(|p| ty.starts_with(p))
}

/// Whether a value of type `t` is as cheap to replicate as a register: a
/// scalar, a borrow (which an element access takes of its sequence), or a
/// tuple of scalars (a checked operation's value and overflow flag).
fn unroll_scalar(tys: &TyInterner, t: super::ty::Ty) -> bool {
    match tys.kind(t) {
        TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_) | TyKind::Unit => true,
        TyKind::Ref(_) | TyKind::MutRef(_) => true,
        TyKind::Never => true,
        TyKind::Tuple(ts) => ts.iter().all(|t| {
            matches!(
                tys.kind(*t),
                TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Float(_)
            )
        }),
        _ => false,
    }
}

/// The function a call's `func` names.
fn fn_name(func: &Operand) -> Option<&str> {
    match func {
        Operand::Const(Const {
            kind: ConstKind::FnDef(inst),
            ..
        }) => Some(&inst.name),
        _ => None,
    }
}

/// The most statements a leaf callee may hold for a loop calling it to be
/// hinted, about a dozen source lines of scalar work.
const UNROLL_LEAF_MAX_STATEMENTS: usize = 24;

/// The statement count of `callee` when it is a small leaf: no loop, no
/// call but an element access, no drop, and at most
/// [`UNROLL_LEAF_MAX_STATEMENTS`] statements, all into scalars.
fn leaf_size(callee: &Body, tys: &TyInterner) -> Option<usize> {
    if callee.blocks.is_empty() {
        return None;
    }
    let mut n = 0;
    for data in &callee.blocks {
        n += data.statements.len();
        match &data.terminator.kind {
            TerminatorKind::Goto { .. }
            | TerminatorKind::SwitchInt { .. }
            | TerminatorKind::Return
            | TerminatorKind::Abort { .. }
            | TerminatorKind::Unreachable => {}
            TerminatorKind::Call { func, .. } if element_access(func) => {}
            _ => return None,
        }
        for st in &data.statements {
            if let StatementKind::Assign(p, _) = &st.kind {
                let ok = super::place_ty::place_ty(callee, tys, p)
                    .is_ok_and(|pt| unroll_scalar(tys, pt.ty));
                if !ok {
                    return None;
                }
            }
        }
    }
    if n > UNROLL_LEAF_MAX_STATEMENTS {
        return None;
    }
    let preds = predecessors(callee);
    let idom = dominators(callee, &preds);
    natural_loops(callee, &preds, &idom).is_empty().then_some(n)
}

/// The constant `K` of guard block `gb`'s `i < K` or `i <= K`: a literal, or
/// a local assigned only a literal, with whether the guard is `<=`.
fn guard_bound(body: &Body, writes: &Writes, gb: &BasicBlockData) -> Option<(u128, bool)> {
    let TerminatorKind::SwitchInt {
        discr: Operand::Copy(c),
        ..
    } = &gb.terminator.kind
    else {
        return None;
    };
    let rv = gb.statements.iter().rev().find_map(|s| match &s.kind {
        StatementKind::Assign(d, rv) if d == c => Some(rv),
        _ => None,
    })?;
    let (le, bound) = match rv {
        Rvalue::BinaryOp(BinOp::Lt, _, bound) => (false, bound),
        Rvalue::BinaryOp(BinOp::Le, _, bound) => (true, bound),
        _ => return None,
    };
    let scalar = |o: &Operand| match o {
        Operand::Const(Const {
            kind: ConstKind::Scalar(v),
            ..
        }) => Some(*v),
        _ => None,
    };
    let k = match bound {
        Operand::Const(_) => scalar(bound),
        Operand::Copy(p) if p.projection.is_empty() => {
            let ws = &writes.assigns[p.local.index()];
            if writes.other[p.local.index()] || ws.len() != 1 {
                return None;
            }
            let (bi, si) = ws[0];
            match &body.blocks[bi].statements[si].kind {
                StatementKind::Assign(_, Rvalue::Use(o)) => scalar(o),
                _ => None,
            }
        }
        _ => None,
    }?;
    Some((k, le))
}

pub(super) struct Loop {
    pub(super) header: usize,
    pub(super) blocks: Vec<bool>,
    pub(super) latches: Vec<usize>,
}

/// Where each local is written: plain assignments to the whole local, and
/// whether anything else (a projection, a call result, a `mut` borrow, a
/// discriminant) may write it.
pub(super) struct Writes {
    pub(super) assigns: Vec<Vec<(usize, usize)>>,
    pub(super) other: Vec<bool>,
}

pub(super) fn local_writes(body: &Body) -> Writes {
    let mut w = Writes {
        assigns: vec![Vec::new(); body.locals.len()],
        other: vec![false; body.locals.len()],
    };
    for (bi, b) in body.blocks.iter().enumerate() {
        for (si, s) in b.statements.iter().enumerate() {
            match &s.kind {
                StatementKind::Assign(p, rv) => {
                    if p.projection.is_empty() {
                        w.assigns[p.local.index()].push((bi, si));
                    } else {
                        w.other[p.local.index()] = true;
                    }
                    if let Rvalue::Ref(BorrowKind::Mut, q) = rv {
                        w.other[q.local.index()] = true;
                    }
                }
                StatementKind::SetDiscriminant(p, _) => w.other[p.local.index()] = true,
                _ => {}
            }
        }
        if let TerminatorKind::Call { destination, .. } = &b.terminator.kind {
            w.other[destination.local.index()] = true;
        }
    }
    w
}

/// The `(block, no-overflow target)` of each dead check in loop `lp`.
fn counter_branches(
    body: &Body,
    tys: &TyInterner,
    preds: &[Vec<usize>],
    idom: &[usize],
    loops: &[Loop],
    lp: &Loop,
    writes: &Writes,
) -> Vec<(usize, BasicBlock)> {
    let mut out = Vec::new();
    let once_per_trip =
        |b: usize| lp.blocks[b] && loops.iter().all(|o| !o.blocks[b] || o.blocks[lp.header]);
    let dominates_latches = |b: usize| lp.latches.iter().all(|&t| dominates(idom, b, t));
    // The chain of statements every entry runs just before the loop.
    let Some(chain) = entry_chain(body, preds, lp) else {
        return out;
    };
    let init_of = |l: Local| -> Option<u128> {
        let ws = &writes.assigns[l.index()];
        ws.iter().find_map(|&(bi, si)| {
            if !chain.contains(&(bi, si)) {
                return None;
            }
            match &body.blocks[bi].statements[si].kind {
                StatementKind::Assign(
                    _,
                    Rvalue::Use(Operand::Const(Const {
                        kind: ConstKind::Scalar(v),
                        ..
                    })),
                ) => Some(*v),
                _ => None,
            }
        })
    };
    for (gi, gb) in body.blocks.iter().enumerate() {
        // `g`: the block a trip passes only with `i < bound` true.
        let Some((i, it, g)) = guard(body, tys, lp, gb)
            .map(|(i, it)| (i, it, gi))
            .or_else(|| and_guard(body, tys, lp, preds, gi))
        else {
            continue;
        };
        if !once_per_trip(g) || !dominates_latches(g) {
            continue;
        }
        let (bits, signed) = it;
        let nonneg = |v: u128| {
            let v = mask(v, bits);
            !signed || v >> (bits - 1) == 0
        };
        // `i`: written once before the loop and once, growing, in it.
        if writes.other[i.index()] || writes.assigns[i.index()].len() != 2 {
            continue;
        }
        if !init_of(i).is_some_and(nonneg) {
            continue;
        }
        let Some(&(sb, _)) = writes.assigns[i.index()]
            .iter()
            .find(|&&(bi, _)| lp.blocks[bi])
        else {
            continue;
        };
        let grows = increment(body, writes, i).is_some_and(|(_, _, c)| {
            let c = mask(c, bits);
            c != 0 && nonneg(c)
        });
        if !grows || !dominates_latches(sb) {
            continue;
        }
        // Each `acc` of `i`'s type that counts from zero by one.
        for acc in 0..body.locals.len() {
            let acc = Local(acc as u32);
            if acc == i
                || body.local(acc).ty != body.local(i).ty
                || writes.other[acc.index()]
                || writes.assigns[acc.index()].len() != 2
                || init_of(acc).map(|v| mask(v, bits)) != Some(0)
            {
                continue;
            }
            let Some((cb, ok, c)) = increment(body, writes, acc) else {
                continue;
            };
            if mask(c, bits) == 1 && once_per_trip(cb) && dominates(idom, g, cb) {
                out.push((cb, ok));
            }
        }
    }
    out
}

/// What a point of a body knows about a counter `i` against one bound
/// `b`: `i <= b` (`Le`) or `i < b` (`Lt`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rel {
    Le,
    Lt,
}

/// The facts [`own_steps`] carries to a point: what holds there, and the
/// flags whose value would make it hold, `set` when the flag is nonzero
/// and `clear` when it is zero.
#[derive(Debug, Clone, PartialEq, Default)]
struct Facts {
    known: Option<Rel>,
    set: Vec<(Local, Rel)>,
    clear: Vec<(Local, Rel)>,
}

impl Facts {
    fn join(&mut self, o: &Facts) -> bool {
        // A side that knows the relation has every flag imply it.
        fn meet(
            a: &[(Local, Rel)],
            ka: Option<Rel>,
            b: &[(Local, Rel)],
            kb: Option<Rel>,
        ) -> Vec<(Local, Rel)> {
            let get = |l: &[(Local, Rel)], k: Option<Rel>, x: Local| {
                l.iter().find(|(y, _)| *y == x).map(|&(_, r)| r).max(k)
            };
            let mut out: Vec<(Local, Rel)> = Vec::new();
            for &(x, _) in a.iter().chain(b) {
                if out.iter().any(|(y, _)| *y == x) {
                    continue;
                }
                if let (Some(r), Some(s)) = (get(a, ka, x), get(b, kb, x)) {
                    out.push((x, r.min(s)));
                }
            }
            out
        }
        let new = Facts {
            known: self.known.zip(o.known).map(|(a, b)| a.min(b)),
            set: meet(&self.set, self.known, &o.set, o.known),
            clear: meet(&self.clear, self.known, &o.clear, o.known),
        };
        let changed = new != *self;
        *self = new;
        changed
    }

    fn forget(&mut self, x: Local) {
        self.set.retain(|(y, _)| *y != x);
        self.clear.retain(|(y, _)| *y != x);
    }

    fn learn(&mut self, r: Option<Rel>) {
        if r.is_some() && self.known < r {
            self.known = r;
        }
    }
}

/// The checked `i + 1` steps of `body` that cannot overflow because every
/// path to them tested `i < b`, with nothing writing `i` since, and the
/// ones every path reaches with `i <= b`, which overflow only when `b` is
/// the type's `MAX`: `(block, no-overflow target)` for the first, and
/// `(block, b, MAX)` for the second, whose check [`guard_steps`] narrows to
/// `b == MAX`.
///
/// The test may be any arm of a short-circuit `and` or `or` (a flag set
/// from it and switched on later), so a forward pass over the step's
/// outermost loop tracks it. Beyond the check's cost, LLVM 22's
/// IndVarSimplify folds a loop's `j < n` exit to "never" when another exit
/// of the loop is `j`'s own check, taken at `MAX` (llvm-project #181171,
/// fixed in LLVM 23), and these are the checks that mislead it in a loop
/// like `while j < n and k < m` (B-2026-12-02-262), `while j <= n and ..`,
/// or `loop { if j >= n or k >= m { break } .. }` (B-2026-12-03-29).
#[allow(clippy::type_complexity)]
fn own_steps(
    body: &Body,
    tys: &TyInterner,
    loops: &[Loop],
) -> (Vec<(usize, BasicBlock)>, Vec<(usize, Operand, u128)>) {
    let (mut dead, mut guarded) = (Vec::new(), Vec::new());
    // A local some borrow could write is never a counter or a bound here.
    let mut escaped = vec![false; body.locals.len()];
    for b in &body.blocks {
        for s in &b.statements {
            if let StatementKind::Assign(_, Rvalue::Ref(BorrowKind::Mut, q)) = &s.kind {
                escaped[q.local.index()] = true;
            }
        }
    }
    let local_of = |o: &Operand| match o {
        Operand::Copy(p) | Operand::Move(p) if p.projection.is_empty() => Some(p.local),
        _ => None,
    };
    // Each checked `i + 1` whose overflow switch is still there.
    let mut steps = Vec::new();
    for (bi, block) in body.blocks.iter().enumerate() {
        if !loops.iter().any(|l| l.blocks[bi]) {
            continue;
        }
        let TerminatorKind::SwitchInt {
            discr: Operand::Copy(f),
            targets,
        } = &block.terminator.kind
        else {
            continue;
        };
        let [(0, ok)] = targets.values.as_slice() else {
            continue;
        };
        if !matches!(f.projection.as_slice(), [ProjElem::Field(FieldIdx(1), _)]) {
            continue;
        }
        let Some(si) = block.statements.iter().rposition(|s| {
            matches!(&s.kind, StatementKind::Assign(p, _) if p.local == f.local && p.projection.is_empty())
        }) else {
            continue;
        };
        let StatementKind::Assign(_, Rvalue::CheckedBinaryOp(BinOp::Add, a, c)) =
            &block.statements[si].kind
        else {
            continue;
        };
        let (i, one) = match (local_of(a), local_of(c)) {
            (Some(i), None) => (i, c),
            (None, Some(i)) => (i, a),
            _ => continue,
        };
        if !matches!(
            one,
            Operand::Const(Const {
                kind: ConstKind::Scalar(1),
                ..
            })
        ) || escaped[i.index()]
        {
            continue;
        }
        let TyKind::Int(it) = tys.kind(body.local(i).ty) else {
            continue;
        };
        // The outermost loop holding the step: the facts start empty at
        // its header, so a loop's own tests are all the pass reads, and a
        // long body costs one walk of each loop rather than of the body.
        let Some(region) = (0..loops.len())
            .filter(|&l| loops[l].blocks[bi])
            .max_by_key(|&l| loops[l].blocks.iter().filter(|&&b| b).count())
        else {
            continue;
        };
        steps.push((bi, si, i, *ok, it.bits(), it.signed(), region));
    }
    if steps.is_empty() {
        return (dead, guarded);
    }
    let order = reverse_postorder(body);
    let writes = local_writes(body);
    let mut counters: Vec<(Local, usize)> = steps.iter().map(|s| (s.2, s.6)).collect();
    counters.sort_by_key(|&(l, r)| (l.index(), r));
    counters.dedup();
    for (i, region) in counters {
        let lp = &loops[region];
        let mine: Vec<_> = steps.iter().filter(|s| s.2 == i && s.6 == region).collect();
        let (bits, signed) = (mine[0].4, mine[0].5);
        let max = if signed {
            (1u128 << (bits - 1)) - 1
        } else {
            mask(u128::MAX, bits)
        };
        // The bounds `i` is compared with: a local of its type or a constant.
        let mut bounds: Vec<Operand> = Vec::new();
        for (_, b) in body
            .blocks
            .iter()
            .enumerate()
            .filter(|&(bi, _)| lp.blocks[bi])
        {
            for s in &b.statements {
                let StatementKind::Assign(_, Rvalue::BinaryOp(op, x, y)) = &s.kind else {
                    continue;
                };
                if !matches!(op, BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge) {
                    continue;
                }
                let other = if local_of(x) == Some(i) {
                    y
                } else if local_of(y) == Some(i) {
                    x
                } else {
                    continue;
                };
                let fits = match other {
                    Operand::Const(Const {
                        kind: ConstKind::Scalar(_),
                        ..
                    }) => true,
                    _ => local_of(other).is_some_and(|l| {
                        l != i && !escaped[l.index()] && body.local(l).ty == body.local(i).ty
                    }),
                };
                let key = |o: &Operand| match o {
                    Operand::Copy(p) | Operand::Move(p) => Err(p.local),
                    Operand::Const(c) => Ok(c.kind.clone()),
                };
                if fits && bounds.len() < 4 && !bounds.iter().any(|o| key(o) == key(other)) {
                    bounds.push(match other {
                        Operand::Move(p) => Operand::Copy(p.clone()),
                        o => o.clone(),
                    });
                }
            }
        }
        // The strongest relation each step of `i` is reached under.
        let at: Vec<(usize, usize)> = mine.iter().map(|s| (s.0, s.1)).collect();
        let mut best: Vec<Option<(Rel, Operand)>> = vec![None; mine.len()];
        // A bound local written once, by a constant, is that constant.
        let constant = |b: &Operand| -> Option<Operand> {
            let l = local_of(b)?;
            if writes.other[l.index()] || l.index() <= body.arg_count {
                return None;
            }
            let [(bi, si)] = writes.assigns[l.index()].as_slice() else {
                return None;
            };
            match &body.blocks[*bi].statements[*si].kind {
                StatementKind::Assign(
                    _,
                    Rvalue::Use(
                        c @ Operand::Const(Const {
                            kind: ConstKind::Scalar(_),
                            ..
                        }),
                    ),
                ) => Some(c.clone()),
                _ => None,
            }
        };
        for b in bounds {
            for (k, r) in facts_at(body, tys, &order, lp, i, &b, &at)
                .into_iter()
                .enumerate()
            {
                if r.is_some() && best[k].as_ref().map(|x| x.0) < r {
                    best[k] = r.map(|r| (r, constant(&b).unwrap_or_else(|| b.clone())));
                }
            }
        }
        for (&&(cb, _, _, ok, ..), best) in mine.iter().zip(best) {
            match best {
                Some((Rel::Lt, _)) => dead.push((cb, ok)),
                Some((
                    Rel::Le,
                    Operand::Const(Const {
                        kind: ConstKind::Scalar(v),
                        ..
                    }),
                )) => {
                    if mask(v, bits) != max {
                        dead.push((cb, ok));
                    }
                }
                Some((Rel::Le, b)) => guarded.push((cb, b, max)),
                None => {}
            }
        }
    }
    (dead, guarded)
}

/// What holds about `i` against `b` just before each `(block, statement)`
/// of `at`, on every path through loop `lp` from its header, where
/// nothing is known.
fn facts_at(
    body: &Body,
    tys: &TyInterner,
    order: &[usize],
    lp: &Loop,
    i: Local,
    b: &Operand,
    at: &[(usize, usize)],
) -> Vec<Option<Rel>> {
    let is = |o: &Operand, l: Local| matches!(o, Operand::Copy(p) | Operand::Move(p) if p.local == l && p.projection.is_empty());
    let is_b = |o: &Operand| match (o, b) {
        (Operand::Copy(p) | Operand::Move(p), Operand::Copy(q)) => {
            p.local == q.local && p.projection.is_empty()
        }
        (Operand::Const(x), Operand::Const(y)) => x.kind == y.kind,
        _ => false,
    };
    let bl = match b {
        Operand::Copy(p) | Operand::Move(p) => Some(p.local),
        Operand::Const(_) => None,
    };
    // A write of `x`: forgets what `x` stood for, and what `i` or `b` did.
    let write = |f: &mut Facts, x: Local| {
        if x == i {
            *f = Facts::default();
        } else if Some(x) == bl {
            if f.known == Some(Rel::Le) {
                f.known = None;
            }
            f.set.retain(|&(_, r)| r == Rel::Lt);
            f.clear.retain(|&(_, r)| r == Rel::Lt);
        }
        f.forget(x);
    };
    let step = |f: &mut Facts, s: &Statement| match &s.kind {
        StatementKind::Assign(p, rv) => {
            let x = p.local;
            let mut set = None;
            let mut clear = None;
            if p.projection.is_empty() {
                match rv {
                    Rvalue::BinaryOp(op, l, r) => {
                        let (li, rb) = (is(l, i), is_b(r));
                        let (lb, ri) = (is_b(l), is(r, i));
                        match op {
                            BinOp::Lt if li && rb => set = Some(Rel::Lt),
                            BinOp::Le if li && rb => set = Some(Rel::Le),
                            BinOp::Gt if lb && ri => set = Some(Rel::Lt),
                            BinOp::Ge if lb && ri => set = Some(Rel::Le),
                            BinOp::Ge if li && rb => clear = Some(Rel::Lt),
                            BinOp::Gt if li && rb => clear = Some(Rel::Le),
                            BinOp::Lt if lb && ri => clear = Some(Rel::Le),
                            BinOp::Le if lb && ri => clear = Some(Rel::Lt),
                            _ => {}
                        }
                    }
                    Rvalue::Use(Operand::Copy(q) | Operand::Move(q)) if q.projection.is_empty() => {
                        set = f.set.iter().find(|(y, _)| *y == q.local).map(|&(_, r)| r);
                        clear = f.clear.iter().find(|(y, _)| *y == q.local).map(|&(_, r)| r);
                    }
                    // A flag that is never set (or never clear) implies anything.
                    Rvalue::Use(Operand::Const(Const {
                        kind: ConstKind::Scalar(v),
                        ..
                    })) => {
                        if *v == 0 {
                            set = Some(Rel::Lt);
                        } else {
                            clear = Some(Rel::Lt);
                        }
                    }
                    Rvalue::UnaryOp(UnOp::Not, Operand::Copy(q) | Operand::Move(q))
                        if q.projection.is_empty()
                            && matches!(tys.kind(body.local(x).ty), TyKind::Bool) =>
                    {
                        set = f.clear.iter().find(|(y, _)| *y == q.local).map(|&(_, r)| r);
                        clear = f.set.iter().find(|(y, _)| *y == q.local).map(|&(_, r)| r);
                    }
                    _ => {}
                }
            }
            write(f, x);
            if let Some(r) = set {
                f.set.push((x, r));
            }
            if let Some(r) = clear {
                f.clear.push((x, r));
            }
        }
        StatementKind::StorageLive(x) | StatementKind::StorageDead(x) => write(f, *x),
        StatementKind::SetDiscriminant(p, _) => write(f, p.local),
        _ => {}
    };
    let n = body.blocks.len();
    let mut entry: Vec<Option<Facts>> = vec![None; n];
    entry[lp.header] = Some(Facts::default());
    let mut changed = true;
    let mut rounds = 0;
    while changed && rounds < 64 {
        changed = false;
        rounds += 1;
        for &bi in order.iter().filter(|&&bi| lp.blocks[bi]) {
            let Some(mut f) = entry[bi].clone() else {
                continue;
            };
            let block = &body.blocks[bi];
            for s in &block.statements {
                step(&mut f, s);
            }
            let mut send = |to: BasicBlock, g: Facts| {
                // Out of the loop, or round to its header, is no path here.
                if !lp.blocks[to.index()] || to.index() == lp.header {
                    return;
                }
                let slot = &mut entry[to.index()];
                match slot {
                    None => {
                        *slot = Some(g);
                        changed = true;
                    }
                    Some(old) => changed |= old.join(&g),
                }
            };
            match &block.terminator.kind {
                TerminatorKind::SwitchInt { discr, targets } => {
                    let x = match discr {
                        Operand::Copy(p) | Operand::Move(p) if p.projection.is_empty() => {
                            Some(p.local)
                        }
                        _ => None,
                    };
                    let when = |nonzero: bool| {
                        let mut g = f.clone();
                        if let Some(x) = x {
                            let list = if nonzero { &f.set } else { &f.clear };
                            g.learn(list.iter().find(|(y, _)| *y == x).map(|&(_, r)| r));
                        }
                        g
                    };
                    for &(v, to) in &targets.values {
                        send(to, when(v != 0));
                    }
                    let zero_listed = targets.values.iter().any(|&(v, _)| v == 0);
                    send(
                        targets.otherwise,
                        if zero_listed { when(true) } else { f.clone() },
                    );
                }
                TerminatorKind::Call { destination, .. } => {
                    let mut g = f.clone();
                    write(&mut g, destination.local);
                    for to in block.terminator.kind.successors() {
                        send(to, g.clone());
                    }
                }
                k => {
                    for to in k.successors() {
                        send(to, f.clone());
                    }
                }
            }
        }
    }
    at.iter()
        .map(|&(cb, cs)| {
            let mut f = entry[cb].clone()?;
            for s in &body.blocks[cb].statements[..cs] {
                step(&mut f, s);
            }
            f.known
        })
        .collect()
}

/// Narrows each `(block, b, MAX)` step's overflow check to `b == MAX`:
/// the step's switch, on overflow, goes to a new block that aborts only
/// then (`i <= b` held, so `i + 1` overflows only at `i == b == MAX`).
fn guard_steps(body: &mut Body, tys: &TyInterner, guarded: Vec<(usize, Operand, u128)>) {
    let n_orig = body.blocks.len();
    for (cb, b, max) in guarded {
        let TerminatorKind::SwitchInt { targets, .. } = &body.blocks[cb].terminator.kind else {
            continue;
        };
        let [(0, ok)] = targets.values.as_slice() else {
            continue;
        };
        let ok = *ok;
        let ty = match &b {
            Operand::Copy(p) | Operand::Move(p) => body.local(p.local).ty,
            Operand::Const(c) => c.ty,
        };
        let source_info = body.blocks[cb].terminator.source_info;
        let g = Local(body.locals.len() as u32);
        body.locals.push(LocalDecl {
            ty: tys.bool(),
            mutability: Mutability::Mut,
            kind: LocalKind::Temp,
            source_info,
        });
        // `cb` tests `b == MAX` and, only then, the overflow flag, whose
        // switch moves to the new block `nb`.
        let nb = BasicBlock(body.blocks.len() as u32);
        let test = std::mem::replace(
            &mut body.blocks[cb].terminator.kind,
            TerminatorKind::SwitchInt {
                discr: Operand::Copy(Place::local(g)),
                targets: SwitchTargets {
                    values: vec![(0, ok)],
                    otherwise: nb,
                },
            },
        );
        body.blocks[cb].statements.push(Statement {
            kind: StatementKind::Assign(
                Place::local(g),
                Rvalue::BinaryOp(
                    BinOp::Eq,
                    b,
                    Operand::Const(Const {
                        ty,
                        kind: ConstKind::Scalar(max),
                    }),
                ),
            ),
            source_info,
        });
        body.blocks.push(BasicBlockData {
            statements: Vec::new(),
            terminator: Terminator {
                kind: test,
                source_info,
            },
        });
    }
    // The new block is part of whatever `par` branch its step is in.
    super::elaborate::extend_par_regions(body, n_orig);
}

/// `G`'s switch leaves `lp` when `i < bound` is false: `i` and its
/// width and signedness.
fn guard(
    body: &Body,
    tys: &TyInterner,
    lp: &Loop,
    gb: &BasicBlockData,
) -> Option<(Local, (u32, bool))> {
    guard_by(body, tys, lp, gb, false)
}

/// The `i < bound` test of a loop whose condition is a short-circuit
/// `and` (`while i < n and k < m`, or `while k < m and i < n`), which
/// [`guard`] does not see because the test's false side sets the
/// condition's flag `d` rather than leaving. Block `gi` is one of:
///
/// - the first arm: it switches on `t = i < bound`, its `0` side a block
///   `d = false; goto J`;
/// - the second arm: `t = i < bound; d = copy t; goto J`, where `J`'s
///   other predecessor is that `d = false` block;
///
/// and `J` switches on `d`, leaving the loop on `0`. The first arm's
/// block is the one a trip passes only with `i < bound` true; for the
/// second it is `J`'s in-loop side, which a trip reaches only through
/// `gi` with `d`, so `i < bound`, true (B-2026-12-02-262).
fn and_guard(
    body: &Body,
    tys: &TyInterner,
    lp: &Loop,
    preds: &[Vec<usize>],
    gi: usize,
) -> Option<(Local, (u32, bool), usize)> {
    let gb = &body.blocks[gi];
    if !lp.blocks[gi] {
        return None;
    }
    let quiet = |s: &Statement| {
        matches!(
            s.kind,
            StatementKind::StorageLive(_) | StatementKind::StorageDead(_) | StatementKind::Nop
        )
    };
    // `J`: switches on `d` alone and leaves the loop on `0`; its in-loop side.
    let leaves_on_false = |j: BasicBlock, d: &Place| -> Option<usize> {
        let jb = &body.blocks[j.index()];
        let TerminatorKind::SwitchInt {
            discr: Operand::Copy(c),
            targets,
        } = &jb.terminator.kind
        else {
            return None;
        };
        let [(0, exit)] = targets.values.as_slice() else {
            return None;
        };
        let stays = targets.otherwise.index();
        (c == d
            && d.projection.is_empty()
            && jb.statements.iter().all(quiet)
            && lp.blocks[j.index()]
            && !lp.blocks[exit.index()]
            && lp.blocks[stays])
            .then_some(stays)
    };
    // `f`: in the loop, `d = false; goto J`; returns `d` and `J`.
    let sets_false = |f: usize| -> Option<(&Place, BasicBlock)> {
        let fb = &body.blocks[f];
        let TerminatorKind::Goto { target: j } = fb.terminator.kind else {
            return None;
        };
        let mut sets = fb.statements.iter().filter(|s| !quiet(s));
        let (Some(only), None) = (sets.next(), sets.next()) else {
            return None;
        };
        let StatementKind::Assign(
            d,
            Rvalue::Use(Operand::Const(Const {
                kind: ConstKind::Scalar(0),
                ..
            })),
        ) = &only.kind
        else {
            return None;
        };
        lp.blocks[f].then_some((d, j))
    };
    let lt = |t: &Place| {
        gb.statements.iter().rev().find_map(|s| match &s.kind {
            StatementKind::Assign(d, Rvalue::BinaryOp(BinOp::Lt, Operand::Copy(ip), _))
                if d == t && ip.projection.is_empty() =>
            {
                Some(ip.local)
            }
            _ => None,
        })
    };
    let (i, g) = match &gb.terminator.kind {
        TerminatorKind::SwitchInt {
            discr: Operand::Copy(t),
            targets,
        } if t.projection.is_empty() => {
            let [(0, f)] = targets.values.as_slice() else {
                return None;
            };
            let (d, j) = sets_false(f.index())?;
            leaves_on_false(j, d)?;
            (lt(t)?, gi)
        }
        TerminatorKind::Goto { target: j } => {
            // The last statement is `d = copy t`.
            let StatementKind::Assign(d, Rvalue::Use(Operand::Copy(t))) =
                &gb.statements.last()?.kind
            else {
                return None;
            };
            if !t.projection.is_empty() {
                return None;
            }
            let stays = leaves_on_false(*j, d)?;
            // `J` is reached from `gi` and from a block that sets `d` false.
            let [a, b] = preds[j.index()].as_slice() else {
                return None;
            };
            let other = if *a == gi {
                *b
            } else if *b == gi {
                *a
            } else {
                return None;
            };
            if sets_false(other).is_none_or(|(od, oj)| od != d || oj != *j) {
                return None;
            }
            (lt(t)?, stays)
        }
        _ => return None,
    };
    match tys.kind(body.local(i).ty) {
        TyKind::Int(it) => Some((i, (it.bits(), it.signed()), g)),
        _ => None,
    }
}

/// [`guard`], also admitting `i <= bound` when `le` is set. Only a hint may
/// take the `<=` form: the check elision's proof needs the strict bound.
fn guard_by(
    body: &Body,
    tys: &TyInterner,
    lp: &Loop,
    gb: &BasicBlockData,
    le: bool,
) -> Option<(Local, (u32, bool))> {
    let TerminatorKind::SwitchInt {
        discr: Operand::Copy(c),
        targets,
    } = &gb.terminator.kind
    else {
        return None;
    };
    let [(0, exit)] = targets.values.as_slice() else {
        return None;
    };
    if !c.projection.is_empty() || lp.blocks[exit.index()] || !lp.blocks[targets.otherwise.index()]
    {
        return None;
    }
    let cmp = gb.statements.iter().rev().find_map(|s| match &s.kind {
        StatementKind::Assign(d, rv) if d == c => Some(rv),
        _ => None,
    })?;
    let ip = match cmp {
        Rvalue::BinaryOp(BinOp::Lt, Operand::Copy(ip), _) => ip,
        Rvalue::BinaryOp(BinOp::Le, Operand::Copy(ip), _) if le => ip,
        _ => return None,
    };
    if !ip.projection.is_empty() {
        return None;
    }
    match tys.kind(body.local(ip.local).ty) {
        TyKind::Int(it) => Some((ip.local, (it.bits(), it.signed()))),
        _ => None,
    }
}

/// `l = l + c`, checked, as its one write inside a loop: the block holding
/// the checked add, that block's no-overflow successor, and `c`.
pub(super) fn increment(
    body: &Body,
    writes: &Writes,
    l: Local,
) -> Option<(usize, BasicBlock, u128)> {
    // `l = copy t` (or `copy pair.0`) for the write that is not the init.
    for &(bi, si) in &writes.assigns[l.index()] {
        let StatementKind::Assign(_, Rvalue::Use(Operand::Copy(src))) =
            &body.blocks[bi].statements[si].kind
        else {
            continue;
        };
        let pair = if src.projection.is_empty() {
            // `t = copy pair.0`, `t` written once.
            let ws = &writes.assigns[src.local.index()];
            if ws.len() != 1 || writes.other[src.local.index()] {
                return None;
            }
            let (tb, ts) = ws[0];
            match &body.blocks[tb].statements[ts].kind {
                StatementKind::Assign(_, Rvalue::Use(Operand::Copy(p))) => p.clone(),
                _ => return None,
            }
        } else {
            src.clone()
        };
        let [ProjElem::Field(FieldIdx(0), _)] = pair.projection.as_slice() else {
            return None;
        };
        let pl = pair.local;
        let ws = &writes.assigns[pl.index()];
        if ws.len() != 1 || writes.other[pl.index()] {
            return None;
        }
        let (cb, cs) = ws[0];
        let block = &body.blocks[cb];
        let StatementKind::Assign(_, Rvalue::CheckedBinaryOp(BinOp::Add, a, b)) =
            &block.statements[cs].kind
        else {
            return None;
        };
        let c = match (a, b) {
            (Operand::Copy(p), Operand::Const(k)) | (Operand::Const(k), Operand::Copy(p))
                if *p == Place::local(l) =>
            {
                match k.kind {
                    ConstKind::Scalar(v) => v,
                    _ => return None,
                }
            }
            _ => return None,
        };
        // The block's switch on the overflow flag, or the goto that
        // `range_bounds::elide_proven_overflow` left of it.
        // A switch on the overflow flag, here or, after `guard_steps`
        // narrowed it to `b == MAX`, in the block that switch leads to.
        let flag_test = |term: &TerminatorKind| match term {
            TerminatorKind::SwitchInt {
                discr: Operand::Copy(f),
                targets,
            } => match targets.values.as_slice() {
                [(0, ok)]
                    if f.local == pl
                        && matches!(f.projection.as_slice(), [ProjElem::Field(FieldIdx(1), _)]) =>
                {
                    Some(*ok)
                }
                _ => None,
            },
            _ => None,
        };
        let narrowed = |term: &TerminatorKind| match term {
            TerminatorKind::SwitchInt {
                discr: Operand::Copy(g),
                targets,
            } if g.projection.is_empty() => match targets.values.as_slice() {
                [(0, ok)] => flag_test(&body.blocks[targets.otherwise.index()].terminator.kind)
                    .filter(|o| o == ok),
                _ => None,
            },
            _ => None,
        };
        let ok = match &block.terminator.kind {
            t @ TerminatorKind::SwitchInt { .. } => flag_test(t).or_else(|| narrowed(t))?,
            TerminatorKind::Goto { target } => *target,
            _ => return None,
        };
        return Some((cb, ok, c));
    }
    None
}

pub(super) fn mask(v: u128, bits: u32) -> u128 {
    if bits >= 128 {
        v
    } else {
        v & ((1u128 << bits) - 1)
    }
}

/// The statements on the chain of single-predecessor blocks that ends at
/// `lp`'s one entry edge, as `(block, statement)`; `None` when the loop
/// has more than one entry edge or the chain enters a loop block.
pub(super) fn entry_chain(
    body: &Body,
    preds: &[Vec<usize>],
    lp: &Loop,
) -> Option<Vec<(usize, usize)>> {
    let outside: Vec<usize> = preds[lp.header]
        .iter()
        .copied()
        .filter(|&p| !lp.blocks[p])
        .collect();
    let [mut b] = outside.as_slice() else {
        return None;
    };
    let mut out = Vec::new();
    for _ in 0..16 {
        if lp.blocks[b] {
            return None;
        }
        out.extend((0..body.blocks[b].statements.len()).map(|s| (b, s)));
        match preds[b].as_slice() {
            [p] if *p != b => b = *p,
            _ => break,
        }
    }
    Some(out)
}

pub(super) fn predecessors(body: &Body) -> Vec<Vec<usize>> {
    let mut preds = vec![Vec::new(); body.blocks.len()];
    for (i, b) in body.blocks.iter().enumerate() {
        for s in b.terminator.kind.successors() {
            preds[s.index()].push(i);
        }
    }
    preds
}

/// The blocks the entry reaches, in reverse postorder.
pub(super) fn reverse_postorder(body: &Body) -> Vec<usize> {
    let n = body.blocks.len();
    let mut order = Vec::with_capacity(n);
    let mut seen = vec![false; n];
    let mut stack = vec![(0usize, 0usize)];
    seen[0] = true;
    while let Some(&mut (b, ref mut k)) = stack.last_mut() {
        let succ = body.blocks[b].terminator.kind.successors();
        if let Some(s) = succ.get(*k) {
            *k += 1;
            let s = s.index();
            if !seen[s] {
                seen[s] = true;
                stack.push((s, 0));
            }
        } else {
            order.push(b);
            stack.pop();
        }
    }
    order.reverse();
    order
}

/// Immediate dominators (Cooper, Harvey and Kennedy); `usize::MAX` for a
/// block the entry does not reach, and the entry is its own.
pub(super) fn dominators(body: &Body, preds: &[Vec<usize>]) -> Vec<usize> {
    let order = reverse_postorder(body);
    let n = body.blocks.len();
    let mut rpo = vec![usize::MAX; n];
    for (i, &b) in order.iter().enumerate() {
        rpo[b] = i;
    }
    let mut idom = vec![usize::MAX; n];
    idom[0] = 0;
    let mut changed = true;
    while changed {
        changed = false;
        for &b in order.iter().skip(1) {
            let mut new = usize::MAX;
            for &p in &preds[b] {
                if idom[p] == usize::MAX {
                    continue;
                }
                new = if new == usize::MAX {
                    p
                } else {
                    let (mut x, mut y) = (p, new);
                    while x != y {
                        while rpo[x] > rpo[y] {
                            x = idom[x];
                        }
                        while rpo[y] > rpo[x] {
                            y = idom[y];
                        }
                    }
                    x
                };
            }
            if new != idom[b] {
                idom[b] = new;
                changed = true;
            }
        }
    }
    idom
}

/// Does `a` dominate `b`?
pub(super) fn dominates(idom: &[usize], a: usize, mut b: usize) -> bool {
    if idom[b] == usize::MAX {
        return false;
    }
    loop {
        if a == b {
            return true;
        }
        if b == 0 {
            return false;
        }
        b = idom[b];
    }
}

/// One loop per header, over all its back edges.
pub(super) fn natural_loops(body: &Body, preds: &[Vec<usize>], idom: &[usize]) -> Vec<Loop> {
    let n = body.blocks.len();
    // A dominator comes first in reverse postorder, so only an edge that
    // goes back in it can be a back edge; walking the dominator tree for
    // every edge is quadratic in a long acyclic body (B-2026-10-21-33).
    let mut rpo = vec![usize::MAX; n];
    for (i, b) in reverse_postorder(body).into_iter().enumerate() {
        rpo[b] = i;
    }
    let mut loops: Vec<Loop> = Vec::new();
    for t in 0..n {
        if idom[t] == usize::MAX {
            continue;
        }
        for h in body.blocks[t].terminator.kind.successors() {
            let h = h.index();
            if rpo[h] > rpo[t] || !dominates(idom, h, t) {
                continue;
            }
            let lp = match loops.iter_mut().find(|l| l.header == h) {
                Some(l) => l,
                None => {
                    let mut blocks = vec![false; n];
                    blocks[h] = true;
                    loops.push(Loop {
                        header: h,
                        blocks,
                        latches: Vec::new(),
                    });
                    loops.last_mut().expect("just pushed")
                }
            };
            lp.latches.push(t);
            let mut work = vec![t];
            while let Some(b) = work.pop() {
                if lp.blocks[b] {
                    continue;
                }
                lp.blocks[b] = true;
                work.extend(preds[b].iter().copied());
            }
        }
    }
    loops
}

#[cfg(test)]
mod tests {
    use crate::mir::lower::build_source;
    use crate::mir::lower::tests::run_source;
    use crate::mir::{
        BinOp, Const, ConstKind, LocalKind, Operand, Rvalue, StatementKind, TerminatorKind,
    };

    /// How many checked adds to `cnt` in `f` lost their overflow branch
    /// (`range_bounds::elide_proven_overflow` takes `i + 1`'s, under
    /// `i < v.len()`, by another argument).
    fn elided(src: &str, f: &str) -> usize {
        elided_of(src, f, "cnt")
    }

    /// [`elided`] for the local named `name`.
    fn elided_of(src: &str, f: &str, name: &str) -> usize {
        let l = build_source(src).unwrap_or_else(|e| panic!("{e}"));
        let body = l
            .program
            .bodies
            .values()
            .find(|b| b.instance.name == f)
            .unwrap_or_else(|| panic!("no body {f}"));
        body.blocks
            .iter()
            .filter(|b| {
                matches!(b.terminator.kind, TerminatorKind::Goto { .. })
                    && b.statements.iter().any(|s| {
                        matches!(
                            &s.kind,
                            StatementKind::Assign(_, Rvalue::CheckedBinaryOp(BinOp::Add, Operand::Copy(x), _))
                                if matches!(&body.locals[x.local.index()].kind,
                                    LocalKind::User { name: n, .. } if n == name)
                        )
                    })
            })
            .count()
    }

    fn count_fn(body: &str) -> String {
        format!(
            "fn count(v: ref Vec[i64]) -> i64 {{\n{body}\n}}\n\
fn main() {{\n    let mut v: Vec[i64] = Vec.new();\n    v.push(1);\n    v.push(2);\n    v.push(3);\n    println(count(v));\n}}\n"
        )
    }

    /// `cnt` counts from zero by one, once per trip of `while i < n`.
    #[test]
    fn mir_counters_guarded_count_drops_its_check() {
        let src = count_fn(
            "    let mut cnt = 0;\n    let mut i = 0;\n    while i < v.len() {\n        if v[i] % 2 == 1 {\n            cnt = cnt + 1;\n        }\n        i = i + 1;\n    }\n    cnt",
        );
        assert_eq!(elided(&src, "count"), 1);
        assert_eq!(run_source(&src).unwrap(), ("2\n".into(), Some(0)));
        // The unconditional form the cases below vary.
        let plain = count_fn(
            "    let mut cnt = 0;\n    let mut i = 0;\n    while i < v.len() {\n        cnt = cnt + 1;\n        i = i + 1;\n    }\n    cnt",
        );
        assert_eq!(elided(&plain, "count"), 1);
        assert_eq!(run_source(&plain).unwrap(), ("3\n".into(), Some(0)));
    }

    /// Each of these breaks one step of the argument, so the check stays.
    #[test]
    fn mir_counters_keeps_the_check_off_the_shape() {
        let cases = [
            // Starts at one: `acc <= trip + 1`.
            "    let mut cnt = 1;\n    let mut i = 0;\n    while i < v.len() {\n        cnt = cnt + 1;\n        i = i + 1;\n    }\n    cnt",
            // Two increments a trip.
            "    let mut cnt = 0;\n    let mut i = 0;\n    while i < v.len() {\n        cnt = cnt + 1;\n        cnt = cnt + 1;\n        i = i + 1;\n    }\n    cnt",
            // A trip that skips the step does not grow `i`.
            "    let mut cnt = 0;\n    let mut i = 0;\n    while i < v.len() {\n        cnt = cnt + 1;\n        if cnt > 100 {\n            i = i + 1;\n        }\n    }\n    cnt",
            // Not reset per entry: the outer loop runs the inner one again.
            "    let mut cnt = 0;\n    let mut k = 0;\n    while k < 3 {\n        let mut i = 0;\n        while i < v.len() {\n            cnt = cnt + 1;\n            i = i + 1;\n        }\n        k = k + 1;\n    }\n    cnt",
            // A negative start.
            "    let mut cnt = 0;\n    let mut i = 0 - 5;\n    while i < v.len() {\n        cnt = cnt + 1;\n        i = i + 1;\n    }\n    cnt",
        ];
        for body in cases {
            assert_eq!(elided(&count_fn(body), "count"), 0, "{body}");
        }
    }

    /// A `while j < n and k < m` walk (B-2026-12-02-262): `j < n` is the
    /// condition's first arm, so `j`'s own `+ 1` and the counts it bounds
    /// (`k`, `cnt`) drop their checks; the same holds with `j < n` second.
    #[test]
    fn mir_counters_and_guard_drops_the_walks_checks() {
        let walk = |cond: &str| {
            count_fn(&format!(
                "    let n = v.len();\n    let m = 2;\n    let mut j = 0;\n    let mut k = 0;\n    let mut cnt = 0;\n    while {cond} {{\n        if v[j] == 9 {{\n            k = k + 1;\n        }} else {{\n            cnt = cnt + 1;\n        }}\n        j = j + 1;\n    }}\n    j * 100 + k * 10 + cnt"
            ))
        };
        for cond in ["j < n and k < m", "k < m and j < n"] {
            let src = walk(cond);
            for name in ["j", "k", "cnt"] {
                assert_eq!(elided_of(&src, "count", name), 1, "{cond}: {name}");
            }
            assert_eq!(
                run_source(&src).unwrap(),
                ("303\n".into(), Some(0)),
                "{cond}"
            );
        }
    }

    /// `j`'s own check stays where `j + 1` may pass the type's maximum.
    #[test]
    fn mir_counters_keeps_the_counters_own_check_off_the_shape() {
        let cases = [
            // `j <= n` lets `j` reach `n`, which may be the maximum (`n` is
            // an element, so no length bounds it): the check narrows to
            // `n == MAX` instead (below). `j` starts at one, so it is no
            // count of `s`'s trips either.
            "    let n = v[0];\n    let mut j = 1;\n    let mut s = 0;\n    while j <= n and s < 5 {\n        s = s + 1;\n        j = j + 1;\n    }\n    j",
            // A step of two can pass the maximum from below `n`.
            "    let n = v[0];\n    let mut j = 0;\n    let mut s = 0;\n    while j < n and s < 5 {\n        s = s + 1;\n        j = j + 2;\n    }\n    j",
        ];
        for body in cases {
            assert_eq!(elided_of(&count_fn(body), "count", "j"), 0, "{body}");
        }
    }

    /// `j`'s own `+ 1` goes wherever every path to it tested `j < n`: in
    /// any arm of an `and` or an `or`, or through `not`. Each is a shape
    /// LLVM 22's IndVarSimplify miscompiled while the check stayed
    /// (B-2026-12-02-262 and its remainder).
    #[test]
    fn mir_counters_own_step_under_any_arm_drops_its_check() {
        let walk = |lp: &str| {
            count_fn(&format!(
                "    let n = v.len();\n    let m = 2;\n    let go = n > 1;\n    let mut j = 0;\n    let mut k = 0;\n{lp}\n    j * 10 + k"
            ))
        };
        let body = "        if v[j] == 9 {\n            k = k + 1;\n        }\n        j = j + 1;";
        let loops = [
            format!("    while j < n and go and k < m {{\n{body}\n    }}"),
            format!("    while k < m and j < n and go {{\n{body}\n    }}"),
            format!("    while go and k < m and j < n {{\n{body}\n    }}"),
            format!("    while not (j >= n) and k < m {{\n{body}\n    }}"),
            format!("    while n > j and k < m {{\n{body}\n    }}"),
            format!("    loop {{\n        if j >= n or k >= m {{\n            break;\n        }}\n{body}\n    }}"),
            format!("    loop {{\n        if not go or k >= m or j >= n {{\n            break;\n        }}\n{body}\n    }}"),
        ];
        for lp in &loops {
            let src = walk(lp);
            assert_eq!(elided_of(&src, "count", "j"), 1, "{lp}");
            assert_eq!(run_source(&src).unwrap(), ("30\n".into(), Some(0)), "{lp}");
        }
        // A write of `j` between the test and the step keeps the check.
        let src = walk(&format!(
            "    while j < n and k < m {{\n        j = j + v[0];\n{body}\n    }}"
        ));
        assert_eq!(elided_of(&src, "count", "j"), 0);
    }

    /// Under `j <= n` the step overflows only when `n` is the maximum, so
    /// its check narrows to `n == MAX`, and still traps there.
    #[test]
    fn mir_counters_le_step_checks_only_the_maximum() {
        let src = |start: &str| {
            format!(
                "fn top(n: i64, s0: i64) -> i64 {{\n    let mut j = s0;\n    let mut s = 0;\n    while j <= n and s < 5 {{\n        s = s + 1;\n        j = j + 1;\n    }}\n    j\n}}\nfn main() {{\n    println(top({start}));\n}}\n"
            )
        };
        let narrowed = |src: &str| {
            let l = build_source(src).unwrap_or_else(|e| panic!("{e}"));
            let body = l
                .program
                .bodies
                .values()
                .find(|b| b.instance.name == "top")
                .unwrap();
            body.blocks
                .iter()
                .filter(|b| {
                    b.statements.iter().any(|s| {
                        matches!(
                            &s.kind,
                            StatementKind::Assign(_, Rvalue::BinaryOp(BinOp::Eq, Operand::Copy(_), Operand::Const(Const {
                                kind: ConstKind::Scalar(v),
                                ..
                            }))) if *v == i64::MAX as u128
                        )
                    })
                })
                .count()
        };
        let small = src("3, 0");
        assert_eq!(narrowed(&small), 1);
        assert_eq!(run_source(&small).unwrap(), ("4\n".into(), Some(0)));
        let (out, code) = run_source(&src("9223372036854775807, 9223372036854775806")).unwrap();
        assert_eq!(out, "");
        assert_ne!(code, Some(0));
    }
}
