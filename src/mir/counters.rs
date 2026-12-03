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
//! `i`'s own check stays when its step is above one, so an out-of-range
//! step still traps; a step of one from below `bound <= MAX` cannot pass
//! `MAX`, and that check goes too. The guard may also be one arm of a
//! short-circuit `and` (`while i < n and k < m`), whose false side leaves
//! through the condition's flag (B-2026-12-02-262).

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
    for (bb, ok) in dead {
        body.blocks[bb].terminator.kind = TerminatorKind::Goto { target: ok };
    }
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
        // `i`'s own `+ 1`: `i < bound <= MAX` held when the trip passed
        // `g`, and nothing writes `i` between, so `i + 1 <= MAX`. The
        // check is also what LLVM 22's IndVarSimplify miscounts: its
        // exit, taken at `MAX`, made `optimizeLoopExits` fold a
        // `j < n and k < m` loop's `j < n` exit to "never" (llvm-project
        // #181171, fixed in LLVM 23; B-2026-12-02-262).
        if let Some((cb, ok, c)) = increment(body, writes, i) {
            if mask(c, bits) == 1 && once_per_trip(cb) && g != cb && dominates(idom, g, cb) {
                out.push((cb, ok));
            }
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
        let ok = match &block.terminator.kind {
            TerminatorKind::SwitchInt {
                discr: Operand::Copy(f),
                targets,
            } => {
                let [(0, ok)] = targets.values.as_slice() else {
                    return None;
                };
                if f.local != pl
                    || !matches!(f.projection.as_slice(), [ProjElem::Field(FieldIdx(1), _)])
                {
                    return None;
                }
                *ok
            }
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
    use crate::mir::{BinOp, LocalKind, Operand, Rvalue, StatementKind, TerminatorKind};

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
            // an element, so no length bounds it). `j` starts at one, so
            // it is no count of `s`'s trips either.
            "    let n = v[0];\n    let mut j = 1;\n    let mut s = 0;\n    while j <= n and s < 5 {\n        s = s + 1;\n        j = j + 1;\n    }\n    j",
            // A step of two can pass the maximum from below `n`.
            "    let n = v[0];\n    let mut j = 0;\n    let mut s = 0;\n    while j < n and s < 5 {\n        s = s + 1;\n        j = j + 2;\n    }\n    j",
        ];
        for body in cases {
            assert_eq!(elided_of(&count_fn(body), "count", "j"), 0, "{body}");
        }
    }
}
