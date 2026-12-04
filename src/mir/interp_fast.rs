//! The interpreter's decoded form of a body: each block's common steps
//! (scalar copies, integer arithmetic and casts, comparisons, switches,
//! reborrows, reads through a reference, `Vec` indexing) worked out once,
//! so running them does not walk the MIR or ask the type interner again.
//!
//! A decoded step does only what the general step it stands for would do
//! on its happy path. Anything else (an uninitialized read, an overflow, an
//! index out of bounds, a value of an unexpected shape) is left to the
//! general step, which runs from scratch and reports exactly what it always
//! did: a decoded step changes nothing until it knows it can finish.

use super::*;

/// Where a scalar operand is read from.
#[derive(Clone, Copy)]
pub(super) enum Src {
    /// A bare local; `true` when the operand moves it.
    Local(u32, bool),
    /// A scalar field of a local aggregate, copied.
    Field(u32, u32),
    /// What a local reference points at, copied.
    Deref(u32),
    /// A scalar field of the tuple, struct or closure environment a local
    /// reference points at, copied: `(*l).f` (B-2026-11-03-9).
    DerefField(u32, u32),
    /// What a reference held in such a field points at, copied:
    /// `*(*l).f`, a closure's capture by reference.
    DerefFieldDeref(u32, u32),
    /// A constant, worked out when the body was decoded.
    Const(Scalar),
}

/// A plain value: nothing to drop, copied by bits.
#[derive(Clone, Copy)]
pub(super) enum Scalar {
    Int(i128),
    Bool(bool),
    Char(char),
    Unit,
}

impl Scalar {
    #[inline(always)]
    fn of(v: &Value) -> Option<Scalar> {
        Some(match *v {
            Value::Int(i) => Scalar::Int(i),
            Value::Bool(b) => Scalar::Bool(b),
            Value::Char(c) => Scalar::Char(c),
            Value::Unit => Scalar::Unit,
            _ => return None,
        })
    }

    #[inline(always)]
    fn value(self) -> Value {
        match self {
            Scalar::Int(i) => Value::Int(i),
            Scalar::Bool(b) => Value::Bool(b),
            Scalar::Char(c) => Value::Char(c),
            Scalar::Unit => Value::Unit,
        }
    }
}

/// An argument of a decoded call.
pub(super) enum Arg {
    Scalar(Src),
    /// `copy (*l)`, a tuple of scalars behind a local reference.
    DerefTuple(u32),
    /// A bare local of a reference type; `true` when it is moved.
    Ref(u32, bool),
    /// A bare local holding a tuple of scalars, copied (`false`) or moved.
    Tuple(u32, bool),
    /// `move l` of a bare local of any other type, wholly initialized.
    Move(u32),
}

/// One statement, decoded.
pub(super) enum Op {
    /// `dst = src`, a scalar into a scalar local.
    Use { dst: u32, src: Src },
    /// `dst = a op b` on integers of type `int`.
    Int {
        dst: u32,
        op: BinOp,
        a: Src,
        b: Src,
        int: IntTy,
    },
    /// `dst = Checked(a op b)`: the pair of the result and its overflow.
    Checked {
        dst: u32,
        op: BinOp,
        a: Src,
        b: Src,
        int: IntTy,
    },
    /// `dst = src as int`, an integer resize.
    IntCast { dst: u32, src: Src, int: IntTy },
    /// `dst = &(*src)` or `dst = &mut (*src)`: the reference `src` holds,
    /// again.
    Reborrow { dst: u32, src: u32 },
    /// `dst = !src` on a `bool` (`int` is `None`) or an integer, or
    /// `dst = -src` on an integer.
    Unary {
        dst: u32,
        op: UnOp,
        src: Src,
        int: Option<IntTy>,
    },
    /// `dst = (a, b, ..)`, a tuple of scalars.
    Tuple { dst: u32, parts: Box<[Src]> },
    /// `dst = &src` or `dst = &mut src`, a bare local.
    RefLocal { dst: u32, src: u32 },
    /// `(*dst) = src`: a scalar stored through a local reference.
    Store { dst: u32, src: Src },
    /// The forms above whose operands are copied locals or constants,
    /// read without going through [`Src`].
    CopyLocal { dst: u32, src: u32 },
    IntLL {
        dst: u32,
        op: BinOp,
        a: u32,
        b: u32,
        int: IntTy,
    },
    IntLC {
        dst: u32,
        op: BinOp,
        a: u32,
        b: i128,
        int: IntTy,
    },
    CheckedLL {
        dst: u32,
        op: BinOp,
        a: u32,
        b: u32,
        int: IntTy,
    },
    CheckedLC {
        dst: u32,
        op: BinOp,
        a: u32,
        b: i128,
        int: IntTy,
    },
    /// A checked step its block's [`Term::Checked`] does, together with
    /// the switch on its overflow flag (B-2026-10-14-3).
    Fused,
    /// `dst = copy pair.0` at the head of a [`Term::Checked`]'s
    /// no-overflow block: the terminator has stored `dst` already and left
    /// `pair` uninitialized, so there is nothing to do unless `pair` holds
    /// a pair (the general steps ran instead).
    FromPair { dst: u32, pair: u32 },
    /// `StorageLive(l)`.
    Live(u32),
    /// `StorageDead(l)` of a scalar local, which owns nothing.
    DeadPlain(u32),
    /// `StorageDead(l)` of a local of a type that owns nothing to drop: a
    /// reference, or an enum of them (B-2026-11-03-9).
    DeadNoDrop(u32),
    /// `(*dst).field = src`: a scalar stored in a field of the tuple or
    /// struct a local reference points at.
    StoreField { dst: u32, field: u32, src: Src },
    /// `dst = &(*src).field` (or `&mut`): a reference to a field of what a
    /// local reference points at.
    RefField { dst: u32, src: u32, field: u32 },
    /// `dst = &(*(*src).field)`: the reference held in that field, again.
    RefFieldDeref { dst: u32, src: u32, field: u32 },
    /// `dst = discriminant(src)` of an enum local held in place.
    Discr { dst: u32, src: u32 },
    /// `dst = discriminant((*src))`: of the enum a local reference points
    /// at, as `match self.cur { .. }` reads it in an adaptor's `next`.
    DiscrDeref { dst: u32, src: u32 },
    /// `dst = &((*src) as variant).field` (or `&mut`): a reference into
    /// the payload of the enum a local reference points at, which a
    /// `match` on a `mut ref` scrutinee binds (B-2026-11-14-62).
    RefVariantField {
        dst: u32,
        src: u32,
        variant: u32,
        field: u32,
    },
    /// `dst = copy (src as variant).field`, a scalar or a reference.
    VariantField {
        dst: u32,
        src: u32,
        variant: u32,
        field: u32,
    },
    /// `dst = Enum.variant { parts.. }` (`variant` is `Some`) or
    /// `dst = Struct { parts.. }` (`None`), into a local whose type owns
    /// nothing to drop.
    Adt {
        dst: u32,
        variant: Option<u32>,
        parts: Box<[Arg]>,
    },
    /// `dst = copy src` (or `move`) of a local whose type owns nothing to
    /// drop: an enum or aggregate of scalars and references.
    CopyNoDrop { dst: u32, src: u32, moved: bool },
    /// `dst = copy src as int (BoolToInt)`.
    BoolToInt { dst: u32, src: Src },
    /// `StorageDead(l)` of a local that can own a value: done here when
    /// it holds none (it was moved out or dropped), as it nearly always
    /// does.
    DeadIfEmpty(u32),
    /// `dst = &src.field` (or `&mut`): a reference to a field of a tuple,
    /// struct or closure environment held in the local itself.
    RefLocalField { dst: u32, src: u32, field: u32 },
    /// `dst = move src` of bare locals of a type that can own a value,
    /// into a `dst` that holds none.
    MoveLocal { dst: u32, src: u32 },
    /// `dst = move (src as variant).field` into a `dst` that holds none.
    MoveVariantField {
        dst: u32,
        src: u32,
        variant: u32,
        field: u32,
    },
    /// [`Op::Adt`] into a local whose type can own a value, which must
    /// hold none.
    AdtOwned {
        dst: u32,
        variant: Option<u32>,
        parts: Box<[Arg]>,
    },
    /// `(*dst).field = move src`: a value that can own something stored
    /// in a field, holding none, of the tuple or struct a local reference
    /// points at.
    StoreFieldMove { dst: u32, field: u32, src: u32 },
    /// Run the general statement.
    General,
}

/// A block's terminator, decoded.
pub(super) enum Term {
    Goto(BasicBlock),
    /// `return`: the frame finishes.
    Return,
    /// `switchInt` on a scalar: an integer of type `int`, a `bool` or a
    /// `char` (`int` is `None` for the last two).
    Switch {
        src: Src,
        int: Option<IntTy>,
    },
    /// `switchInt(copy l)` on a `bool` local.
    SwitchBool(u32),
    /// `switchInt(copy l.1)`: a checked step's overflow flag.
    SwitchFlag(u32),
    /// `dst = Vec[T].index(recv, index) -> target` (or `index_mut`), where
    /// `recv` is a bare local reference; `true` when it is moved.
    VecIndex {
        dst: u32,
        recv: u32,
        moved: bool,
        index: Src,
        target: BasicBlock,
    },
    /// `pair = Checked(a op b); switchInt(copy pair.1) -> [0: ok, ..]`
    /// where `ok` starts with `dst = copy pair.0` and nothing else names
    /// `pair`: the result goes straight to `dst`, with no pair made. An
    /// overflow, or anything else off the happy path, runs the block's last
    /// statement (the checked step) and its terminator the general way.
    Checked {
        dst: u32,
        pair: u32,
        op: BinOp,
        a: Src,
        b: Src,
        int: IntTy,
        ok: BasicBlock,
    },
    /// `dst = f(args..) -> target` of a function with a body, whose result
    /// owns nothing to drop: `callee` indexes [`Interp::fast_callees`].
    /// Arguments that cannot be read the quick way leave the call to the
    /// general terminator.
    Call {
        callee: u32,
        args: Box<[Arg]>,
        dst: u32,
        target: BasicBlock,
    },
    /// `dst = (copy f)(args..) -> target`, a call through a reference to
    /// an erased function value (an adaptor's `(self.pred)(x)`), whose
    /// result owns nothing to drop (B-2026-11-03-9). Anything but a closure
    /// with a body that borrows its environment is left to the general
    /// terminator.
    CallErased {
        f: u32,
        args: Box<[Arg]>,
        dst: u32,
        target: BasicBlock,
    },
    /// `dst = {int}.wrapping_add(a, b) -> target` (or `wrapping_sub`,
    /// `wrapping_mul`) on scalar operands: the library native's
    /// arithmetic without its dispatch by name, which cost more than the
    /// rest of an iterator's `count` step (B-2026-11-14-62).
    WrapInt {
        dst: u32,
        op: BinOp,
        a: Src,
        b: Src,
        int: IntTy,
        target: BasicBlock,
    },
    /// `dst = {int}.max(a, b) -> target` and the other scalar natives
    /// [`ScalarNat`] names, on scalar operands: the native's arithmetic
    /// without its dispatch by name, which cost several times the
    /// arithmetic on every call (B-2026-12-04-59). `b` is `None` for the
    /// one-operand natives; `int` is the receiver's type (`None` for a
    /// `char`).
    ScalarNat {
        dst: u32,
        op: ScalarNat,
        a: Src,
        b: Option<Src>,
        int: Option<IntTy>,
        target: BasicBlock,
    },
    /// `dst = Vec[T].len(recv) -> target`, where `recv` is a bare local
    /// reference (`true` when it is moved): the count, without the
    /// native's dispatch by name (B-2026-12-04-59).
    VecLen {
        dst: u32,
        recv: u32,
        moved: bool,
        target: BasicBlock,
    },
    /// `dst = String.len(recv)` or `dst = String.char_at_byte(recv, at)`
    /// (or `ascii_at_byte`, or the same of a `str`), where `recv` is a
    /// bare local: a `chars()` cursor's step and its bound, read in place
    /// (B-2026-12-04-59). `at` is `None` for `len`.
    Text {
        dst: u32,
        recv: u32,
        moved: bool,
        at: Option<Src>,
        target: BasicBlock,
    },
    /// `dst = Range[{int}].next(recv) -> target`, the library body
    /// (`if self.start >= self.end { return None; } ...`) run in place:
    /// with the counting `for` loop's step, it is most of what an
    /// iterator chain over a range does per item (B-2026-11-14-62).
    RangeNext {
        dst: u32,
        recv: u32,
        moved: bool,
        int: IntTy,
        target: BasicBlock,
        some: u32,
        none: u32,
    },
    /// `dst = Vec[T].get(recv, index) -> target` with an `Option[ref T]`
    /// result whose variants are `some` and `none`: a reference to the
    /// element, or `None`.
    VecGet {
        dst: u32,
        recv: u32,
        moved: bool,
        index: Src,
        target: BasicBlock,
        some: u32,
        none: u32,
    },
    /// A call of a library function with no body, whose result has type
    /// `ret`: run without looking the name up among the bodies.
    Native {
        ret: Ty,
    },
    General,
}

/// A scalar library native [`Term::ScalarNat`] runs in place.
#[derive(Clone, Copy)]
pub(super) enum ScalarNat {
    /// `{int}.max` / `{int}.min`, of two operands of the receiver's type.
    Max,
    Min,
    /// `{int}.abs` of a signed type up to 64 bits; the overflow of its
    /// `MIN` is left to the general call, which reports it.
    Abs,
    /// `{int}.count_ones`, of the receiver's bits within its width.
    CountOnes,
    /// `char.len_utf8`.
    LenUtf8,
}

pub(super) struct Block {
    pub(super) ops: Vec<Op>,
    pub(super) term: Term,
}

/// A body decoded for [`Interp::run_body`]: its blocks, and the locals
/// after `_0` whose type can own something to drop, the only ones
/// [`Interp::finish_frame`] has to look at.
pub(super) struct Decoded {
    pub(super) blocks: Vec<Block>,
    pub(super) droppable: std::rc::Rc<[usize]>,
}

/// An integer operation, as [`int_binop_of`] does it, with the 64-bit
/// types' arithmetic in the machine's own width; `None` for an error.
#[inline(always)]
fn int_op(op: BinOp, x: i128, y: i128, int: IntTy) -> Option<(Value, bool)> {
    use BinOp::*;
    let bits = |r: i128| Some((Value::Int(r), false));
    match (int, op) {
        (_, Eq) => Some((Value::Bool(x == y), false)),
        (_, Ne) => Some((Value::Bool(x != y), false)),
        (IntTy::U128, _) => int_binop_of(op, x, y, Some(int)).ok(),
        (_, Lt) => Some((Value::Bool(x < y), false)),
        (_, Le) => Some((Value::Bool(x <= y), false)),
        (_, Gt) => Some((Value::Bool(x > y), false)),
        (_, Ge) => Some((Value::Bool(x >= y), false)),
        // Two values of the type combine bit by bit into another.
        (_, BitAnd) => bits(x & y),
        (_, BitOr) => bits(x | y),
        (_, BitXor) => bits(x ^ y),
        (IntTy::I64 | IntTy::Isize, Add | Sub | Mul) => {
            let (a, b) = (x as i64, y as i64);
            let (r, of) = match op {
                Add => a.overflowing_add(b),
                Sub => a.overflowing_sub(b),
                _ => a.overflowing_mul(b),
            };
            Some((Value::Int(r as i128), of))
        }
        (IntTy::U64 | IntTy::Usize, Add | Sub | Mul) => {
            let (a, b) = (x as u64, y as u64);
            let (r, of) = match op {
                Add => a.overflowing_add(b),
                Sub => a.overflowing_sub(b),
                _ => a.overflowing_mul(b),
            };
            Some((Value::Int(r as i128), of))
        }
        _ => int_binop_of(op, x, y, Some(int)).ok(),
    }
}

/// `op` with its operands read straight from the frame when they are
/// copied locals or integer constants.
fn specialize(op: Op) -> Op {
    match op {
        Op::Use {
            dst,
            src: Src::Local(src, false),
        } => Op::CopyLocal { dst, src },
        Op::Int {
            dst,
            op,
            a: Src::Local(a, false),
            b: Src::Local(b, false),
            int,
        } => Op::IntLL { dst, op, a, b, int },
        Op::Int {
            dst,
            op,
            a: Src::Local(a, false),
            b: Src::Const(Scalar::Int(b)),
            int,
        } => Op::IntLC { dst, op, a, b, int },
        Op::Checked {
            dst,
            op,
            a: Src::Local(a, false),
            b: Src::Local(b, false),
            int,
        } => Op::CheckedLL { dst, op, a, b, int },
        Op::Checked {
            dst,
            op,
            a: Src::Local(a, false),
            b: Src::Const(Scalar::Int(b)),
            int,
        } => Op::CheckedLC { dst, op, a, b, int },
        op => op,
    }
}

/// Stores a checked step's pair in `slot` when it already holds one: `false`
/// leaves the store to [`Interp::store_checked`].
#[inline(always)]
fn store_checked_in_place(slot: &mut Value, v: &Value, overflow: bool) -> bool {
    if let Value::Agg(fs) = slot {
        if fs.len() == 2 && matches!(fs[0], Value::Int(_) | Value::Bool(_)) {
            Value::overwrite(&mut fs[0], v.copy());
            Value::overwrite(&mut fs[1], Value::Bool(overflow));
            return true;
        }
    }
    false
}

/// Copies `fs` into `buf` when each part is an initialized scalar or a
/// reference; `false`, with `buf` emptied, otherwise.
#[inline(always)]
fn shallow_copy(fs: &[Value], buf: &mut Vec<Value>) -> bool {
    for f in fs {
        match f {
            Value::Ref(_) => buf.push(f.clone()),
            f => match Scalar::of(f) {
                Some(x) => buf.push(x.value()),
                None => {
                    buf.clear();
                    return false;
                }
            },
        }
    }
    true
}

/// A type whose values are plain scalars.
fn plain_ty(tys: &TyInterner, ty: Ty) -> bool {
    matches!(
        tys.kind(ty),
        TyKind::Bool | TyKind::Char | TyKind::Int(_) | TyKind::Unit
    )
}

impl<'a> Interp<'a> {
    /// `body` decoded, made on its first call.
    pub(super) fn decoded(&mut self, body: &'a Body) -> std::rc::Rc<Decoded> {
        let key = body as *const Body as usize;
        if let Some(d) = self.decoded.get(&key) {
            return d.clone();
        }
        let mut d: Vec<Block> = body
            .blocks
            .iter()
            .map(|b| Block {
                ops: b
                    .statements
                    .iter()
                    .map(|s| {
                        self.decode_statement(body, &s.kind)
                            .map_or(Op::General, specialize)
                    })
                    .collect(),
                term: self
                    .decode_term(body, &b.terminator.kind)
                    .unwrap_or(Term::General),
            })
            .collect();
        self.fuse_checked(body, &mut d);
        self.decode_calls(body, &mut d);
        let d = std::rc::Rc::new(Decoded {
            blocks: d,
            droppable: self.droppable_locals(body),
        });
        self.decoded.insert(key, d.clone());
        d
    }

    /// Folds each checked step whose pair only feeds its own overflow
    /// switch and the copy of its result into a [`Term::Checked`]. A call
    /// of a small arithmetic function otherwise makes a fresh pair for
    /// every checked step in its frame and takes each apart again at
    /// return, which is most of what such a call costs (B-2026-10-14-3).
    fn fuse_checked(&self, body: &Body, blocks: &mut [Block]) {
        let mut named: Option<Vec<u32>> = None;
        let mut preds: Option<Vec<u32>> = None;
        for bi in 0..blocks.len() {
            let block = &body.blocks[bi];
            let Some(last) = block.statements.len().checked_sub(1) else {
                continue;
            };
            let Some(Op::Checked {
                dst: pair,
                op,
                a,
                b,
                int,
            }) = self.decode_statement(body, &block.statements[last].kind)
            else {
                continue;
            };
            let TerminatorKind::SwitchInt {
                discr: Operand::Copy(flag),
                targets,
            } = &block.terminator.kind
            else {
                continue;
            };
            let [(0, ok)] = targets.values.as_slice() else {
                continue;
            };
            if flag.local.0 != pair
                || !matches!(
                    flag.projection.as_slice(),
                    [ProjElem::Field(FieldIdx(1), _)]
                )
                || ok.index() == bi
            {
                continue;
            }
            let Some(head) = body.blocks[ok.index()].statements.first() else {
                continue;
            };
            let Some(Op::Use {
                dst,
                src: Src::Field(from, 0),
            }) = self.decode_statement(body, &head.kind)
            else {
                continue;
            };
            if from != pair || dst == pair {
                continue;
            }
            let named = named.get_or_insert_with(|| mentions(body));
            let preds = preds.get_or_insert_with(|| predecessors(body));
            // The checked step, the switch and the copy, and `ok` entered
            // only from here.
            if named[pair as usize] != 3 || preds[ok.index()] != 1 {
                continue;
            }
            blocks[bi].ops[last] = Op::Fused;
            blocks[bi].term = Term::Checked {
                dst,
                pair,
                op,
                a,
                b,
                int,
                ok: *ok,
            };
            blocks[ok.index()].ops[0] = Op::FromPair { dst, pair };
        }
    }

    /// Decodes each call of a function with a body whose arguments are
    /// scalars or tuples of scalars behind a reference, and whose result
    /// owns nothing: the general call looks the name up, reads each
    /// argument through the general operand path and checks the result's
    /// place, which is most of what calling a small function costs
    /// (B-2026-10-14-3).
    fn decode_calls(&mut self, body: &Body, blocks: &mut [Block]) {
        let program: &'a Program = self.program;
        for (bi, block) in body.blocks.iter().enumerate() {
            if !matches!(blocks[bi].term, Term::General) {
                continue;
            }
            let TerminatorKind::Call {
                func:
                    Operand::Const(Const {
                        kind: ConstKind::FnDef(inst),
                        ..
                    }),
                args,
                destination,
                target: Some(target),
                unwind: UnwindAction::Abort,
            } = &block.terminator.kind
            else {
                continue;
            };
            let Some((name, callee)) = program.bodies.get_key_value(&inst.name) else {
                continue;
            };
            if coroutine::is_resume(name)
                || coroutine::is_drop_frame(name)
                || !destination.projection.is_empty()
                || args.len() != callee.arg_count
                || self.needs_drop(body.local(destination.local).ty)
            {
                continue;
            }
            let Some(args) = args
                .iter()
                .map(|a| self.decode_part(body, a))
                .collect::<Option<Box<[Arg]>>>()
            else {
                continue;
            };
            let Ok(callee_ix) = u32::try_from(self.fast_callees.len()) else {
                return;
            };
            self.fast_callees.push((name.as_str(), callee, None));
            blocks[bi].term = Term::Call {
                callee: callee_ix,
                args,
                dst: destination.local.0,
                target: *target,
            };
        }
    }

    fn decode_arg(&self, body: &Body, a: &Operand) -> Option<Arg> {
        if let Some((src, _)) = self.decode_src(body, a) {
            return Some(Arg::Scalar(src));
        }
        let Operand::Copy(p) = a else {
            return None;
        };
        let [ProjElem::Deref] = p.projection.as_slice() else {
            return None;
        };
        let to = self.tys.pointee(body.local(p.local).ty)?;
        let TyKind::Tuple(ts) = self.tys.kind(to) else {
            return None;
        };
        (!ts.is_empty() && ts.iter().all(|t| plain_ty(self.tys, *t)))
            .then_some(Arg::DerefTuple(p.local.0))
    }

    /// Runs a decoded call; `None` when an argument is not what the decoded
    /// form reads, leaving the call, untouched, to the general terminator.
    pub(super) fn fast_call(
        &mut self,
        callee: u32,
        args: &[Arg],
        dst: u32,
        target: BasicBlock,
    ) -> Option<R<Option<BasicBlock>>> {
        // The new frame's locals: `_0`, then the arguments, read in place.
        let mut locals = self.spare_locals.pop().unwrap_or_default();
        locals.push(Value::Uninit);
        if !self.read_args_into(args, &mut locals) {
            locals.clear();
            self.spare_locals.push(locals);
            return None;
        }
        let (name, body, ref decoded) = self.fast_callees[callee as usize];
        let decoded = match decoded {
            Some(d) => d.clone(),
            None => {
                let d = self.decoded(body);
                self.fast_callees[callee as usize].2 = Some(d.clone());
                d
            }
        };
        let ret = match self.call_frame(name, body, Some(decoded), locals) {
            Ok(v) => v,
            Err(e) => return Some(Err(e)),
        };
        let old = std::mem::replace(&mut self.locals()[dst as usize], ret);
        self.recycle_value(old);
        Some(Ok(Some(target)))
    }

    /// The values of decoded arguments (or aggregate parts), each read
    /// and then, once all of them could be, moved out when the operand
    /// moves; `None`, with nothing changed, when one cannot be read the
    /// quick way.
    fn read_args(&mut self, args: &[Arg]) -> Option<Vec<Value>> {
        let mut vals = self.small_buf();
        if self.read_args_into(args, &mut vals) {
            Some(vals)
        } else {
            self.give_back(vals);
            None
        }
    }

    /// [`Interp::read_args`] onto the end of `vals`; `false`, with `vals`
    /// as it was, when one cannot be read the quick way.
    fn read_args_into(&mut self, args: &[Arg], vals: &mut Vec<Value>) -> bool {
        let start = vals.len();
        for a in args {
            let v = match *a {
                Arg::Scalar(src) => self.peek(src).map(Scalar::value),
                Arg::DerefTuple(l) => self.deref_tuple(l),
                Arg::Ref(l, moved) => {
                    match self.frames.last().and_then(|f| f.locals.get(l as usize)) {
                        // A moved reference is taken below, not copied.
                        Some(Value::Ref(_)) if moved => Some(Value::Uninit),
                        Some(Value::Ref(a)) => Some(Value::Ref(a.clone())),
                        _ => None,
                    }
                }
                Arg::Tuple(l, moved) => self.peek_tuple(l, moved),
                // Taken below; the general move refuses a value not there.
                Arg::Move(l) => match self.frames.last().and_then(|f| f.locals.get(l as usize)) {
                    Some(v) if v.init_for_read() => Some(Value::Uninit),
                    _ => None,
                },
            };
            match v {
                Some(v) => vals.push(v),
                None => {
                    self.unread_args(vals, start);
                    return false;
                }
            }
        }
        for (a, v) in args.iter().zip(vals[start..].iter_mut()) {
            match *a {
                Arg::Scalar(src) => self.take(src),
                Arg::Ref(l, true) | Arg::Tuple(l, true) | Arg::Move(l) => {
                    *v = std::mem::replace(&mut self.locals()[l as usize], Value::Uninit);
                }
                _ => {}
            }
        }
        true
    }

    /// What [`Arg::Tuple`] reads: a copy of the tuple of scalars in local
    /// `l`, or, when it is moved, a stand-in for it taken afterwards.
    fn peek_tuple(&mut self, l: u32, moved: bool) -> Option<Value> {
        let mut buf = self.small_buf();
        let ok = match self.frames.last().and_then(|f| f.locals.get(l as usize)) {
            Some(Value::Agg(fs)) => {
                fs.iter().all(|f| Scalar::of(f).is_some()) && {
                    if !moved {
                        buf.extend(fs.iter().map(Value::copy));
                    }
                    true
                }
            }
            _ => false,
        };
        if ok && !moved {
            return Some(Value::Agg(buf));
        }
        self.give_back(buf);
        ok.then_some(Value::Uninit)
    }

    /// Gives back the values [`Interp::read_args_into`] had read past
    /// `start` when a later one could not be.
    #[cold]
    #[inline(never)]
    fn unread_args(&mut self, vals: &mut Vec<Value>, start: usize) {
        for v in vals.drain(start..) {
            self.recycle_value(v);
        }
    }

    /// A copy of the tuple of scalars local `l` refers to, in a reused
    /// buffer.
    #[inline(never)]
    fn deref_tuple(&mut self, l: u32) -> Option<Value> {
        let mut buf = self.small_buf();
        let read = match self.frames.last().and_then(|f| f.locals.get(l as usize)) {
            Some(Value::Ref(a)) => match self.slot_ref(a) {
                Ok(Value::Agg(fs))
                    if fs
                        .iter()
                        .all(|v| v.is_plain() && !matches!(v, Value::Uninit)) =>
                {
                    buf.extend(fs.iter().map(Value::copy));
                    true
                }
                _ => false,
            },
            _ => false,
        };
        if read {
            Some(Value::Agg(buf))
        } else {
            self.give_back(buf);
            None
        }
    }

    /// Whether `ty` is a reference to a tuple, a struct or a closure
    /// environment: an aggregate held in place (not behind a `shared`
    /// handle, whose fields the general step reaches through the box).
    /// A reference to an enum (not a `shared` one, whose value is
    /// behind a handle: the general step follows it).
    fn enum_behind(&self, ty: Ty) -> bool {
        let Some(to) = self.tys.pointee(ty) else {
            return false;
        };
        match self.tys.kind(to) {
            TyKind::Adt(a) => {
                self.tys.adt(a).is_enum
                    && !matches!(self.tys.tcx().kind(to), crate::ty::TyKind::Shared { .. })
            }
            _ => false,
        }
    }

    fn aggregate_behind(&self, ty: Ty) -> bool {
        let Some(to) = self.tys.pointee(ty) else {
            return false;
        };
        match self.tys.kind(to) {
            TyKind::Tuple(_) | TyKind::Closure(..) => true,
            TyKind::Adt(a) => !self.tys.adt(a).is_enum,
            _ => false,
        }
    }

    /// A bare local of a scalar type.
    fn plain_local(&self, body: &Body, p: &Place) -> Option<u32> {
        (p.projection.is_empty() && plain_ty(self.tys, body.local(p.local).ty)).then_some(p.local.0)
    }

    /// A scalar operand: a plain local, a field of one or what a local
    /// reference points at, or a constant.
    fn decode_src(&self, body: &Body, o: &Operand) -> Option<(Src, Ty)> {
        match o {
            Operand::Copy(p) | Operand::Move(p) => {
                let local = body.local(p.local);
                let copy = matches!(o, Operand::Copy(_));
                match p.projection.as_slice() {
                    [] if plain_ty(self.tys, local.ty) => {
                        Some((Src::Local(p.local.0, !copy), local.ty))
                    }
                    [ProjElem::Field(f, fty)]
                        if copy
                            && plain_ty(self.tys, *fty)
                            && matches!(self.tys.kind(local.ty), TyKind::Tuple(_)) =>
                    {
                        Some((Src::Field(p.local.0, f.0), *fty))
                    }
                    [ProjElem::Deref] if copy => {
                        let to = self.tys.pointee(local.ty)?;
                        plain_ty(self.tys, to).then_some((Src::Deref(p.local.0), to))
                    }
                    [ProjElem::Deref, ProjElem::Field(f, fty)]
                        if copy && self.aggregate_behind(local.ty) && plain_ty(self.tys, *fty) =>
                    {
                        Some((Src::DerefField(p.local.0, f.0), *fty))
                    }
                    [ProjElem::Deref, ProjElem::Field(f, fty), ProjElem::Deref]
                        if copy && self.aggregate_behind(local.ty) =>
                    {
                        let to = match self.tys.kind(*fty) {
                            TyKind::Ref(t) | TyKind::MutRef(t) => t,
                            _ => return None,
                        };
                        plain_ty(self.tys, to).then_some((Src::DerefFieldDeref(p.local.0, f.0), to))
                    }
                    _ => None,
                }
            }
            Operand::Const(c) => {
                let v = self.constant(c).ok()?;
                Some((Src::Const(Scalar::of(&v)?), c.ty))
            }
        }
    }

    fn decode_statement(&self, body: &Body, s: &StatementKind) -> Option<Op> {
        let int_of = |ty: Ty| match self.tys.kind(ty) {
            TyKind::Int(it) => Some(it),
            _ => None,
        };
        if let Some(op) = self.decode_place_step(body, s) {
            return Some(op);
        }
        Some(match s {
            StatementKind::Assign(p, Rvalue::Use(o))
                if matches!(p.projection.as_slice(), [ProjElem::Deref])
                    && self
                        .tys
                        .pointee(body.local(p.local).ty)
                        .is_some_and(|t| plain_ty(self.tys, t)) =>
            {
                let (src, _) = self.decode_src(body, o)?;
                Op::Store {
                    dst: p.local.0,
                    src,
                }
            }
            StatementKind::Assign(p, Rvalue::Use(o)) => {
                let dst = self.plain_local(body, p)?;
                let (src, _) = self.decode_src(body, o)?;
                Op::Use { dst, src }
            }
            StatementKind::Assign(p, Rvalue::BinaryOp(op, a, b)) => {
                let dst = self.plain_local(body, p)?;
                let (a, ty) = self.decode_src(body, a)?;
                let (b, _) = self.decode_src(body, b)?;
                Op::Int {
                    dst,
                    op: *op,
                    a,
                    b,
                    int: int_of(ty)?,
                }
            }
            StatementKind::Assign(p, Rvalue::CheckedBinaryOp(op, a, b))
                if p.projection.is_empty() =>
            {
                let (a, ty) = self.decode_src(body, a)?;
                let (b, _) = self.decode_src(body, b)?;
                Op::Checked {
                    dst: p.local.0,
                    op: *op,
                    a,
                    b,
                    int: int_of(ty)?,
                }
            }
            StatementKind::Assign(p, Rvalue::Cast(CastKind::IntToInt, o, to)) => {
                let dst = self.plain_local(body, p)?;
                let (src, from) = self.decode_src(body, o)?;
                int_of(from)?;
                Op::IntCast {
                    dst,
                    src,
                    int: int_of(*to)?,
                }
            }
            StatementKind::Assign(p, Rvalue::Ref(_, q))
                if p.projection.is_empty()
                    && matches!(q.projection.as_slice(), [ProjElem::Deref])
                    && self.tys.pointee(body.local(q.local).ty).is_some() =>
            {
                Op::Reborrow {
                    dst: p.local.0,
                    src: q.local.0,
                }
            }
            StatementKind::Assign(p, Rvalue::UnaryOp(op, o)) => {
                let dst = self.plain_local(body, p)?;
                let (src, ty) = self.decode_src(body, o)?;
                let int = match (op, self.tys.kind(ty)) {
                    (UnOp::Not, TyKind::Bool) => None,
                    (UnOp::Not | UnOp::Neg, TyKind::Int(it)) => Some(it),
                    _ => return None,
                };
                Op::Unary {
                    dst,
                    op: *op,
                    src,
                    int,
                }
            }
            StatementKind::Assign(p, Rvalue::Aggregate(AggregateKind::Tuple, ops))
                if p.projection.is_empty() && !ops.is_empty() =>
            {
                let parts = ops
                    .iter()
                    .map(|o| self.decode_src(body, o).map(|(s, _)| s))
                    .collect::<Option<Box<[Src]>>>()?;
                // A tuple of scalars owns nothing.
                let TyKind::Tuple(ts) = self.tys.kind(body.local(p.local).ty) else {
                    return None;
                };
                if !ts.iter().all(|t| plain_ty(self.tys, *t)) {
                    return None;
                }
                Op::Tuple {
                    dst: p.local.0,
                    parts,
                }
            }
            StatementKind::Assign(p, Rvalue::Ref(_, q))
                if p.projection.is_empty() && q.projection.is_empty() =>
            {
                Op::RefLocal {
                    dst: p.local.0,
                    src: q.local.0,
                }
            }
            StatementKind::StorageLive(l) => Op::Live(l.0),
            StatementKind::StorageDead(l) if plain_ty(self.tys, body.local(*l).ty) => {
                Op::DeadPlain(l.0)
            }
            StatementKind::StorageDead(l) if !self.needs_drop(body.local(*l).ty) => {
                Op::DeadNoDrop(l.0)
            }
            StatementKind::StorageDead(l) => Op::DeadIfEmpty(l.0),
            StatementKind::Assign(p, Rvalue::Cast(CastKind::BoolToInt, o, to)) => {
                let dst = self.plain_local(body, p)?;
                let (src, from) = self.decode_src(body, o)?;
                if !matches!(self.tys.kind(from), TyKind::Bool) {
                    return None;
                }
                int_of(*to)?;
                Op::BoolToInt { dst, src }
            }
            _ => return None,
        })
    }

    /// The steps through references, fields and enum variants that an
    /// iterator adaptor's `next` is made of (B-2026-11-03-9): each into a
    /// bare local whose type owns nothing to drop, so overwriting it frees
    /// nothing the general step would have checked.
    fn decode_place_step(&self, body: &Body, s: &StatementKind) -> Option<Op> {
        let StatementKind::Assign(p, rv) = s else {
            return None;
        };
        // `(*l).f = move x` of a value that can own something.
        if let ([ProjElem::Deref, ProjElem::Field(f, fty)], Rvalue::Use(Operand::Move(q))) =
            (p.projection.as_slice(), rv)
        {
            if !plain_ty(self.tys, *fty) {
                let behind = body.local(p.local).ty;
                if !self.aggregate_behind(behind)
                    || !q.projection.is_empty()
                    || self
                        .tys
                        .pointee(behind)
                        .is_some_and(|to| crate::mir::layout::boxed_field(self.tys, to, None, f.0))
                {
                    return None;
                }
                return Some(Op::StoreFieldMove {
                    dst: p.local.0,
                    field: f.0,
                    src: q.local.0,
                });
            }
        }
        // `(*l).f = scalar`.
        if let ([ProjElem::Deref, ProjElem::Field(f, fty)], Rvalue::Use(o)) =
            (p.projection.as_slice(), rv)
        {
            if !self.aggregate_behind(body.local(p.local).ty) || !plain_ty(self.tys, *fty) {
                return None;
            }
            let (src, _) = self.decode_src(body, o)?;
            return Some(Op::StoreField {
                dst: p.local.0,
                field: f.0,
                src,
            });
        }
        if !p.projection.is_empty() {
            return None;
        }
        let dst = p.local.0;
        if self.needs_drop(body.local(p.local).ty) {
            return Some(match rv {
                Rvalue::Use(Operand::Move(q)) => match q.projection.as_slice() {
                    [] => Op::MoveLocal {
                        dst,
                        src: q.local.0,
                    },
                    [ProjElem::Downcast(v), ProjElem::Field(f, _)]
                        if matches!(self.tys.kind(body.local(q.local).ty), TyKind::Adt(_)) =>
                    {
                        Op::MoveVariantField {
                            dst,
                            src: q.local.0,
                            variant: v.0,
                            field: f.0,
                        }
                    }
                    _ => return None,
                },
                Rvalue::Aggregate(AggregateKind::Adt { ty, variant }, ops) => {
                    let TyKind::Adt(a) = self.tys.kind(*ty) else {
                        return None;
                    };
                    let var = self.tys.adt(a).is_enum.then_some(variant.0);
                    // A field held in a box of its own (`next: Option[Node]`)
                    // is built boxed by the general step; building it in
                    // place would make every later move copy the chain.
                    if (0..ops.len() as u32)
                        .any(|f| crate::mir::layout::boxed_field(self.tys, *ty, var, f))
                    {
                        return None;
                    }
                    let parts = ops
                        .iter()
                        .map(|o| self.decode_part(body, o))
                        .collect::<Option<Box<[Arg]>>>()?;
                    Op::AdtOwned {
                        dst,
                        variant: var,
                        parts,
                    }
                }
                _ => return None,
            });
        }
        Some(match rv {
            Rvalue::Use(o @ (Operand::Copy(q) | Operand::Move(q)))
                if q.projection.is_empty() && !plain_ty(self.tys, body.local(q.local).ty) =>
            {
                if self.needs_drop(body.local(q.local).ty) {
                    return None;
                }
                Op::CopyNoDrop {
                    dst,
                    src: q.local.0,
                    moved: matches!(o, Operand::Move(_)),
                }
            }
            Rvalue::Ref(_, q) if matches!(q.projection.as_slice(), [ProjElem::Field(..)]) => {
                let [ProjElem::Field(f, _)] = q.projection.as_slice() else {
                    return None;
                };
                if !self.aggregate_in_place(body.local(q.local).ty) {
                    return None;
                }
                Op::RefLocalField {
                    dst,
                    src: q.local.0,
                    field: f.0,
                }
            }
            Rvalue::Ref(_, q)
                if matches!(
                    q.projection.as_slice(),
                    [ProjElem::Deref, ProjElem::Downcast(_), ProjElem::Field(..)]
                ) =>
            {
                let [ProjElem::Deref, ProjElem::Downcast(v), ProjElem::Field(f, _)] =
                    q.projection.as_slice()
                else {
                    return None;
                };
                if !self.enum_behind(body.local(q.local).ty) {
                    return None;
                }
                Op::RefVariantField {
                    dst,
                    src: q.local.0,
                    variant: v.0,
                    field: f.0,
                }
            }
            Rvalue::Ref(_, q) => {
                if !self.aggregate_behind(body.local(q.local).ty) {
                    return None;
                }
                match q.projection.as_slice() {
                    [ProjElem::Deref, ProjElem::Field(f, _)] => Op::RefField {
                        dst,
                        src: q.local.0,
                        field: f.0,
                    },
                    [ProjElem::Deref, ProjElem::Field(f, fty), ProjElem::Deref]
                        if self.tys.pointee(*fty).is_some() =>
                    {
                        Op::RefFieldDeref {
                            dst,
                            src: q.local.0,
                            field: f.0,
                        }
                    }
                    _ => return None,
                }
            }
            Rvalue::Discriminant(q)
                if matches!(q.projection.as_slice(), [ProjElem::Deref])
                    && self.enum_behind(body.local(q.local).ty) =>
            {
                Op::DiscrDeref {
                    dst,
                    src: q.local.0,
                }
            }
            Rvalue::Discriminant(q) if q.projection.is_empty() => {
                let TyKind::Adt(a) = self.tys.kind(body.local(q.local).ty) else {
                    return None;
                };
                if !self.tys.adt(a).is_enum {
                    return None;
                }
                Op::Discr {
                    dst,
                    src: q.local.0,
                }
            }
            Rvalue::Use(Operand::Copy(q)) => {
                let [ProjElem::Downcast(v), ProjElem::Field(f, fty)] = q.projection.as_slice()
                else {
                    return None;
                };
                if !matches!(self.tys.kind(body.local(q.local).ty), TyKind::Adt(_))
                    || !(plain_ty(self.tys, *fty)
                        || self.tys.pointee(*fty).is_some()
                        || self.plain_tuple(*fty))
                {
                    return None;
                }
                Op::VariantField {
                    dst,
                    src: q.local.0,
                    variant: v.0,
                    field: f.0,
                }
            }
            Rvalue::Aggregate(AggregateKind::Adt { ty, variant }, ops) => {
                let TyKind::Adt(a) = self.tys.kind(*ty) else {
                    return None;
                };
                let parts = ops
                    .iter()
                    .map(|o| self.decode_part(body, o))
                    .collect::<Option<Box<[Arg]>>>()?;
                Op::Adt {
                    dst,
                    variant: self.tys.adt(a).is_enum.then_some(variant.0),
                    parts,
                }
            }
            _ => return None,
        })
    }

    /// The `Some` and `None` variants of `ty` when it is an `Option` of a
    /// reference.
    fn option_of_ref(&self, ty: Ty) -> Option<(u32, u32)> {
        let TyKind::Adt(a) = self.tys.kind(ty) else {
            return None;
        };
        let adt = self.tys.adt(a);
        let at = |n: &str| adt.variants.iter().position(|v| v.name == n);
        let (some, none) = (at("Some")? as u32, at("None")? as u32);
        self.tys.pointee(self.field_ty(ty, Some(some), 0)?)?;
        Some((some, none))
    }

    /// A part of a decoded aggregate or a decoded call's argument: a
    /// scalar, a tuple of scalars behind a reference, or a reference
    /// local.
    fn decode_part(&self, body: &Body, o: &Operand) -> Option<Arg> {
        if let Some(a) = self.decode_arg(body, o) {
            return Some(a);
        }
        match o {
            Operand::Copy(p) | Operand::Move(p)
                if p.projection.is_empty()
                    && self.tys.pointee(body.local(p.local).ty).is_some() =>
            {
                Some(Arg::Ref(p.local.0, matches!(o, Operand::Move(_))))
            }
            Operand::Copy(p) | Operand::Move(p)
                if p.projection.is_empty() && self.plain_tuple(body.local(p.local).ty) =>
            {
                Some(Arg::Tuple(p.local.0, matches!(o, Operand::Move(_))))
            }
            Operand::Move(p) if p.projection.is_empty() => Some(Arg::Move(p.local.0)),
            _ => None,
        }
    }

    /// Whether `ty` is a non-empty tuple of scalars.
    fn plain_tuple(&self, ty: Ty) -> bool {
        matches!(self.tys.kind(ty), TyKind::Tuple(ts) if !ts.is_empty() && ts.iter().all(|t| plain_ty(self.tys, *t)))
    }

    /// Whether `ty` is a tuple, a closure environment or a struct: an
    /// aggregate a local holds in place.
    fn aggregate_in_place(&self, ty: Ty) -> bool {
        match self.tys.kind(ty) {
            TyKind::Tuple(_) | TyKind::Closure(..) => true,
            TyKind::Adt(a) => !self.tys.adt(a).is_enum,
            _ => false,
        }
    }

    fn decode_term(&self, body: &Body, t: &TerminatorKind) -> Option<Term> {
        Some(match t {
            TerminatorKind::Goto { target } => Term::Goto(*target),
            TerminatorKind::Return => Term::Return,
            TerminatorKind::SwitchInt { discr, .. } => {
                let (src, ty) = self.decode_src(body, discr)?;
                let int = match self.tys.kind(ty) {
                    TyKind::Int(it) => Some(it),
                    TyKind::Bool | TyKind::Char => None,
                    _ => return None,
                };
                match (src, self.tys.kind(ty)) {
                    (Src::Local(l, false), TyKind::Bool) => Term::SwitchBool(l),
                    (Src::Field(l, 1), TyKind::Bool) => Term::SwitchFlag(l),
                    _ => Term::Switch { src, int },
                }
            }
            TerminatorKind::Call {
                func:
                    Operand::Const(Const {
                        kind: ConstKind::FnDef(inst),
                        ..
                    }),
                args,
                destination,
                target: Some(target),
                unwind: UnwindAction::Abort,
            } if destination.projection.is_empty()
                && inst.name.starts_with("Vec[")
                && (inst.name.ends_with("].index") || inst.name.ends_with("].index_mut"))
                // An element that is a reference is the result itself
                // (`collapse_ref_of_ref`), which the native call gives.
                && !inst.name.starts_with("Vec[ref ")
                && !inst.name.starts_with("Vec[mut ref ")
                && !self.program.bodies.contains_key(&inst.name) =>
            {
                let [Operand::Copy(r) | Operand::Move(r), index] = args.as_slice() else {
                    return None;
                };
                if !r.projection.is_empty() {
                    return None;
                }
                let (index, _) = self.decode_src(body, index)?;
                Term::VecIndex {
                    dst: destination.local.0,
                    recv: r.local.0,
                    moved: matches!(args[0], Operand::Move(_)),
                    index,
                    target: *target,
                }
            }
            TerminatorKind::Call {
                func: Operand::Copy(fp),
                args,
                destination,
                target: Some(target),
                unwind: UnwindAction::Abort,
            } if fp.projection.is_empty()
                && destination.projection.is_empty()
                && self.tys.pointee(body.local(fp.local).ty).is_some()
                && !self.needs_drop(body.local(destination.local).ty) =>
            {
                Term::CallErased {
                    f: fp.local.0,
                    args: args
                        .iter()
                        .map(|a| self.decode_part(body, a))
                        .collect::<Option<Box<[Arg]>>>()?,
                    dst: destination.local.0,
                    target: *target,
                }
            }
            TerminatorKind::Call {
                func:
                    Operand::Const(Const {
                        kind: ConstKind::FnDef(inst),
                        ..
                    }),
                args,
                destination,
                target: Some(target),
                unwind: UnwindAction::Abort,
            } if destination.projection.is_empty()
                && inst.name.starts_with("Vec[")
                && inst.name.ends_with("].get")
                && !inst.name.starts_with("Vec[ref ")
                && !inst.name.starts_with("Vec[mut ref ")
                && !self.program.bodies.contains_key(&inst.name)
                && self
                    .option_of_ref(body.local(destination.local).ty)
                    .is_some() =>
            {
                let [Operand::Copy(r) | Operand::Move(r), index] = args.as_slice() else {
                    return None;
                };
                if !r.projection.is_empty() {
                    return None;
                }
                let (index, _) = self.decode_src(body, index)?;
                let (some, none) = self.option_of_ref(body.local(destination.local).ty)?;
                Term::VecGet {
                    dst: destination.local.0,
                    recv: r.local.0,
                    moved: matches!(args[0], Operand::Move(_)),
                    index,
                    target: *target,
                    some,
                    none,
                }
            }
            TerminatorKind::Call {
                func:
                    Operand::Const(Const {
                        kind: ConstKind::FnDef(inst),
                        ..
                    }),
                args,
                destination,
                target: Some(target),
                unwind: UnwindAction::Abort,
            } if destination.projection.is_empty()
                && inst.name.starts_with("Range[")
                && inst.name.ends_with("].next") =>
            {
                let [arg @ (Operand::Copy(r) | Operand::Move(r))] = args.as_slice() else {
                    return None;
                };
                let (int, some, none) = self.range_next(
                    &inst.name,
                    body.local(r.local).ty,
                    body.local(destination.local).ty,
                )?;
                if !r.projection.is_empty() {
                    return None;
                }
                Term::RangeNext {
                    dst: destination.local.0,
                    recv: r.local.0,
                    moved: matches!(arg, Operand::Move(_)),
                    int,
                    target: *target,
                    some,
                    none,
                }
            }
            TerminatorKind::Call {
                func:
                    Operand::Const(Const {
                        kind: ConstKind::FnDef(inst),
                        ..
                    }),
                args,
                destination,
                target: Some(target),
                unwind: UnwindAction::Abort,
            } if destination.projection.is_empty()
                && !self.program.bodies.contains_key(&inst.name)
                && self
                    .wrap_op(&inst.name, body.local(destination.local).ty)
                    .is_some() =>
            {
                let (op, int) = self.wrap_op(&inst.name, body.local(destination.local).ty)?;
                let [a, b] = args.as_slice() else {
                    return None;
                };
                let ((a, at), (b, bt)) = (self.decode_src(body, a)?, self.decode_src(body, b)?);
                if self.tys.int_ty(at) != Some(int) || self.tys.int_ty(bt) != Some(int) {
                    return None;
                }
                Term::WrapInt {
                    dst: destination.local.0,
                    op,
                    a,
                    b,
                    int,
                    target: *target,
                }
            }
            TerminatorKind::Call {
                func:
                    Operand::Const(Const {
                        kind: ConstKind::FnDef(inst),
                        ..
                    }),
                args,
                destination,
                target: Some(target),
                unwind: UnwindAction::Abort,
            } if destination.projection.is_empty()
                && ((inst.name.starts_with("Vec[") && inst.name.ends_with("].len"))
                    || matches!(
                        inst.name.as_str(),
                        "String.len"
                            | "str.len"
                            | "String.char_at_byte"
                            | "str.char_at_byte"
                            | "String.ascii_at_byte"
                            | "str.ascii_at_byte"
                    ))
                && !self.program.bodies.contains_key(&inst.name)
                && !self.program.externs.contains_key(&inst.name) =>
            {
                let (recv, rest) = args.split_first()?;
                let (Operand::Copy(r) | Operand::Move(r)) = recv else {
                    return None;
                };
                if !r.projection.is_empty() {
                    return None;
                }
                let moved = matches!(recv, Operand::Move(_));
                let dst_ty = body.local(destination.local).ty;
                let (dst, recv) = (destination.local.0, r.local.0);
                if inst.name.ends_with(".len") {
                    if !rest.is_empty() || self.tys.int_ty(dst_ty).is_none() {
                        return None;
                    }
                    if inst.name.starts_with("Vec[") {
                        Term::VecLen {
                            dst,
                            recv,
                            moved,
                            target: *target,
                        }
                    } else {
                        Term::Text {
                            dst,
                            recv,
                            moved,
                            at: None,
                            target: *target,
                        }
                    }
                } else {
                    let [at] = rest else {
                        return None;
                    };
                    let (at, at_ty) = self.decode_src(body, at)?;
                    if self.tys.int_ty(at_ty).is_none()
                        || !matches!(self.tys.kind(dst_ty), TyKind::Char)
                    {
                        return None;
                    }
                    Term::Text {
                        dst,
                        recv,
                        moved,
                        at: Some(at),
                        target: *target,
                    }
                }
            }
            TerminatorKind::Call {
                func:
                    Operand::Const(Const {
                        kind: ConstKind::FnDef(inst),
                        ..
                    }),
                args,
                destination,
                target: Some(target),
                unwind: UnwindAction::Abort,
            } if destination.projection.is_empty()
                && Self::scalar_nat_name(&inst.name).is_some()
                && !self.program.bodies.contains_key(&inst.name)
                && !self.program.externs.contains_key(&inst.name) =>
            {
                let (recv, op) = Self::scalar_nat_name(&inst.name)?;
                let dst_ty = body.local(destination.local).ty;
                let (a, at) = self.decode_src(body, args.first()?)?;
                let b = match (op, args.as_slice()) {
                    (ScalarNat::Max | ScalarNat::Min, [_, b]) => {
                        let (b, bt) = self.decode_src(body, b)?;
                        if bt != at {
                            return None;
                        }
                        Some(b)
                    }
                    (ScalarNat::Abs | ScalarNat::CountOnes | ScalarNat::LenUtf8, [_]) => None,
                    _ => return None,
                };
                let int = match op {
                    ScalarNat::LenUtf8 => {
                        if recv != "char"
                            || !matches!(self.tys.kind(at), TyKind::Char)
                            || self.tys.int_ty(dst_ty).is_none()
                        {
                            return None;
                        }
                        None
                    }
                    _ => {
                        let int = self.tys.int_ty(at)?;
                        // A `u128` is held as its bits, past the reach
                        // of the `i128` arithmetic here.
                        if int.name() != recv || int == IntTy::U128 {
                            return None;
                        }
                        match op {
                            ScalarNat::Max | ScalarNat::Min | ScalarNat::Abs
                                if self.tys.int_ty(dst_ty) != Some(int) =>
                            {
                                return None;
                            }
                            ScalarNat::Abs if !int.signed() || int.bits() > 64 => return None,
                            ScalarNat::CountOnes if self.tys.int_ty(dst_ty).is_none() => {
                                return None;
                            }
                            _ => {}
                        }
                        Some(int)
                    }
                };
                Term::ScalarNat {
                    dst: destination.local.0,
                    op,
                    a,
                    b,
                    int,
                    target: *target,
                }
            }
            TerminatorKind::Call {
                func:
                    Operand::Const(Const {
                        kind: ConstKind::FnDef(inst),
                        ..
                    }),
                destination,
                target: Some(_),
                unwind: UnwindAction::Abort,
                ..
            } if !self.program.bodies.contains_key(&inst.name)
                // The general call reads a `Vec`'s index its own way.
                && !(inst.name.starts_with("Vec[")
                    && (inst.name.ends_with("].index") || inst.name.ends_with("].index_mut"))) =>
            {
                Term::Native {
                    ret: place_ty(body, self.tys, destination).ok()?.ty,
                }
            }
            _ => return None,
        })
    }

    /// The operation and integer type of a library `wrapping_add`,
    /// `wrapping_sub` or `wrapping_mul` of `ret`'s integer type, named
    /// for that type (`i64.wrapping_add`).
    fn wrap_op(&self, name: &str, ret: Ty) -> Option<(BinOp, IntTy)> {
        let int = self.tys.int_ty(ret)?;
        let (ty, method) = name.split_once('.')?;
        if ty != int.name() {
            return None;
        }
        let op = match method {
            "wrapping_add" => BinOp::Add,
            "wrapping_sub" => BinOp::Sub,
            "wrapping_mul" => BinOp::Mul,
            _ => return None,
        };
        Some((op, int))
    }

    /// The receiver type's name and the [`ScalarNat`] of a native
    /// `i64.max`, `char.len_utf8` and the like.
    fn scalar_nat_name(name: &str) -> Option<(&str, ScalarNat)> {
        let (ty, method) = name.split_once('.')?;
        let op = match method {
            "max" => ScalarNat::Max,
            "min" => ScalarNat::Min,
            "abs" => ScalarNat::Abs,
            "count_ones" => ScalarNat::CountOnes,
            "len_utf8" => ScalarNat::LenUtf8,
            _ => return None,
        };
        Some((ty, op))
    }

    /// The integer type and `Option` variants of a call of the library's
    /// `Range[{int}].next` on a reference to a range, returning `ret`.
    /// `u128` is left to the general call: an `Int` holds an `i128`.
    fn range_next(&self, name: &str, recv: Ty, ret: Ty) -> Option<(IntTy, u32, u32)> {
        let range = self.tys.pointee(recv)?;
        let TyKind::Adt(a) = self.tys.kind(range) else {
            return None;
        };
        let def = self.tys.adt(a);
        if def.user || def.is_enum || def.name != "Range" {
            return None;
        }
        let int = self.tys.int_ty(self.field_ty(range, None, 0)?)?;
        if int == IntTy::U128
            || self.tys.int_ty(self.field_ty(range, None, 1)?) != Some(int)
            || name != format!("Range[{}].next", int.name())
            || !self.program.bodies.contains_key(name)
        {
            return None;
        }
        let TyKind::Adt(o) = self.tys.kind(ret) else {
            return None;
        };
        let opt = self.tys.adt(o);
        let at = |n: &str| opt.variants.iter().position(|v| v.name == n);
        let (some, none) = (at("Some")? as u32, at("None")? as u32);
        if opt.user
            || opt.name != "Option"
            || self.tys.int_ty(self.field_ty(ret, Some(some), 0)?) != Some(int)
        {
            return None;
        }
        Some((int, some, none))
    }

    /// A decoded native call: the general call's steps for a function
    /// with no body, in the same order.
    pub(super) fn native_call(
        &mut self,
        body: &Body,
        kind: &TerminatorKind,
        ret_ty: Ty,
    ) -> R<Option<BasicBlock>> {
        let TerminatorKind::Call {
            func:
                Operand::Const(Const {
                    kind: ConstKind::FnDef(inst),
                    ..
                }),
            args,
            destination,
            target,
            ..
        } = kind
        else {
            unreachable!("decoded from a call of a function item");
        };
        let name = inst.name.as_str();
        let mut vals = Vec::with_capacity(args.len());
        let mut arg_tys = Vec::with_capacity(args.len());
        for a in args {
            let (v, t) = self.operand(body, a)?;
            vals.push(v);
            arg_tys.push(t);
        }
        let v = self.native_scoped(name, vals, &arg_tys, ret_ty)?;
        let v = self.native_result(name, v);
        let ret = self.inline_str(v, ret_ty)?;
        self.finish_call(body, destination, target, ret, name)
    }

    /// `dst = v`, for a local whose type owns nothing to drop: what it held
    /// goes, its buffer kept for reuse.
    #[inline(always)]
    fn set_local(&mut self, dst: u32, v: Value) {
        let old = std::mem::replace(&mut self.locals()[dst as usize], v);
        self.recycle_value(old);
    }

    #[inline(always)]
    fn locals(&mut self) -> &mut Vec<Value> {
        &mut self.frames.last_mut().expect("frame").locals
    }

    /// `dst = (v, overflow)`, a checked step's pair, in the pair already
    /// there or in a reused buffer.
    #[inline(always)]
    fn store_checked(&mut self, dst: u32, v: Value, overflow: bool) {
        if store_checked_in_place(&mut self.locals()[dst as usize], &v, overflow) {
            return;
        }
        let mut pair = self.small_buf();
        pair.push(v);
        pair.push(Value::Bool(overflow));
        let old = std::mem::replace(&mut self.locals()[dst as usize], Value::Agg(pair));
        self.recycle_value(old);
    }

    /// The scalar at `src`, when it is initialized; reading it changes
    /// nothing (a move is finished by [`Interp::take`]).
    #[inline(always)]
    fn peek(&self, src: Src) -> Option<Scalar> {
        let locals = &self.frames.last()?.locals;
        match src {
            Src::Local(l, _) => Scalar::of(locals.get(l as usize)?),
            Src::Field(l, f) => match locals.get(l as usize)? {
                Value::Agg(fs) => Scalar::of(fs.get(f as usize)?),
                _ => None,
            },
            Src::Deref(l) => match locals.get(l as usize)? {
                Value::Ref(a) => Scalar::of(self.slot_ref(a).ok()?),
                _ => None,
            },
            Src::DerefField(l, f) => Scalar::of(self.deref_field(l, f)?),
            Src::DerefFieldDeref(l, f) => match self.deref_field(l, f)? {
                Value::Ref(a) => Scalar::of(self.slot_ref(a).ok()?),
                _ => None,
            },
            Src::Const(c) => Some(c),
        }
    }

    /// Field `f` of the aggregate local `l`'s reference points at.
    #[inline(always)]
    fn deref_field(&self, l: u32, f: u32) -> Option<&Value> {
        match self.frames.last()?.locals.get(l as usize)? {
            Value::Ref(a) => match self.slot_ref(a).ok()? {
                Value::Agg(fs) => fs.get(f as usize),
                _ => None,
            },
            _ => None,
        }
    }

    #[inline(always)]
    fn peek_int(&self, src: Src) -> Option<i128> {
        match self.peek(src)? {
            Scalar::Int(i) => Some(i),
            _ => None,
        }
    }

    /// Finishes reading `src`: a moved local is left uninitialized.
    #[inline(always)]
    fn take(&mut self, src: Src) {
        if let Src::Local(l, true) = src {
            self.locals()[l as usize] = Value::Uninit;
        }
    }

    /// Runs a decoded statement; `false` leaves it, untouched, to the
    /// general statement.
    #[inline(always)]
    pub(super) fn fast_op(&mut self, op: &Op) -> bool {
        match *op {
            Op::Use { dst, src } => {
                let Some(v) = self.peek(src) else {
                    return false;
                };
                self.take(src);
                Value::overwrite(&mut self.locals()[dst as usize], v.value());
                true
            }
            Op::Int { dst, op, a, b, int } => {
                let (Some(x), Some(y)) = (self.peek_int(a), self.peek_int(b)) else {
                    return false;
                };
                let Some((v, false)) = int_op(op, x, y, int) else {
                    return false;
                };
                self.take(a);
                self.take(b);
                Value::overwrite(&mut self.locals()[dst as usize], v);
                true
            }
            Op::Checked { dst, op, a, b, int } => {
                let (Some(x), Some(y)) = (self.peek_int(a), self.peek_int(b)) else {
                    return false;
                };
                let Some((v, overflow)) = int_op(op, x, y, int) else {
                    return false;
                };
                self.take(a);
                self.take(b);
                self.store_checked(dst, v, overflow);
                true
            }
            Op::IntCast { dst, src, int } => {
                let Some(x) = self.peek_int(src) else {
                    return false;
                };
                self.take(src);
                Value::overwrite(&mut self.locals()[dst as usize], Value::Int(wrap(x, int)));
                true
            }
            Op::Reborrow { dst, src } => {
                let Some(Value::Ref(a)) =
                    self.frames.last().and_then(|f| f.locals.get(src as usize))
                else {
                    return false;
                };
                // The general step checks the place is still there.
                if self.slot_ref(a).is_err() {
                    return false;
                }
                let r = Value::Ref(a.clone());
                let slot = &mut self.locals()[dst as usize];
                if !matches!(slot, Value::Uninit | Value::Ref(_)) {
                    return false;
                }
                *slot = r;
                true
            }
            Op::Unary { dst, op, src, int } => {
                let v = match (op, self.peek(src), int) {
                    (UnOp::Not, Some(Scalar::Bool(b)), None) => Value::Bool(!b),
                    (UnOp::Not, Some(Scalar::Int(i)), Some(it)) => Value::Int(wrap(!i, it)),
                    (UnOp::Neg, Some(Scalar::Int(i)), Some(it)) => match i.overflowing_neg() {
                        (r, false) if wrap(r, it) == r => Value::Int(r),
                        _ => return false,
                    },
                    _ => return false,
                };
                self.take(src);
                Value::overwrite(&mut self.locals()[dst as usize], v);
                true
            }
            Op::Tuple { dst, ref parts } => {
                let mut vals = self.small_buf();
                for &p in parts.iter() {
                    let Some(v) = self.peek(p) else {
                        return false;
                    };
                    vals.push(v.value());
                }
                for &p in parts.iter() {
                    self.take(p);
                }
                self.locals()[dst as usize] = Value::Agg(vals);
                true
            }
            Op::RefLocal { dst, src } => {
                let fi = self.frames.len() - 1;
                let f = &self.frames[fi];
                if !matches!(f.locals[dst as usize], Value::Uninit | Value::Ref(_)) {
                    return false;
                }
                let r = Value::Ref(Addr {
                    root: Root::Local {
                        frame: fi,
                        id: f.id,
                        local: Local(src),
                    },
                    path: Path::new(),
                });
                self.locals()[dst as usize] = r;
                true
            }
            Op::Store { dst, src } => {
                let Some(v) = self.peek(src) else {
                    return false;
                };
                let Some(Value::Ref(a)) =
                    self.frames.last().and_then(|f| f.locals.get(dst as usize))
                else {
                    return false;
                };
                let a = a.clone();
                match self.slot_ref(&a) {
                    Ok(old) if old.is_plain() => {}
                    _ => return false,
                }
                self.take(src);
                match self.slot_mut(&a) {
                    Ok(slot) => Value::overwrite(slot, v.value()),
                    Err(_) => unreachable!("the slot was just read"),
                }
                true
            }
            Op::CopyLocal { dst, src } => {
                let locals = self.locals();
                let v = match locals[src as usize] {
                    Value::Int(i) => Value::Int(i),
                    Value::Bool(b) => Value::Bool(b),
                    Value::Char(c) => Value::Char(c),
                    Value::Unit => Value::Unit,
                    _ => return false,
                };
                Value::overwrite(&mut locals[dst as usize], v);
                true
            }
            Op::IntLL { dst, op, a, b, int } => {
                let locals = self.locals();
                let (&Value::Int(x), &Value::Int(y)) = (&locals[a as usize], &locals[b as usize])
                else {
                    return false;
                };
                let Some((v, false)) = int_op(op, x, y, int) else {
                    return false;
                };
                Value::overwrite(&mut locals[dst as usize], v);
                true
            }
            Op::IntLC { dst, op, a, b, int } => {
                let locals = self.locals();
                let Value::Int(x) = locals[a as usize] else {
                    return false;
                };
                let Some((v, false)) = int_op(op, x, b, int) else {
                    return false;
                };
                Value::overwrite(&mut locals[dst as usize], v);
                true
            }
            Op::CheckedLL { dst, op, a, b, int } => {
                let locals = self.locals();
                let (&Value::Int(x), &Value::Int(y)) = (&locals[a as usize], &locals[b as usize])
                else {
                    return false;
                };
                let Some((v, overflow)) = int_op(op, x, y, int) else {
                    return false;
                };
                self.store_checked(dst, v, overflow);
                true
            }
            Op::CheckedLC { dst, op, a, b, int } => {
                let locals = self.locals();
                let Value::Int(x) = locals[a as usize] else {
                    return false;
                };
                let Some((v, overflow)) = int_op(op, x, b, int) else {
                    return false;
                };
                self.store_checked(dst, v, overflow);
                true
            }
            Op::Fused => true,
            Op::FromPair { dst, pair } => {
                let locals = self.locals();
                match &locals[pair as usize] {
                    Value::Uninit => true,
                    Value::Agg(fs) => match fs.first() {
                        Some(&Value::Int(i)) => {
                            Value::overwrite(&mut locals[dst as usize], Value::Int(i));
                            true
                        }
                        _ => false,
                    },
                    _ => false,
                }
            }
            Op::Live(l) => {
                self.locals()[l as usize] = Value::Uninit;
                true
            }
            Op::DeadPlain(l) => {
                Value::overwrite(&mut self.locals()[l as usize], Value::Uninit);
                true
            }
            Op::DeadNoDrop(l) => {
                let old = std::mem::replace(&mut self.locals()[l as usize], Value::Uninit);
                self.recycle_value(old);
                true
            }
            Op::StoreField { dst, field, src } => {
                let Some(v) = self.peek(src) else {
                    return false;
                };
                let Some(Value::Ref(a)) =
                    self.frames.last().and_then(|f| f.locals.get(dst as usize))
                else {
                    return false;
                };
                let a = a.clone();
                match self.slot_mut(&a) {
                    Ok(Value::Agg(fs)) => match fs.get_mut(field as usize) {
                        Some(slot) if slot.is_plain() => Value::overwrite(slot, v.value()),
                        _ => return false,
                    },
                    _ => return false,
                }
                self.take(src);
                true
            }
            Op::RefField { dst, src, field } => {
                let Some(Value::Ref(a)) =
                    self.frames.last().and_then(|f| f.locals.get(src as usize))
                else {
                    return false;
                };
                // The general step walks to an aggregate that has the field.
                // A boxed field's value is in its box (B-2026-11-14-61).
                let r = match self.slot_ref(a) {
                    Ok(Value::Agg(fs)) => match fs.get(field as usize) {
                        Some(Value::Boxed(b)) => Value::Ref(Addr {
                            root: Root::Heap(*b),
                            path: Path::new(),
                        }),
                        Some(_) => Value::Ref(a.child(u64::from(field))),
                        None => return false,
                    },
                    _ => return false,
                };
                self.set_local(dst, r);
                true
            }
            Op::RefFieldDeref { dst, src, field } => {
                let Some(Value::Ref(b)) = self.deref_field(src, field) else {
                    return false;
                };
                let r = Value::Ref(b.clone());
                self.set_local(dst, r);
                true
            }
            Op::DiscrDeref { dst, src } => {
                let Some(Value::Ref(a)) =
                    self.frames.last().and_then(|f| f.locals.get(src as usize))
                else {
                    return false;
                };
                let v = match self.slot_ref(a) {
                    Ok(&Value::Variant(v, _)) => v,
                    _ => return false,
                };
                Value::overwrite(&mut self.locals()[dst as usize], Value::Int(i128::from(v)));
                true
            }
            Op::RefVariantField {
                dst,
                src,
                variant,
                field,
            } => {
                let Some(Value::Ref(a)) =
                    self.frames.last().and_then(|f| f.locals.get(src as usize))
                else {
                    return false;
                };
                // As the general step: the variant must be the one held,
                // and a boxed field's value is in its box.
                let r = match self.slot_ref(a) {
                    Ok(Value::Variant(cur, fs)) if *cur == variant => {
                        match fs.get(field as usize) {
                            Some(Value::Boxed(b)) => Value::Ref(Addr {
                                root: Root::Heap(*b),
                                path: Path::new(),
                            }),
                            Some(Value::Uninit) | None => return false,
                            Some(_) => Value::Ref(a.child(u64::from(field))),
                        }
                    }
                    _ => return false,
                };
                self.set_local(dst, r);
                true
            }
            Op::Discr { dst, src } => {
                let locals = self.locals();
                let Value::Variant(v, _) = locals[src as usize] else {
                    return false;
                };
                Value::overwrite(&mut locals[dst as usize], Value::Int(i128::from(v)));
                true
            }
            Op::VariantField {
                dst,
                src,
                variant,
                field,
            } => {
                let mut buf = self.small_buf();
                let locals = self.locals();
                let v = match &locals[src as usize] {
                    Value::Variant(cur, fs) if *cur == variant => match fs.get(field as usize) {
                        Some(v @ Value::Ref(_)) => v.clone(),
                        // A tuple of scalars, copied.
                        Some(Value::Agg(ts)) if ts.iter().all(|t| Scalar::of(t).is_some()) => {
                            buf.extend(ts.iter().map(Value::copy));
                            Value::Agg(std::mem::take(&mut buf))
                        }
                        Some(v) => match Scalar::of(v) {
                            Some(x) => x.value(),
                            None => {
                                self.give_back(buf);
                                return false;
                            }
                        },
                        None => {
                            self.give_back(buf);
                            return false;
                        }
                    },
                    _ => {
                        self.give_back(buf);
                        return false;
                    }
                };
                self.give_back(buf);
                self.set_local(dst, v);
                true
            }
            Op::CopyNoDrop { dst, src, moved } => {
                let v = if moved {
                    // The general move refuses a value not wholly there.
                    if !self.locals()[src as usize].fully_init() {
                        return false;
                    }
                    std::mem::replace(&mut self.locals()[src as usize], Value::Uninit)
                } else {
                    let mut buf = self.small_buf();
                    let v = match &self.locals()[src as usize] {
                        Value::Variant(k, fs) if shallow_copy(fs, &mut buf) => {
                            Value::Variant(*k, std::mem::take(&mut buf))
                        }
                        Value::Agg(fs) if shallow_copy(fs, &mut buf) => {
                            Value::Agg(std::mem::take(&mut buf))
                        }
                        v @ Value::Ref(_) => v.clone(),
                        _ => {
                            self.give_back(buf);
                            return false;
                        }
                    };
                    self.give_back(buf);
                    v
                };
                self.set_local(dst, v);
                true
            }
            Op::Adt {
                dst,
                variant,
                ref parts,
            } => {
                let Some(vals) = self.read_args(parts) else {
                    return false;
                };
                let v = match variant {
                    Some(k) => Value::Variant(k, vals),
                    None => Value::Agg(vals),
                };
                self.set_local(dst, v);
                true
            }
            Op::BoolToInt { dst, src } => {
                let Some(Scalar::Bool(b)) = self.peek(src) else {
                    return false;
                };
                self.take(src);
                Value::overwrite(&mut self.locals()[dst as usize], Value::Int(i128::from(b)));
                true
            }
            Op::DeadIfEmpty(l) => {
                let slot = &mut self.locals()[l as usize];
                if !slot.is_plain() {
                    return false;
                }
                Value::overwrite(slot, Value::Uninit);
                true
            }
            Op::RefLocalField { dst, src, field } => {
                let fi = self.frames.len() - 1;
                let f = &self.frames[fi];
                if !matches!(f.locals[dst as usize], Value::Uninit | Value::Ref(_)) {
                    return false;
                }
                // A boxed field's value is in its box: the general step.
                match &f.locals[src as usize] {
                    Value::Agg(fs)
                        if fs
                            .get(field as usize)
                            .is_some_and(|v| !matches!(v, Value::Boxed(_))) => {}
                    _ => return false,
                }
                let r = Value::Ref(
                    Addr {
                        root: Root::Local {
                            frame: fi,
                            id: f.id,
                            local: Local(src),
                        },
                        path: Path::new(),
                    }
                    .child(u64::from(field)),
                );
                self.set_local(dst, r);
                true
            }
            Op::MoveLocal { dst, src } => {
                let locals = self.locals();
                // The general move refuses a value not wholly there, and
                // the general store one over a value still owned.
                if !locals[dst as usize].is_plain() || !locals[src as usize].init_for_read() {
                    return false;
                }
                let v = std::mem::replace(&mut locals[src as usize], Value::Uninit);
                Value::overwrite(&mut locals[dst as usize], v);
                true
            }
            Op::MoveVariantField {
                dst,
                src,
                variant,
                field,
            } => {
                let locals = self.locals();
                if !locals[dst as usize].is_plain() {
                    return false;
                }
                let Value::Variant(cur, fs) = &mut locals[src as usize] else {
                    return false;
                };
                // Moving a boxed field out frees its box: the general step.
                let Some(slot) = fs.get_mut(field as usize) else {
                    return false;
                };
                if *cur != variant || matches!(slot, Value::Boxed(_)) || !slot.init_for_read() {
                    return false;
                }
                let v = std::mem::replace(slot, Value::Uninit);
                Value::overwrite(&mut locals[dst as usize], v);
                true
            }
            Op::AdtOwned {
                dst,
                variant,
                ref parts,
            } => {
                if !self.locals()[dst as usize].is_plain() {
                    return false;
                }
                let Some(vals) = self.read_args(parts) else {
                    return false;
                };
                let v = match variant {
                    Some(k) => Value::Variant(k, vals),
                    None => Value::Agg(vals),
                };
                Value::overwrite(&mut self.locals()[dst as usize], v);
                true
            }
            Op::StoreFieldMove { dst, field, src } => {
                let Some(f) = self.frames.last() else {
                    return false;
                };
                let (Some(Value::Ref(a)), Some(v)) =
                    (f.locals.get(dst as usize), f.locals.get(src as usize))
                else {
                    return false;
                };
                if !v.init_for_read() {
                    return false;
                }
                let a = a.clone();
                match self.slot_mut(&a) {
                    Ok(Value::Agg(fs)) if fs.get(field as usize).is_some_and(Value::is_plain) => {}
                    _ => return false,
                }
                let v = std::mem::replace(&mut self.locals()[src as usize], Value::Uninit);
                if let Ok(Value::Agg(fs)) = self.slot_mut(&a) {
                    Value::overwrite(&mut fs[field as usize], v);
                }
                true
            }
            Op::General => false,
        }
    }

    /// The block a decoded terminator goes to, or `None` to run the
    /// general one.
    #[inline(always)]
    pub(super) fn fast_term(&mut self, term: &Term, kind: &TerminatorKind) -> Option<BasicBlock> {
        match (term, kind) {
            (Term::Goto(t), _) => Some(*t),
            (&Term::SwitchBool(l), TerminatorKind::SwitchInt { targets, .. }) => {
                let Value::Bool(b) = self.locals()[l as usize] else {
                    return None;
                };
                Some(pick(targets, b as u128))
            }
            (&Term::SwitchFlag(l), TerminatorKind::SwitchInt { targets, .. }) => {
                let Value::Agg(fs) = &self.locals()[l as usize] else {
                    return None;
                };
                let Some(&Value::Bool(b)) = fs.get(1) else {
                    return None;
                };
                Some(pick(targets, b as u128))
            }
            (Term::Switch { src, int }, TerminatorKind::SwitchInt { targets, .. }) => {
                let bits = match (self.peek(*src)?, int) {
                    (Scalar::Bool(b), None) => b as u128,
                    (Scalar::Char(c), None) => c as u128,
                    (Scalar::Int(i), Some(it)) => to_bits(i, *it),
                    _ => return None,
                };
                self.take(*src);
                Some(pick(targets, bits))
            }
            (
                &Term::Checked {
                    dst,
                    pair,
                    op,
                    a,
                    b,
                    int,
                    ok,
                },
                _,
            ) => {
                let (x, y) = (self.peek_int(a)?, self.peek_int(b)?);
                let (v, false) = int_op(op, x, y, int)? else {
                    return None;
                };
                self.take(a);
                self.take(b);
                let locals = self.locals();
                if !matches!(locals[pair as usize], Value::Uninit) {
                    locals[pair as usize] = Value::Uninit;
                }
                Value::overwrite(&mut locals[dst as usize], v);
                Some(ok)
            }
            (
                &Term::WrapInt {
                    dst,
                    op,
                    a,
                    b,
                    int,
                    target,
                },
                _,
            ) => {
                let (x, y) = (self.peek_int(a)?, self.peek_int(b)?);
                let r = match op {
                    BinOp::Add => x.wrapping_add(y),
                    BinOp::Sub => x.wrapping_sub(y),
                    _ => x.wrapping_mul(y),
                };
                if !self.locals()[dst as usize].is_plain() {
                    return None;
                }
                self.take(a);
                self.take(b);
                Value::overwrite(&mut self.locals()[dst as usize], Value::Int(wrap(r, int)));
                Some(target)
            }
            (
                &Term::VecLen {
                    dst,
                    recv,
                    moved,
                    target,
                },
                _,
            ) => {
                let len = {
                    let mut v = self.frames.last()?.locals.get(recv as usize)?;
                    // `box_behind`: through references to the box.
                    let id = loop {
                        match v {
                            Value::Box(a) => break *a,
                            Value::Ref(addr) => v = self.slot_ref(addr).ok()?,
                            _ => return None,
                        }
                    };
                    match self.heap.get(id.0 as usize) {
                        Some(Some(obj)) => match &obj.value {
                            Value::Agg(fs) => fs.len() as i128,
                            _ => return None,
                        },
                        _ => return None,
                    }
                };
                let locals = self.locals();
                if !locals[dst as usize].is_plain() {
                    return None;
                }
                if moved {
                    locals[recv as usize] = Value::Uninit;
                }
                Value::overwrite(&mut self.locals()[dst as usize], Value::Int(len));
                Some(target)
            }
            (
                &Term::Text {
                    dst,
                    recv,
                    moved,
                    at,
                    target,
                },
                _,
            ) => {
                let i = match at {
                    Some(at) => Some(self.peek_int(at)?),
                    None => None,
                };
                let v = {
                    let mut v = self.frames.last()?.locals.get(recv as usize)?;
                    // `str_ref`: the text held in place, behind references
                    // or in a box.
                    let s = loop {
                        match v {
                            Value::Str(s) => break s,
                            Value::Box(a) => match self.heap.get(a.0 as usize) {
                                Some(Some(obj)) => match &obj.value {
                                    Value::Str(s) => break s,
                                    _ => return None,
                                },
                                _ => return None,
                            },
                            Value::Ref(addr) => v = self.slot_ref(addr).ok()?,
                            _ => return None,
                        }
                    };
                    match i {
                        None => Value::Int(s.len() as i128),
                        // Out of range or off a char boundary: the general
                        // call panics.
                        Some(i) => Value::Char(s.get(usize::try_from(i).ok()?..)?.chars().next()?),
                    }
                };
                let locals = self.locals();
                if !locals[dst as usize].is_plain() {
                    return None;
                }
                if moved {
                    locals[recv as usize] = Value::Uninit;
                }
                if let Some(at) = at {
                    self.take(at);
                }
                Value::overwrite(&mut self.locals()[dst as usize], v);
                Some(target)
            }
            (
                &Term::ScalarNat {
                    dst,
                    op,
                    a,
                    b,
                    int,
                    target,
                },
                _,
            ) => {
                let x = self.peek(a)?;
                let r = match (op, x, int) {
                    (ScalarNat::LenUtf8, Scalar::Char(c), _) => c.len_utf8() as i128,
                    // A literal operand past `i64::MAX` arrives as an
                    // `i64` bit pattern, read back at the receiver's width
                    // as the general call reads it (B-2026-10-15-54).
                    (ScalarNat::Max | ScalarNat::Min, Scalar::Int(x), Some(int)) => {
                        let (x, y) = (wrap(x, int), wrap(self.peek_int(b?)?, int));
                        if matches!(op, ScalarNat::Max) {
                            x.max(y)
                        } else {
                            x.min(y)
                        }
                    }
                    (ScalarNat::Abs, Scalar::Int(x), Some(int)) => {
                        let v = x.checked_abs()?;
                        if wrap(v, int) != v {
                            return None;
                        }
                        v
                    }
                    (ScalarNat::CountOnes, Scalar::Int(x), Some(int)) => {
                        i128::from(to_bits(x, int).count_ones())
                    }
                    _ => return None,
                };
                if !self.locals()[dst as usize].is_plain() {
                    return None;
                }
                self.take(a);
                if let Some(b) = b {
                    self.take(b);
                }
                Value::overwrite(&mut self.locals()[dst as usize], Value::Int(r));
                Some(target)
            }
            (
                &Term::VecIndex {
                    dst,
                    recv,
                    moved,
                    index,
                    target,
                },
                _,
            ) => {
                let i = self.peek_int(index)?;
                let id = {
                    let locals = &self.frames.last()?.locals;
                    let mut v = locals.get(recv as usize)?;
                    // `box_behind`: through references to the box.
                    loop {
                        match v {
                            Value::Box(a) => break *a,
                            Value::Ref(addr) => v = self.slot_ref(addr).ok()?,
                            _ => return None,
                        }
                    }
                };
                let len = match self.heap.get(id.0 as usize) {
                    Some(Some(obj)) => match &obj.value {
                        Value::Agg(fs) => fs.len() as i128,
                        _ => return None,
                    },
                    _ => return None,
                };
                if i < 0 || i >= len {
                    return None;
                }
                let locals = self.locals();
                if !matches!(locals[dst as usize], Value::Uninit | Value::Ref(_)) {
                    return None;
                }
                if moved {
                    locals[recv as usize] = Value::Uninit;
                }
                self.take(index);
                self.locals()[dst as usize] = Value::Ref(Addr {
                    root: Root::Heap(id),
                    path: Path::from_slice(&[i as u64]),
                });
                Some(target)
            }
            (
                &Term::RangeNext {
                    dst,
                    recv,
                    moved,
                    int,
                    target,
                    some,
                    none,
                },
                _,
            ) => {
                let Value::Ref(at) = self.frames.last()?.locals.get(recv as usize)? else {
                    return None;
                };
                let at = at.clone();
                let (start, end) = match self.slot_ref(&at).ok()? {
                    Value::Agg(fs) => match fs.as_slice() {
                        [Value::Int(s), Value::Int(e)] => (*s, *e),
                        _ => return None,
                    },
                    _ => return None,
                };
                let v = if start >= end {
                    Value::Variant(none, Vec::new())
                } else {
                    let Value::Agg(fs) = self.slot_mut(&at).ok()? else {
                        return None;
                    };
                    // `start < end`, so the step cannot overflow.
                    fs[0] = Value::Int(wrap(start + 1, int));
                    let mut payload = self.small_buf();
                    payload.push(Value::Int(start));
                    Value::Variant(some, payload)
                };
                if moved {
                    self.locals()[recv as usize] = Value::Uninit;
                }
                self.set_local(dst, v);
                Some(target)
            }
            (
                &Term::VecGet {
                    dst,
                    recv,
                    moved,
                    index,
                    target,
                    some,
                    none,
                },
                _,
            ) => {
                let i = self.peek_int(index)?;
                let id = self.box_of_local(recv)?;
                let found = match self.heap.get(id.0 as usize) {
                    Some(Some(obj)) => match &obj.value {
                        // An element that is itself a reference is the
                        // result (`collapse_ref_of_ref`): the general call.
                        Value::Agg(fs) => match usize::try_from(i).ok().and_then(|i| fs.get(i)) {
                            Some(Value::Ref(_)) => return None,
                            Some(_) => true,
                            None => false,
                        },
                        _ => return None,
                    },
                    _ => return None,
                };
                if moved {
                    self.locals()[recv as usize] = Value::Uninit;
                }
                self.take(index);
                let v = if found {
                    let mut payload = self.small_buf();
                    payload.push(Value::Ref(Addr {
                        root: Root::Heap(id),
                        path: Path::from_slice(&[i as u64]),
                    }));
                    Value::Variant(some, payload)
                } else {
                    Value::Variant(none, Vec::new())
                };
                self.set_local(dst, v);
                Some(target)
            }
            _ => None,
        }
    }

    /// The `Vec` box local `recv` holds, through any references to it.
    #[inline(always)]
    fn box_of_local(&self, recv: u32) -> Option<AllocId> {
        let mut v = self.frames.last()?.locals.get(recv as usize)?;
        loop {
            match v {
                Value::Box(a) => return Some(*a),
                Value::Ref(addr) => v = self.slot_ref(addr).ok()?,
                _ => return None,
            }
        }
    }

    /// Runs a decoded call through an erased function value; `None`, with
    /// nothing changed, leaves it to the general terminator.
    pub(super) fn fast_erased_call(
        &mut self,
        f: u32,
        args: &[Arg],
        dst: u32,
        target: BasicBlock,
    ) -> Option<R<Option<BasicBlock>>> {
        let program: &'a Program = self.program;
        let (slot, found) = {
            let Value::Ref(a) = self.frames.last()?.locals.get(f as usize)? else {
                return None;
            };
            let Value::Erased {
                body: name,
                env: Some((slot, _)),
            } = self.slot_ref(a).ok()?
            else {
                return None;
            };
            let key = (name.as_ptr() as usize, name.len());
            let found = self
                .erased_index
                .get(&key)
                .copied()
                .filter(|&i| self.erased_callees[i].0 == name.as_str());
            match found {
                Some(i) => (*slot, Ok(i)),
                None => (
                    *slot,
                    Err((key, program.bodies.get_key_value(name.as_str())?)),
                ),
            }
        };
        let ix = match found {
            Ok(i) => i,
            Err((key, (name, body))) => {
                if let Some(i) = self
                    .erased_callees
                    .iter()
                    .position(|e| e.0 == name.as_str())
                {
                    self.erased_index.insert(key, i);
                    return self.fast_erased_call_at(i, slot, args, dst, target);
                }
                let tys = self.tys;
                let by_ref = |l: Local| {
                    matches!(
                        tys.kind(body.local(l).ty),
                        TyKind::Ref(_) | TyKind::MutRef(_) | TyKind::RawPtr { .. }
                    )
                };
                let mut params = body.args();
                let env_by_ref = params.next().is_some_and(|l| {
                    matches!(
                        tys.kind(body.local(l).ty),
                        TyKind::Ref(_) | TyKind::MutRef(_)
                    )
                });
                let mut values = 0u64;
                for (i, l) in params.enumerate() {
                    if i >= 64 {
                        return None;
                    }
                    if !by_ref(l) {
                        values |= 1 << i;
                    }
                }
                self.erased_callees
                    .push((name.as_str(), body, env_by_ref, values));
                let i = self.erased_callees.len() - 1;
                self.erased_index.insert(key, i);
                i
            }
        };
        self.fast_erased_call_at(ix, slot, args, dst, target)
    }

    /// [`Interp::fast_erased_call`] of `erased_callees[ix]`, whose
    /// environment is in heap slot `slot`.
    fn fast_erased_call_at(
        &mut self,
        ix: usize,
        slot: AllocId,
        args: &[Arg],
        dst: u32,
        target: BasicBlock,
    ) -> Option<R<Option<BasicBlock>>> {
        let (name, body, env_by_ref, values) = self.erased_callees[ix];
        // A closure that takes its environment by value, a reference
        // argument lent to a parameter that takes a copy, or a scalar
        // passed to a parameter that borrows it (B-2026-11-16-232): the
        // general call, which adapts both.
        if !env_by_ref
            || args.len() + 1 != body.arg_count
            || args.iter().enumerate().any(|(i, a)| {
                matches!(a, Arg::Tuple(..) | Arg::Move(_))
                    || matches!(a, Arg::Ref(..)) && values >> i & 1 == 1
                    || matches!(a, Arg::Scalar(_)) && values >> i & 1 == 0
            })
        {
            return None;
        }
        let mut vals = self.read_args(args)?;
        vals.insert(
            0,
            Value::Ref(Addr {
                root: Root::Heap(slot),
                path: Path::new(),
            }),
        );
        self.calls += 1;
        let r = self.call_body(name, body, vals);
        self.calls -= 1;
        let ret = match r {
            Ok(v) => v,
            Err(e) => return Some(Err(e)),
        };
        if self.panic_unwinding() {
            self.recycle_value(ret);
            return Some(Err(Stop::Abort(AbortReason::Panic)));
        }
        self.set_local(dst, ret);
        Some(Ok(Some(target)))
    }
}

/// How many times `body` names each local: as a place written or read, an
/// index, or a borrow. Storage markers do not count.
fn mentions(body: &Body) -> Vec<u32> {
    fn place(n: &mut [u32], p: &Place) {
        n[p.local.index()] += 1;
        for e in &p.projection {
            if let ProjElem::Index(l) = e {
                n[l.index()] += 1;
            }
        }
    }
    fn operand(n: &mut [u32], o: &Operand) {
        if let Operand::Copy(p) | Operand::Move(p) = o {
            place(n, p);
        }
    }
    let mut n = vec![0u32; body.locals.len()];
    for b in &body.blocks {
        for s in &b.statements {
            match &s.kind {
                StatementKind::Assign(p, rv) => {
                    place(&mut n, p);
                    match rv {
                        Rvalue::Ref(_, q)
                        | Rvalue::Retain(q)
                        | Rvalue::Discriminant(q)
                        | Rvalue::Len(q) => place(&mut n, q),
                        Rvalue::Use(o) | Rvalue::UnaryOp(_, o) | Rvalue::Cast(_, o, _) => {
                            operand(&mut n, o)
                        }
                        Rvalue::BinaryOp(_, x, y) | Rvalue::CheckedBinaryOp(_, x, y) => {
                            operand(&mut n, x);
                            operand(&mut n, y);
                        }
                        Rvalue::Aggregate(_, ops) => {
                            for o in ops {
                                operand(&mut n, o);
                            }
                        }
                        Rvalue::NullaryOp(..) => {}
                    }
                }
                StatementKind::SetDiscriminant(p, _)
                | StatementKind::FreeBox(p)
                | StatementKind::BorrowFlag(
                    FlagOp::Acquire { place: p, .. } | FlagOp::Check { place: p, .. },
                ) => place(&mut n, p),
                StatementKind::BorrowFlag(FlagOp::Release { .. })
                | StatementKind::StorageLive(_)
                | StatementKind::StorageDead(_)
                | StatementKind::Nop => {}
            }
        }
        match &b.terminator.kind {
            TerminatorKind::SwitchInt { discr, .. } => operand(&mut n, discr),
            TerminatorKind::Call {
                func,
                args,
                destination,
                ..
            } => {
                operand(&mut n, func);
                for o in args {
                    operand(&mut n, o);
                }
                place(&mut n, destination);
            }
            TerminatorKind::Drop { place: p, .. } => place(&mut n, p),
            TerminatorKind::Goto { .. }
            | TerminatorKind::Return
            | TerminatorKind::Abort { .. }
            | TerminatorKind::Unreachable => {}
        }
    }
    n
}

/// How many edges enter each block of `body`.
fn predecessors(body: &Body) -> Vec<u32> {
    let mut n = vec![0u32; body.blocks.len()];
    for b in &body.blocks {
        match &b.terminator.kind {
            TerminatorKind::Goto { target } | TerminatorKind::Drop { target, .. } => {
                n[target.index()] += 1
            }
            TerminatorKind::SwitchInt { targets, .. } => {
                for (_, t) in &targets.values {
                    n[t.index()] += 1;
                }
                n[targets.otherwise.index()] += 1;
            }
            TerminatorKind::Call { target, .. } => {
                if let Some(t) = target {
                    n[t.index()] += 1;
                }
            }
            TerminatorKind::Return | TerminatorKind::Abort { .. } | TerminatorKind::Unreachable => {
            }
        }
    }
    n
}

/// The block a `switchInt` on `bits` goes to.
#[inline(always)]
fn pick(targets: &SwitchTargets, bits: u128) -> BasicBlock {
    targets
        .values
        .iter()
        .find(|(v, _)| *v == bits)
        .map_or(targets.otherwise, |(_, b)| *b)
}
