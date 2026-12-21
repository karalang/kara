//! Recognize a guarded integer arg-min scan on a shared vector reference.
//! Only a side-effect-free loop with an unmodified checked fallback
//! qualifies. Local identities and the loop's branch order are not fixed.
//!
//! The guard is `0 <= first < end <= len(vector)` and `end <= i64::MAX / 2`.
//! On its first trip the candidate equals the counter. Afterwards it is
//! either unchanged or set to the previous trip's counter, which keeps
//! `first <= best < current < end`. Hence both indexes are valid and
//! the eager multiplication by two, the midpoint sum, each subtraction,
//! and each signed absolute value cannot panic. No other computation or
//! side effect may be skipped.
//!
//! Symbolic trials cover the three relative orders of the loaded elements
//! and both strict distance outcomes. Only the original arg-min update
//! may survive each trip, and scratch locals must not be observed outside
//! the loop.

use super::counters::{dominators, natural_loops, predecessors};
use super::guard_bounds::{fn_name, frozen};
use super::rc_pairs::{statement_mentions, terminator_mentions};
use super::syntax::*;
use super::ty::{IntTy, IntrinsicTy, TyInterner, TyKind};

pub(crate) struct Scan {
    pub entry: usize,
    pub header: usize,
    pub exit: usize,
    pub first: Local,
    pub end: Local,
    pub best: Local,
    pub vector: Local,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Index {
    Current,
    Best,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Val {
    Number(u128),
    First,
    End,
    Vector,
    Unit,
    Index(Index),
    Advanced,
    Twice(Index),
    Center,
    Offset(Index),
    Distance(Index),
    CheckedTwice(Index),
    CheckedCenter,
    CheckedOffset(Index),
    ItemRef(Index),
    Item(Index),
}

#[derive(Clone, Copy)]
struct Trial {
    in_range: bool,
    less: bool,
    equal: bool,
    closer: bool,
}

struct Trace<'a> {
    body: &'a Body,
    tys: &'a TyInterner,
    values: Vec<Option<Val>>,
    touched: Vec<bool>,
    trial: Trial,
    counter: Local,
    best: Local,
    vector: Local,
}
impl Trace<'_> {
    fn put(&mut self, dst: &Place, v: Val) -> Option<()> {
        let n = dst.local.index();
        if !dst.projection.is_empty() || n <= self.body.arg_count {
            return None;
        }
        let ty = self.tys.kind(self.body.local(dst.local).ty);
        if dst.local == self.best && !matches!(v, Val::Index(Index::Current))
            || dst.local == self.counter && v != Val::Advanced
        {
            return None;
        }
        if matches!(
            v,
            Val::Twice(_) | Val::Center | Val::Offset(_) | Val::Distance(_) | Val::Advanced
        ) && ty != TyKind::Int(IntTy::I64)
        {
            return None;
        }
        if matches!(
            v,
            Val::CheckedTwice(_) | Val::CheckedCenter | Val::CheckedOffset(_)
        ) && !matches!(ty, TyKind::Tuple(ref fields) if matches!(fields.as_slice(), [value, flag]
                if self.tys.kind(*value) == TyKind::Int(IntTy::I64) && self.tys.kind(*flag) == TyKind::Bool))
        {
            return None;
        }
        self.values[n] = Some(v);
        self.touched[n] = true;
        Some(())
    }

    fn read(&self, o: &Operand) -> Option<Val> {
        let (Operand::Copy(p) | Operand::Move(p)) = o else {
            let Operand::Const(c) = o else { return None };
            return match &c.kind {
                ConstKind::Scalar(n) => Some(Val::Number(*n)),
                ConstKind::Unit => Some(Val::Unit),
                _ => None,
            };
        };
        let v = self.values[p.local.index()]?;
        match (p.projection.as_slice(), v) {
            ([], _) => Some(v),
            ([ProjElem::Deref], Val::ItemRef(i)) => Some(Val::Item(i)),
            ([ProjElem::Field(FieldIdx(0), _)], Val::CheckedTwice(i)) => Some(Val::Twice(i)),
            ([ProjElem::Field(FieldIdx(0), _)], Val::CheckedCenter) => Some(Val::Center),
            ([ProjElem::Field(FieldIdx(0), _)], Val::CheckedOffset(i)) => Some(Val::Offset(i)),
            (
                [ProjElem::Field(FieldIdx(1), _)],
                Val::CheckedTwice(_) | Val::CheckedCenter | Val::CheckedOffset(_),
            ) => Some(Val::Number(0)),
            _ => None,
        }
    }

    fn compute(&self, rv: &Rvalue) -> Option<Val> {
        use self::Index::{Best, Current};
        use BinOp::*;
        use Val::{Index as At, *};
        let bit = |p| Some(Number(u128::from(p)));
        match rv {
            Rvalue::Use(x) => self.read(x),
            Rvalue::Ref(BorrowKind::Shared, p)
                if p.local == self.vector
                    && matches!(p.projection.as_slice(), [ProjElem::Deref]) =>
            {
                Some(Vector)
            }
            Rvalue::Cast(CastKind::IntToInt, x, ty)
                if self.tys.kind(*ty) == TyKind::Int(IntTy::U64) =>
            {
                let v = self.read(x)?;
                matches!(v, At(_)).then_some(v)
            }
            Rvalue::CheckedBinaryOp(op, a, b) => match (op, self.read(a)?, self.read(b)?) {
                (Mul, Number(2), At(i)) | (Mul, At(i), Number(2)) => Some(CheckedTwice(i)),
                (Add, First, End) | (Add, End, First) => Some(CheckedCenter),
                (Sub, Twice(i), Center) => Some(CheckedOffset(i)),
                _ => None,
            },
            Rvalue::BinaryOp(op, a, b) => match (op, self.read(a)?, self.read(b)?) {
                (Lt, At(Current), End) => bit(self.trial.in_range),
                (Add, At(Current), Number(1)) => Some(Advanced),
                (Lt, Item(Current), Item(Best)) => bit(self.trial.less),
                (Eq, Item(Current), Item(Best)) | (Eq, Item(Best), Item(Current)) => {
                    bit(self.trial.equal)
                }
                (Lt, Distance(Current), Distance(Best)) => bit(self.trial.closer),
                _ => None,
            },
            _ => None,
        }
    }

    fn step(
        &mut self,
        bb: usize,
        is_builtin: &impl Fn(&str) -> bool,
        ascending: bool,
    ) -> Option<usize> {
        let b = &self.body.blocks[bb];
        for s in &b.statements {
            match &s.kind {
                StatementKind::Assign(p, rv) => self.put(p, self.compute(rv)?)?,
                StatementKind::StorageLive(l) | StatementKind::StorageDead(l)
                    if l.index() > self.body.arg_count && *l != self.counter && *l != self.best =>
                {
                    self.values[l.index()] = None;
                    self.touched[l.index()] = true;
                }
                StatementKind::Nop => (),
                _ => return None,
            }
        }
        match &b.terminator.kind {
            TerminatorKind::Goto { target } => Some(target.index()),
            TerminatorKind::SwitchInt { discr, targets } => {
                let [(_, zero)] = targets.values.as_slice() else {
                    return None;
                };
                if targets.values[0].0 != 0 {
                    return None;
                }
                let Val::Number(n) = self.read(discr)? else {
                    return None;
                };
                if n == 0 {
                    Some(zero.index())
                } else if n == 1 {
                    Some(targets.otherwise.index())
                } else {
                    None
                }
            }
            TerminatorKind::Call {
                func,
                args,
                destination,
                target: Some(dst),
                ..
            } if ascending => {
                let n = fn_name(func)?;
                if !is_builtin(n) {
                    return None;
                }
                let v = match (n, args.as_slice()) {
                    ("i64.abs", [a]) => {
                        let Val::Offset(i) = self.read(a)? else {
                            return None;
                        };
                        Val::Distance(i)
                    }
                    ("Vec[i32].index", [v, i]) => {
                        if self.read(v)? != Val::Vector {
                            return None;
                        }
                        let Val::Index(i) = self.read(i)? else {
                            return None;
                        };
                        Val::ItemRef(i)
                    }
                    _ => return None,
                };
                self.put(destination, v)?;
                Some(dst.index())
            }
            _ => None,
        }
    }
}

fn shared_vector(body: &Body, tys: &TyInterner, l: Local) -> bool {
    let TyKind::Ref(v) = tys.kind(body.local(l).ty) else {
        return false;
    };
    let TyKind::Intrinsic(IntrinsicTy::Vec(elem)) = tys.kind(v) else {
        return false;
    };
    tys.kind(elem) == TyKind::Int(IntTy::I32)
        && frozen(
            body,
            tys,
            &Place {
                local: l,
                projection: vec![ProjElem::Deref],
            },
        )
}

fn ty_is(body: &Body, tys: &TyInterner, l: Local, t: IntTy) -> bool {
    tys.kind(body.local(l).ty) == TyKind::Int(t)
}

/// Collect at most one candidate. Bound work for very large bodies. A
/// loop's deleted temporaries must not appear outside that loop, including
/// in its preheader; the only live-out we reproduce is the incumbent.
pub(crate) fn find(
    body: &Body,
    tys: &TyInterner,
    is_builtin: impl Fn(&str) -> bool,
) -> Option<Scan> {
    if body.suspends || body.blocks.len() > 192 || body.blocks.len() < 5 || body.locals.len() > 192
    {
        return None;
    }
    if !body.blocks.iter().any(|b| {
        matches!(&b.terminator.kind, TerminatorKind::Call { func, .. } if fn_name(func) == Some("i64.abs"))
    }) {
        return None;
    }
    let mut vectors = (1..=body.arg_count)
        .map(|i| Local(i as u32))
        .filter(|&l| shared_vector(body, tys, l));
    let vector = vectors.next()?;
    if vectors.next().is_some() {
        return None;
    }
    let preds = predecessors(body);
    let dom = dominators(body, &preds);
    for lp in natural_loops(body, &preds, &dom) {
        if let Some(scan) = recognize(body, tys, &preds, &lp, vector, &is_builtin) {
            return Some(scan);
        }
    }
    None
}

fn recognize(
    body: &Body,
    tys: &TyInterner,
    preds: &[Vec<usize>],
    lp: &super::counters::Loop,
    vector: Local,
    is_builtin: &impl Fn(&str) -> bool,
) -> Option<Scan> {
    let mut entries = preds[lp.header].iter().copied().filter(|&b| !lp.blocks[b]);
    let entry = entries.next()?;
    if entries.next().is_some()
        || lp.latches.len() != 1
        || !matches!(body.blocks[entry].terminator.kind, TerminatorKind::Goto { target } if target.index() == lp.header)
    {
        return None;
    }
    let header = &body.blocks[lp.header];
    let [only] = header.statements.as_slice() else {
        return None;
    };
    let StatementKind::Assign(
        flag,
        Rvalue::BinaryOp(BinOp::Lt, Operand::Copy(i), Operand::Copy(upper)),
    ) = &only.kind
    else {
        return None;
    };
    if ![flag, i, upper]
        .iter()
        .all(|p| p.projection.is_empty() && p.local.index() > body.arg_count)
        || ![i, upper]
            .iter()
            .all(|p| ty_is(body, tys, p.local, IntTy::I64))
    {
        return None;
    }
    let TerminatorKind::SwitchInt {
        discr: Operand::Copy(d),
        targets,
    } = &header.terminator.kind
    else {
        return None;
    };
    let [(0, out)] = targets.values.as_slice() else {
        return None;
    };
    if d != flag || lp.blocks[out.index()] || !lp.blocks[targets.otherwise.index()] {
        return None;
    }

    // Identify the range endpoints from preheader copies of stable signed
    // parameters. The incumbent must be the only other copy of the start.
    let mut copies = Vec::new();
    for s in &body.blocks[entry].statements {
        match &s.kind {
            StatementKind::Assign(dst, Rvalue::Use(Operand::Copy(src)))
                if dst.projection.is_empty()
                    && src.projection.is_empty()
                    && (1..=body.arg_count).contains(&src.local.index())
                    && dst.local.index() > body.arg_count
                    && ty_is(body, tys, dst.local, IntTy::I64)
                    && ty_is(body, tys, src.local, IntTy::I64) =>
            {
                copies.push((dst.local, src.local))
            }
            StatementKind::StorageLive(_) | StatementKind::Nop => (),
            _ => return None,
        }
    }
    let first = copies.iter().find(|(l, _)| *l == i.local)?.1;
    let end = copies.iter().find(|(l, _)| *l == upper.local)?.1;
    let mut candidates = copies
        .iter()
        .filter(|(l, p)| *l != i.local && *l != upper.local && *p == first);
    let best = candidates.next()?.0;
    if copies.len() != 3 || first == end || candidates.next().is_some() {
        return None;
    }
    // Absence of any lifetime escape of the local index variable. Ref uses
    // inside the replaced loop are checked by symbolic evaluation below.
    let mut changed = vec![false; body.locals.len()];
    let mut reached = vec![false; body.blocks.len()];
    for (in_range, less, equal, closer) in [
        (false, false, false, false),
        (true, true, false, false),
        (true, true, false, true),
        (true, false, true, false),
        (true, false, true, true),
        (true, false, false, false),
        (true, false, false, true),
    ] {
        let mut state = Trace {
            body,
            tys,
            values: vec![None; body.locals.len()],
            touched: vec![false; body.locals.len()],
            trial: Trial {
                in_range,
                less,
                equal,
                closer,
            },
            counter: i.local,
            best,
            vector,
        };
        for (loc, v) in [
            (i.local, Val::Index(Index::Current)),
            (best, Val::Index(Index::Best)),
            (first, Val::First),
            (end, Val::End),
            (upper.local, Val::End),
            (vector, Val::Vector),
        ] {
            state.values[loc.index()] = Some(v);
        }
        let mut b = lp.header;
        let mut done = false;
        for _ in 0..40 {
            if !lp.blocks[b] {
                return None;
            }
            reached[b] = true;
            b = state.step(b, is_builtin, in_range)?;
            if b == lp.header || b == out.index() {
                let take = less || (equal && closer);
                if in_range != (b == lp.header)
                    || state.values[i.local.index()]
                        != Some(if in_range {
                            Val::Advanced
                        } else {
                            Val::Index(Index::Current)
                        })
                    || state.values[best.index()]
                        != Some(Val::Index(if take { Index::Current } else { Index::Best }))
                {
                    return None;
                }
                done = true;
                break;
            }
        }
        if !done
            || state.values[upper.local.index()] != Some(Val::End)
            || state.touched[upper.local.index()]
        {
            return None;
        }
        for (ch, t) in changed.iter_mut().zip(state.touched) {
            *ch |= t;
        }
    }
    if reached != lp.blocks {
        return None;
    }
    changed[best.index()] = false;
    for (slot, ch) in changed.into_iter().enumerate() {
        if !ch {
            continue;
        }
        let l = Local(slot as u32);
        if body.blocks.iter().enumerate().any(|(block, data)| {
            if lp.blocks[block] {
                return false;
            }
            data.statements.iter().any(|s| {
                !matches!(s.kind, StatementKind::StorageLive(_) | StatementKind::StorageDead(_))
                    && !(block == entry
                        && matches!(&s.kind, StatementKind::Assign(p, _) if p.local == l && l == i.local))
                    && statement_mentions(&s.kind, l)
            }) || terminator_mentions(&data.terminator.kind, l)
        }) {
            return None;
        }
    }
    Some(Scan {
        entry,
        header: lp.header,
        exit: out.index(),
        first,
        end,
        best,
        vector,
    })
}
