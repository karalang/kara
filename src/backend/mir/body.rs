//! Places, operands, rvalues, and every terminator but `Drop`.
//!
//! Every value lives in memory: a place is a pointer, an operand is copied
//! from its place (or a constant materialized into a temporary), and an
//! assignment copies `size` bytes. A scalar is loaded only to compute with
//! it. The calls themselves are `call.rs`'s.

use inkwell::module::Linkage;
use inkwell::types::BasicTypeEnum;
use inkwell::values::{BasicValue, BasicValueEnum, IntValue, PointerValue, VectorValue};
use inkwell::{AtomicOrdering, AtomicRMWBinOp, FloatPredicate, IntPredicate};

use super::{Cx, R};
use crate::mir::layout::{self, SHARED_COUNTS, SHARED_STRONG_ONLY};
use crate::mir::place_ty::place_ty;
use crate::mir::ty::AdtId;
use crate::mir::ty::{FloatTy, IntTy, IntrinsicTy};
use crate::mir::{
    AbortReason, AggregateKind, BinOp, CastKind, Const, ConstKind, Local, NullOp, Operand, Place,
    ProjElem, Rvalue, Statement, StatementKind, StaticDef, TerminatorKind, Ty, TyKind, UnOp,
};

fn e<T: ToString>(x: T) -> String {
    x.to_string()
}

/// The most sites that share one abort block (`Cx::abort_with`).
const ABORT_BLOCK_SITES: u32 = 64;

impl<'ctx> Cx<'ctx, '_> {
    pub(super) fn statement(&mut self, s: &Statement) -> R<()> {
        match &s.kind {
            StatementKind::Assign(place, rv) => {
                let ty = self.place_type(place)?;
                let dst = self.place_ptr(place)?;
                self.rvalue(dst, place, ty, rv)
            }
            StatementKind::SetDiscriminant(place, v) => {
                let ty = self.place_type(place)?;
                let dst = self.place_ptr(place)?;
                self.store_tag(dst, ty, v.0)
            }
            // Storage is the function's for its whole life, so it emits
            // nothing.
            StatementKind::FreeBox(place) => self.free_box_of(place),
            StatementKind::BorrowFlag(op) => self.borrow_flag(op),
            StatementKind::StorageLive(_) | StatementKind::StorageDead(_) | StatementKind::Nop => {
                Ok(())
            }
        }
    }

    pub(super) fn terminator(&mut self, kind: &TerminatorKind) -> R<()> {
        match kind {
            TerminatorKind::Goto { target } => {
                self.builder
                    .build_unconditional_branch(self.blocks[target.index()])
                    .map_err(e)?;
            }
            TerminatorKind::SwitchInt { discr, targets } => {
                let ty = self.operand_type(discr)?;
                let v = self.operand_scalar(discr)?.into_int_value();
                let it = v.get_type();
                let cases: Vec<_> = targets
                    .values
                    .iter()
                    .map(|&(val, bb)| {
                        let lo = val as u64;
                        let c = if it.get_bit_width() > 64 {
                            it.const_int_arbitrary_precision(&[lo, (val >> 64) as u64])
                        } else {
                            it.const_int(lo, false)
                        };
                        (c, self.blocks[bb.index()])
                    })
                    .collect();
                let _ = ty;
                if self.switch_to_variant(v, targets)? {
                    return Ok(());
                }
                self.builder
                    .build_switch(v, self.blocks[targets.otherwise.index()], &cases)
                    .map_err(e)?;
            }
            TerminatorKind::Return => {
                self.give_back_all()?;
                match self.ret_by_value {
                    Some(Some(t)) => {
                        let v = self.builder.build_load(t, self.locals[0], "").map_err(e)?;
                        if let Some(i) = v.as_instruction_value() {
                            let _ = i.set_alignment(1);
                        }
                        self.builder.build_return(Some(&v)).map_err(e)?;
                    }
                    _ => {
                        self.builder.build_return(None).map_err(e)?;
                    }
                }
            }
            TerminatorKind::Call {
                func,
                args,
                destination,
                target,
                ..
            } => self.call(func, args, destination, *target)?,
            TerminatorKind::Abort { reason } => {
                self.abort_with(Self::abort_text(reason))?;
            }
            TerminatorKind::Unreachable => {
                self.builder.build_unreachable().map_err(e)?;
            }
            TerminatorKind::Drop { .. } => return Err("`Drop` is drop.rs's".into()),
        }
        Ok(())
    }

    /// A switch whose every arm only sets one local to a variant of a
    /// fieldless enum and goes on to one block, as `a.cmp(b)` on integers
    /// lowers: the variant is chosen with selects and stored, and the
    /// switch is not built. Left a switch, its arms join in a phi of
    /// constants, which jump threading follows into what reads the
    /// result: `x.cmp(y).then(i.cmp(j))` in a sort's comparator became a
    /// branch on `x > y` that a merge mispredicts half the time
    /// (B-2026-11-16-12). `KARAC_MIR_SWITCH_SELECT=0` keeps the switch.
    fn switch_to_variant(
        &mut self,
        v: IntValue<'ctx>,
        targets: &crate::mir::SwitchTargets,
    ) -> R<bool> {
        if targets.values.is_empty()
            || targets.values.len() > 3
            || std::env::var("KARAC_MIR_SWITCH_SELECT").as_deref() == Ok("0")
        {
            return Ok(false);
        }
        let body = self.cur()?;
        let arm = |bb: crate::mir::BasicBlock| {
            let b = &body.blocks[bb.index()];
            let TerminatorKind::Goto { target } = b.terminator.kind else {
                return None;
            };
            let mut set = None;
            for st in &b.statements {
                match &st.kind {
                    StatementKind::StorageLive(_)
                    | StatementKind::StorageDead(_)
                    | StatementKind::Nop => {}
                    StatementKind::Assign(
                        p,
                        Rvalue::Aggregate(AggregateKind::Adt { ty, variant }, ops),
                    ) if set.is_none() && ops.is_empty() && p.projection.is_empty() => {
                        set = Some((p.local, *ty, variant.0));
                    }
                    _ => return None,
                }
            }
            set.map(|(l, t, var)| (l, t, var, target))
        };
        let Some((local, ty, other, join)) = arm(targets.otherwise) else {
            return Ok(false);
        };
        let mut arms = Vec::new();
        for &(val, bb) in &targets.values {
            match arm(bb) {
                Some((l, t, var, j)) if l == local && t == ty && j == join => arms.push((val, var)),
                _ => return Ok(false),
            }
        }
        let fieldless = matches!(
            self.tys.tcx().adt_of(ty),
            Some((adt, _)) if adt.variants.iter().all(|v| v.fields.is_empty())
        );
        if !fieldless
            || layout::null_niche(self.tys, ty).is_some()
            || layout::enum_tag(self.tys, ty).is_none()
        {
            return Ok(false);
        }
        let it = v.get_type();
        let i32t = self.llcx.i32_type();
        let mut k = i32t.const_int(u64::from(other), false);
        for &(val, var) in arms.iter().rev() {
            let c = if it.get_bit_width() > 64 {
                it.const_int_arbitrary_precision(&[val as u64, (val >> 64) as u64])
            } else {
                it.const_int(val as u64, false)
            };
            let hit = self
                .builder
                .build_int_compare(IntPredicate::EQ, v, c, "")
                .map_err(e)?;
            k = self
                .builder
                .build_select(hit, i32t.const_int(u64::from(var), false), k, "")
                .map_err(e)?
                .into_int_value();
        }
        let dst = self.place_ptr(&Place::local(local))?;
        self.store_tag_dyn(dst, ty, k)?;
        self.builder
            .build_unconditional_branch(self.blocks[join.index()])
            .map_err(e)?;
        Ok(true)
    }

    /// What an abort for `reason` reports when no message was given.
    pub(super) fn abort_text(reason: &AbortReason) -> &'static str {
        match reason {
            AbortReason::Panic => "explicit panic",
            AbortReason::Overflow => "integer overflow",
            AbortReason::DivByZero => "division by zero",
            AbortReason::BoundsCheck => "index out of bounds",
            AbortReason::UnreachableArm => "entered unreachable code",
            AbortReason::ShiftOutOfRange => "shift amount out of range",
        }
    }

    /// `karac_mir_abort_at(msg, at)`, which does not return: `msg` (or a
    /// `panic`'s own message), at the place `debug.rs` names. The function
    /// has one such call per message, which each site jumps to with its
    /// place, so an overflow check costs a branch where it is rather than
    /// a call (and a function full of them stays small enough to inline).
    ///
    /// Inside a native call with a cancel exit, in a program that makes an
    /// isolating group, it is `karac_mir_panic_at` instead, which returns
    /// when a task of one takes the panic: the native's work ends there,
    /// and the call's cancel exit leaves (core-semantics §11.12).
    pub(super) fn abort_with(&mut self, msg: &str) -> R<()> {
        let (at, at_n) = self.abort_site()?;
        if let Some(exit) = self.contain_block() {
            let (s, n) = self.str_const(msg)?;
            self.rt("panic_at", &[s.into(), n.into(), at.into(), at_n.into()])?;
            self.builder.build_unconditional_branch(exit).map_err(e)?;
            return Ok(());
        }
        let here = self.builder.get_insert_block().ok_or("no block")?;
        // Shims and helpers are built outside `lower_body`, so a block is
        // shared only within the function it was made in. A block takes at
        // most `ABORT_BLOCK_SITES` sites, and the next site starts a new one:
        // a phi with thousands of incoming edges makes LLVM's SimplifyCFG
        // quadratic (1600 branchy statements: 9600 edges into one block,
        // SimplifyCFG 4.6 s; 0.14 s split 64 to a block, B-2026-12-03-88).
        // The newest block for the message is the one still filling.
        let func = here.get_parent();
        let i = match self.abort_blocks.iter().rposition(|a| {
            a.0 == msg && a.1.get_parent() == func && a.2.count_incoming() < ABORT_BLOCK_SITES
        }) {
            Some(i) => i,
            None => {
                let (s, n) = self.str_const(msg)?;
                let pt = self.ptr_ty();
                let i64t = self.llcx.i64_type();
                let f = self.extern_fn(
                    "karac_mir_abort_at",
                    self.llcx
                        .void_type()
                        .fn_type(&[pt.into(), i64t.into(), pt.into(), i64t.into()], false),
                );
                let block = self.llcx.append_basic_block(self.cur_fn()?, "abort");
                self.builder.position_at_end(block);
                let p = self.builder.build_phi(pt, "at").map_err(e)?;
                let l = self.builder.build_phi(i64t, "at.len").map_err(e)?;
                let (pv, lv) = (p.as_basic_value(), l.as_basic_value());
                self.builder
                    .build_call(f, &[s.into(), n.into(), pv.into(), lv.into()], "")
                    .map_err(e)?;
                self.builder.build_unreachable().map_err(e)?;
                self.builder.position_at_end(here);
                self.abort_blocks.push((msg.to_string(), block, p, l));
                self.abort_blocks.len() - 1
            }
        };
        let (_, block, p, l) = &self.abort_blocks[i];
        p.add_incoming(&[(&at, here)]);
        l.add_incoming(&[(&at_n, here)]);
        let block = *block;
        self.builder.build_unconditional_branch(block).map_err(e)?;
        Ok(())
    }

    // ── types ──────────────────────────────────────────────────────

    pub(super) fn place_type(&self, place: &Place) -> R<Ty> {
        Ok(place_ty(self.cur()?, self.tys, place)?.ty)
    }

    pub(super) fn operand_type(&self, op: &Operand) -> R<Ty> {
        match op {
            Operand::Copy(p) | Operand::Move(p) => self.place_type(p),
            Operand::Const(c) => Ok(c.ty),
        }
    }

    fn int_of(&self, ty: Ty) -> Option<IntTy> {
        match self.tys.kind(ty) {
            TyKind::Int(i) => Some(i),
            _ => None,
        }
    }

    // ── places ─────────────────────────────────────────────────────

    pub(super) fn projected_place_ptr(&mut self, place: &Place) -> R<PointerValue<'ctx>> {
        Ok(self.place_box(place)?.0)
    }

    /// A pointer to `place`'s storage, and the slot holding its box when
    /// the place is a boxed field ([`layout::boxed_field`]). An empty box
    /// slot on the way is filled, for a write after a move.
    pub(super) fn place_box(
        &mut self,
        place: &Place,
    ) -> R<(PointerValue<'ctx>, Option<PointerValue<'ctx>>)> {
        let body = self.cur()?;
        let mut slot = None;
        let mut ptr = self
            .locals
            .get(place.local.index())
            .copied()
            .ok_or_else(|| format!("no local {:?}", place.local))?;
        let mut ty = body.local(place.local).ty;
        let mut variant = None;
        for elem in &place.projection {
            match *elem {
                ProjElem::Field(f, fty) => {
                    let off =
                        layout::field_offset(self.tys, ty, variant, f.0).ok_or_else(|| {
                            format!("`{}` has no field {}", self.tys.display(ty), f.0)
                        })?;
                    // A field of a `shared` value is in the body its handle
                    // points at.
                    if let TyKind::Shared(_) = self.tys.kind(ty) {
                        let b = self.load_ptr(ptr)?;
                        let at = self.shared_body_off(ty).unwrap_or(SHARED_COUNTS);
                        ptr = self.offset(b, at)?;
                    }
                    let boxed = layout::boxed_field(self.tys, ty, variant, f.0);
                    ptr = self.offset(ptr, off)?;
                    slot = None;
                    if boxed {
                        slot = Some(ptr);
                        ptr = self.box_at(ptr, fty)?;
                    }
                    ty = fty;
                    variant = None;
                }
                ProjElem::Downcast(v) => variant = Some(v.0),
                ProjElem::Deref => {
                    slot = None;
                    let (p, t) = self.deref(ptr, ty)?;
                    ptr = p;
                    ty = t;
                    variant = None;
                }
                ProjElem::Index(l) => {
                    let lp = self.locals[l.index()];
                    let i = self.load_i64(lp)?;
                    let (p, t) = self.index(ptr, ty, i)?;
                    slot = None;
                    ptr = p;
                    ty = t;
                    variant = None;
                }
                ProjElem::ConstIndex(k) => {
                    let (p, t) = self.index(ptr, ty, self.i64(k))?;
                    slot = None;
                    ptr = p;
                    ty = t;
                    variant = None;
                }
                // The array's element `from`, which is where the
                // `Array[T, len]` of its elements from there starts (at most
                // one past the end, for an empty one) (B-2026-11-25-26).
                ProjElem::Subarray { from, len } => {
                    let (p, el) = self.index(ptr, ty, self.i64(from))?;
                    slot = None;
                    ptr = p;
                    ty = self.tys.intern(TyKind::Array(el, len));
                    variant = None;
                }
            }
        }
        Ok((ptr, slot))
    }

    /// `free_box(place)`: frees the box of the boxed field `place`, if it
    /// still holds one. Unlike [`Self::place_box`] it never makes one.
    fn free_box_of(&mut self, place: &Place) -> R<()> {
        let n = place.projection.len();
        let Some(&ProjElem::Field(f, _)) = place.projection.last() else {
            return Err("free_box of a place that is not a field".into());
        };
        let parent = Place {
            local: place.local,
            projection: place.projection[..n - 1].to_vec(),
        };
        let pt = place_ty(self.cur()?, self.tys, &parent)?;
        if !layout::boxed_field(self.tys, pt.ty, pt.variant, f.0) {
            return Ok(());
        }
        let p = self.place_ptr(&parent)?;
        let slot = self.offset(p, self.field_offset(pt.ty, pt.variant, f.0)?)?;
        self.free_box(slot)
    }

    /// The place `*p` for a `p` of type `ty` stored at `ptr`, and its type.
    fn deref(&mut self, ptr: PointerValue<'ctx>, ty: Ty) -> R<(PointerValue<'ctx>, Ty)> {
        Ok(match self.tys.kind(ty) {
            // A shared reference to a `str`, a slice or a `dyn` value is
            // the two words themselves, as is a `mut ref dyn`; a `mut ref`
            // to a `str` or a slice points at its view ([`layout`]).
            TyKind::Ref(p)
                if matches!(
                    self.tys.kind(p),
                    TyKind::Str | TyKind::Slice(_) | TyKind::Dyn { .. }
                ) =>
            {
                (ptr, p)
            }
            TyKind::MutRef(p) if matches!(self.tys.kind(p), TyKind::Dyn { .. }) => (ptr, p),
            TyKind::Ref(p) | TyKind::MutRef(p) => (self.load_ref(ptr, p)?, p),
            TyKind::RawPtr { pointee: p, .. } => (self.load_ptr(ptr)?, p),
            TyKind::Shared(a) => {
                let b = self.load_ptr(ptr)?;
                let body = self.shared_body_off(ty).unwrap_or(SHARED_COUNTS);
                (self.offset(b, body)?, self.tys.intern(TyKind::Adt(a)))
            }
            _ => {
                return Err(format!(
                    "MIR to LLVM: cannot dereference a `{}`",
                    self.tys.display(ty)
                ))
            }
        })
    }

    /// A thin reference to a `pointee` loaded from `ptr`, the load marked
    /// with what a reference guarantees: non-null, aligned to its pointee
    /// and dereferenceable for its size (B-2026-11-02-17). LLVM can then
    /// read through it ahead of a branch, so an auto-par task's loop
    /// reads a captured `Vec`'s buffer once, before the loop, rather than
    /// after each iteration's bounds check. The alignment stated is at
    /// most 8, the most every place the backend makes is known to keep.
    /// `KARAC_MIR_REF_LOADS=0` loads it bare.
    fn load_ref(&self, ptr: PointerValue<'ctx>, pointee: Ty) -> R<PointerValue<'ctx>> {
        let p = self.load_ptr(ptr)?;
        let l = self.layout(pointee)?;
        if l.size == 0 || !ref_loads_flag() {
            return Ok(p);
        }
        if let Some(load) = p.as_instruction_value() {
            let i64t = self.llcx.i64_type();
            let node = |v: u64| self.llcx.metadata_node(&[i64t.const_int(v, false).into()]);
            let _ = load.set_metadata(
                self.llcx.metadata_node(&[]),
                self.llcx.get_kind_id("nonnull"),
            );
            let _ = load.set_metadata(node(l.size), self.llcx.get_kind_id("dereferenceable"));
            let align = l.align.clamp(1, 8);
            let _ = load.set_metadata(node(align), self.llcx.get_kind_id("align"));
        }
        Ok(p)
    }

    /// Element `i` of the sequence of type `ty` at `ptr`, and its type.
    fn index(
        &mut self,
        ptr: PointerValue<'ctx>,
        ty: Ty,
        i: IntValue<'ctx>,
    ) -> R<(PointerValue<'ctx>, Ty)> {
        let (base, elem) = match self.tys.kind(ty) {
            TyKind::Array(el, _) => (ptr, el),
            TyKind::Slice(el) | TyKind::Intrinsic(crate::mir::ty::IntrinsicTy::Vec(el)) => {
                (self.load_ptr(ptr)?, el)
            }
            _ => {
                return Err(format!(
                    "MIR to LLVM: cannot index a `{}`",
                    self.tys.display(ty)
                ))
            }
        };
        let size = self.layout(elem)?.size;
        let at = self
            .builder
            .build_int_mul(i, self.i64(size), "")
            .map_err(e)?;
        // SAFETY: the MIR bounds-checked `i` against the length.
        let p = unsafe {
            self.builder
                .build_in_bounds_gep(self.llcx.i8_type(), base, &[at], "elem")
                .map_err(e)?
        };
        // `i` is below the length (checked, or a promise of the program's).
        self.mark_index_nuw(at, p);
        Ok((p, elem))
    }

    // ── operands ───────────────────────────────────────────────────

    /// A pointer to the operand's value: its place, or a temporary holding
    /// the constant.
    pub(super) fn operand_ptr(&mut self, op: &Operand) -> R<PointerValue<'ctx>> {
        match op {
            Operand::Move(p) if !p.projection.is_empty() => {
                // Moving a boxed field out frees its box: the value goes
                // to a temporary first.
                let (q, slot) = self.place_box(p)?;
                let Some(slot) = slot else {
                    return Ok(q);
                };
                let ty = self.place_type(p)?;
                let t = self.temp(ty, "unboxed")?;
                self.copy(t, q, ty)?;
                self.free_box(slot)?;
                Ok(t)
            }
            Operand::Copy(p) | Operand::Move(p) => self.place_ptr(p),
            Operand::Const(c) => {
                let t = self.temp(c.ty, "const")?;
                self.store_const(t, c)?;
                Ok(t)
            }
        }
    }

    /// Copies the operand's value to `dst`.
    pub(super) fn store_operand(&mut self, dst: PointerValue<'ctx>, op: &Operand) -> R<()> {
        match op {
            Operand::Const(c) => self.store_const(dst, c),
            Operand::Copy(p) | Operand::Move(p) => {
                let ty = self.place_type(p)?;
                let (src, slot) = self.place_box(p)?;
                self.copy(dst, src, ty)?;
                match (op, slot) {
                    (Operand::Move(_), Some(slot)) => self.free_box(slot),
                    _ => Ok(()),
                }
            }
        }
    }

    /// Copies a value of type `ty` from `src` to `dst`.
    pub(super) fn copy(&self, dst: PointerValue<'ctx>, src: PointerValue<'ctx>, ty: Ty) -> R<()> {
        let size = self.layout(ty)?.size;
        if size == 0 || dst == src {
            return Ok(());
        }
        self.builder
            .build_memmove(dst, 1, src, 1, self.i64(size))
            .map_err(e)?;
        Ok(())
    }

    /// The scalar value of the operand, loaded as `llvm_ty` says.
    pub(super) fn operand_scalar(&mut self, op: &Operand) -> R<BasicValueEnum<'ctx>> {
        let ty = self.operand_type(op)?;
        if let Operand::Const(c) = op {
            if let Some(v) = self.scalar_const(c)? {
                return Ok(v);
            }
        }
        let p = self.operand_ptr(op)?;
        self.load(p, ty)
    }

    pub(super) fn load(&self, p: PointerValue<'ctx>, ty: Ty) -> R<BasicValueEnum<'ctx>> {
        let lt = self.llvm_ty(ty)?;
        let v = self.builder.build_load(lt, p, "").map_err(e)?;
        if let Some(i) = v.as_instruction_value() {
            let _ = i.set_alignment(1);
        }
        Ok(v)
    }

    pub(super) fn store(&self, p: PointerValue<'ctx>, v: BasicValueEnum<'ctx>) -> R<()> {
        let i = self.builder.build_store(p, v).map_err(e)?;
        let _ = i.set_alignment(1);
        Ok(())
    }

    // ── constants ──────────────────────────────────────────────────

    /// The elements of a static `Vec` whose initializer only builds it
    /// from an array of scalar constants (`Vec[T].from_array(move a)` with
    /// `a = [c0, c1, ...]`, as `mir::literal_tables` makes for `for step
    /// in [1, 9]`): the static can then be a constant global, its buffer a
    /// constant array, instead of a zeroed global filled at startup that
    /// LLVM knows nothing of (kata 752, B-2026-11-09-5). `None` for any
    /// other static, or a `let mut` one.
    pub(super) fn const_table(&self, def: &StaticDef) -> Option<Vec<Const>> {
        if def.mutable {
            return None;
        }
        let TyKind::Intrinsic(IntrinsicTy::Vec(el)) = self.tys.kind(def.ty) else {
            return None;
        };
        // Element types whose LLVM constant has the element's size.
        let fits = match self.tys.kind(el) {
            TyKind::Int(it) => it.bits() <= 64,
            TyKind::Bool | TyKind::Char => true,
            TyKind::Float(ft) => matches!(ft, FloatTy::F32 | FloatTy::F64),
            _ => false,
        };
        if !fits {
            return None;
        }
        let body = self.program.bodies.get(&def.init)?;
        let mut array = None;
        let mut call = None;
        for b in &body.blocks {
            for s in &b.statements {
                match &s.kind {
                    StatementKind::Assign(p, Rvalue::Aggregate(AggregateKind::Array(_), ops))
                        if p.projection.is_empty() && array.is_none() =>
                    {
                        array = Some((p.local, ops));
                    }
                    StatementKind::StorageLive(_)
                    | StatementKind::StorageDead(_)
                    | StatementKind::Nop => {}
                    _ => return None,
                }
            }
            match &b.terminator.kind {
                TerminatorKind::Goto { .. } | TerminatorKind::Return => {}
                TerminatorKind::Call {
                    func:
                        Operand::Const(Const {
                            kind: ConstKind::FnDef(f),
                            ..
                        }),
                    args,
                    destination,
                    ..
                } if call.is_none()
                    && *destination == Place::local(Local::RETURN_PLACE)
                    && f.name.starts_with("Vec")
                    && f.name.ends_with(".from_array") =>
                {
                    let [Operand::Move(a)] = args.as_slice() else {
                        return None;
                    };
                    call = Some(a.clone());
                }
                _ => return None,
            }
        }
        let (a, ops) = array?;
        if call? != Place::local(a) || ops.is_empty() {
            return None;
        }
        ops.iter()
            .map(|o| match o {
                Operand::Const(c)
                    if c.ty == el
                        && matches!(c.kind, ConstKind::Scalar(_) | ConstKind::Float(_)) =>
                {
                    Some(c.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// The text of an immutable `String` static whose initializer is only
    /// `String.from` of a string literal (a literal receiver the MIR
    /// builder hoists, `"aeiou".contains(..)` in a loop): its value is the
    /// borrowed-literal header `{ptr, len, 0}`, a constant global, so LLVM
    /// sees the literal's bytes and length where the loop reads them. A
    /// global zeroed until `main` fills it hid both, so `contains` over a
    /// five-byte literal was a loop of unknown length (B-2026-11-16-9).
    pub(super) fn const_str_static(&self, def: &StaticDef) -> Option<String> {
        if def.mutable
            || !matches!(
                self.tys.kind(def.ty),
                TyKind::Intrinsic(IntrinsicTy::String)
            )
            || std::env::var("KARAC_MIR_BORROW_LITERALS").as_deref() == Ok("0")
        {
            return None;
        }
        let body = self.program.bodies.get(&def.init)?;
        let mut text = None;
        for b in &body.blocks {
            if b.statements.iter().any(|s| {
                !matches!(
                    s.kind,
                    StatementKind::StorageLive(_)
                        | StatementKind::StorageDead(_)
                        | StatementKind::Nop
                )
            }) {
                return None;
            }
            match &b.terminator.kind {
                TerminatorKind::Goto { .. }
                | TerminatorKind::Return
                | TerminatorKind::Unreachable => {}
                TerminatorKind::Call {
                    func:
                        Operand::Const(Const {
                            kind: ConstKind::FnDef(f),
                            ..
                        }),
                    args,
                    destination,
                    ..
                } if text.is_none()
                    && *destination == Place::local(Local::RETURN_PLACE)
                    && f.name == "String.from" =>
                {
                    let [Operand::Const(Const {
                        kind: ConstKind::Str(t),
                        ..
                    })] = args.as_slice()
                    else {
                        return None;
                    };
                    text = Some(t.clone());
                }
                _ => return None,
            }
        }
        text
    }

    /// The constant global [`Self::const_table`] found the elements of:
    /// `{ptr, len, cap}` with the buffer a constant array and capacity 0,
    /// the borrowed-literal form, which nothing frees or grows in place.
    pub(super) fn const_table_global(
        &self,
        name: &str,
        els: &[Const],
    ) -> R<inkwell::values::GlobalValue<'ctx>> {
        let mut vals = Vec::with_capacity(els.len());
        for c in els {
            vals.push(
                self.scalar_const(c)?
                    .ok_or("a table element is not a scalar")?,
            );
        }
        let data = match vals[0].get_type() {
            BasicTypeEnum::IntType(t) => {
                t.const_array(&vals.iter().map(|v| v.into_int_value()).collect::<Vec<_>>())
            }
            BasicTypeEnum::FloatType(t) => t.const_array(
                &vals
                    .iter()
                    .map(|v| v.into_float_value())
                    .collect::<Vec<_>>(),
            ),
            _ => return Err("a table element is neither an integer nor a float".into()),
        };
        let buf = self
            .module
            .add_global(data.get_type(), None, &format!("{name}.data"));
        buf.set_initializer(&data);
        buf.set_constant(true);
        buf.set_linkage(Linkage::Private);
        buf.set_unnamed_addr(true);
        buf.set_alignment(8);
        let i64t = self.llcx.i64_type();
        let header = self.llcx.const_struct(
            &[
                buf.as_pointer_value().into(),
                i64t.const_int(els.len() as u64, false).into(),
                i64t.const_zero().into(),
            ],
            false,
        );
        let g = self.module.add_global(header.get_type(), None, name);
        g.set_initializer(&header);
        g.set_constant(true);
        g.set_alignment(8);
        Ok(g)
    }

    /// A scalar constant as an LLVM value, or `None` for one that is not a
    /// scalar.
    fn scalar_const(&self, c: &Const) -> R<Option<BasicValueEnum<'ctx>>> {
        Ok(Some(match (&c.kind, self.tys.kind(c.ty)) {
            (ConstKind::Scalar(v), TyKind::Int(_) | TyKind::Bool | TyKind::Char) => {
                let it = self.llvm_ty(c.ty)?.into_int_type();
                if it.get_bit_width() > 64 {
                    it.const_int_arbitrary_precision(&[*v as u64, (*v >> 64) as u64])
                        .into()
                } else {
                    it.const_int(*v as u64, false).into()
                }
            }
            (ConstKind::Float(bits), TyKind::Float(FloatTy::F64)) => self
                .llcx
                .f64_type()
                .const_float(f64::from_bits(*bits))
                .into(),
            (ConstKind::Float(bits), TyKind::Float(ft @ (FloatTy::F16 | FloatTy::BF16))) => {
                let v = ft.round(f64::from_bits(*bits));
                let h = match ft {
                    FloatTy::F16 => crate::mir::ty::f32_to_f16_bits(v as f32),
                    _ => ((v as f32).to_bits() >> 16) as u16,
                };
                self.llcx.i16_type().const_int(u64::from(h), false).into()
            }
            (ConstKind::Float(bits), TyKind::Float(FloatTy::F32)) => {
                // The builder keeps a float constant's `f64` bits.
                self.llcx
                    .f32_type()
                    .const_float(f64::from_bits(*bits))
                    .into()
            }
            _ => return Ok(None),
        }))
    }

    pub(super) fn store_const(&mut self, dst: PointerValue<'ctx>, c: &Const) -> R<()> {
        if let Some(v) = self.scalar_const(c)? {
            return self.store(dst, v);
        }
        match &c.kind {
            ConstKind::Unit | ConstKind::ZeroSized | ConstKind::FnDef(_) => Ok(()),
            ConstKind::Str(s) => {
                let (p, n) = self.str_const(s)?;
                self.store(dst, p.into())?;
                let at = self.offset(dst, 8)?;
                self.store(at, n.into())
            }
            ConstKind::Static(i) => {
                let g = self.static_ptr(*i)?;
                self.store(dst, g.into())
            }
            ConstKind::Scalar(v) => Err(format!(
                "MIR to LLVM: a scalar constant {v} of type `{}`",
                self.tys.display(c.ty)
            )),
            ConstKind::Float(_) => Err(format!(
                "MIR to LLVM: a float constant of type `{}`",
                self.tys.display(c.ty)
            )),
            ConstKind::DynSlot { .. } => {
                Err("MIR to LLVM: a call through a `dyn` value is not lowered yet".into())
            }
        }
    }

    /// A `str` constant: a pointer to its bytes in a private global, and
    /// its length.
    pub(super) fn str_const(&mut self, s: &str) -> R<(PointerValue<'ctx>, IntValue<'ctx>)> {
        let n = self.i64(s.len() as u64);
        if s.is_empty() {
            return Ok((self.ptr_ty().const_null(), n));
        }
        // Byte by byte: `build_global_string_ptr` goes through a C string
        // and so stops at an interior NUL (`"x\u{0}y"`).
        let arr = self.llcx.const_string(s.as_bytes(), true);
        let g = self.module.add_global(arr.get_type(), None, "str");
        g.set_initializer(&arr);
        g.set_constant(true);
        g.set_linkage(Linkage::Private);
        g.set_unnamed_addr(true);
        Ok((g.as_pointer_value(), n))
    }

    // ── rvalues ────────────────────────────────────────────────────

    fn rvalue(&mut self, dst: PointerValue<'ctx>, dest: &Place, ty: Ty, rv: &Rvalue) -> R<()> {
        match rv {
            Rvalue::Use(op) => self.store_operand(dst, op),
            Rvalue::Ref(_, place) => {
                let pty = self.place_type(place)?;
                let p = self.place_ptr(place)?;
                let to_view = matches!(self.tys.kind(ty), TyKind::MutRef(_))
                    && matches!(self.tys.kind(pty), TyKind::Str | TyKind::Slice(_));
                if !to_view
                    && matches!(
                        self.tys.kind(pty),
                        TyKind::Str | TyKind::Slice(_) | TyKind::Dyn { .. }
                    )
                {
                    // A reference to a `str`, a slice or a `dyn` value is
                    // its two words, but for a `mut ref` to a `str` or a
                    // slice, which is the view's address ([`layout`]).
                    self.copy(dst, p, pty)
                } else {
                    self.store(dst, p.into())
                }
            }
            Rvalue::Retain(place) => {
                let pty = self.place_type(place)?;
                let p = self.place_ptr(place)?;
                let h = self.load_ptr(p)?;
                self.retain(h, self.atomic_counts(pty))?;
                self.copy(dst, p, pty)
            }
            Rvalue::BinaryOp(op, a, b) => {
                let at = self.operand_type(a)?;
                if let TyKind::RawPtr { pointee, .. } = self.tys.kind(at) {
                    return self.ptr_binop(dst, *op, pointee, a, b);
                }
                if let Some((et, n)) = self.vector_of(at) {
                    // Lane by lane; a comparison's lanes are bools.
                    let (dt, _) = self
                        .vector_of(ty)
                        .ok_or("a lane operation into no vector")?;
                    let (pa, pb) = (self.operand_ptr(a)?, self.operand_ptr(b)?);
                    let bt = self.operand_type(b)?;
                    let (bet, _) = self.vector_of(bt).unwrap_or((bt, 0));
                    if bet == et && dt == et && self.vector_binop(*op, et, n, dst, pa, pb)? {
                        return Ok(());
                    }
                    let (es, bs, ds) = (
                        self.layout(et)?.size,
                        self.layout(bet)?.size,
                        self.layout(dt)?.size,
                    );
                    let divides =
                        matches!(op, BinOp::Div | BinOp::Rem) && self.int_of(et).is_some();
                    for i in 0..n {
                        let x = self.load(self.offset(pa, i * es)?, et)?;
                        let y = self.load(self.offset(pb, i * bs)?, bet)?;
                        let v = if divides {
                            self.lane_divide(*op, et, x.into_int_value(), y.into_int_value())?
                        } else {
                            self.binop(*op, et, x, y)?
                        };
                        self.store(self.offset(dst, i * ds)?, v)?;
                    }
                    return Ok(());
                }
                let x = self.operand_scalar(a)?;
                let y = self.operand_scalar(b)?;
                let v = self.binop(*op, at, x, y)?;
                self.store(dst, v)
            }
            Rvalue::CheckedBinaryOp(op, a, b)
                if self.vector_of(self.operand_type(a)?).is_some() =>
            {
                let at = self.operand_type(a)?;
                let (et, n) = self.vector_of(at).ok_or("no vector")?;
                let (pa, pb) = (self.operand_ptr(a)?, self.operand_ptr(b)?);
                let es = self.layout(et)?.size;
                let mut any = self.llcx.bool_type().const_zero();
                for i in 0..n {
                    let x = self.load(self.offset(pa, i * es)?, et)?.into_int_value();
                    let y = self.load(self.offset(pb, i * es)?, et)?.into_int_value();
                    let (v, o) = self.checked(*op, et, x, y)?;
                    self.store(self.offset(dst, i * es)?, v.into())?;
                    any = self.builder.build_or(any, o, "").map_err(e)?;
                }
                let off1 = layout::field_offset(self.tys, ty, None, 1)
                    .ok_or("a checked operation's result is not a pair")?;
                let o = self
                    .builder
                    .build_int_z_extend(any, self.llcx.i8_type(), "")
                    .map_err(e)?;
                let at = self.offset(dst, off1)?;
                self.store(at, o.into())
            }
            Rvalue::CheckedBinaryOp(op, a, b) => {
                let at = self.operand_type(a)?;
                let x = self.operand_scalar(a)?.into_int_value();
                let y = self.operand_scalar(b)?.into_int_value();
                let by_length = matches!(op, BinOp::Div | BinOp::Rem)
                    && matches!(b, Operand::Copy(p) | Operand::Move(p)
                        if p.projection.is_empty()
                            && self.lengths.get(p.local.index()) == Some(&true));
                let untested = dest.projection.is_empty()
                    && self.untested.get(dest.local.index()) == Some(&true)
                    && matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul);
                let unsigned = matches!(op, BinOp::Div | BinOp::Rem)
                    && dest.projection.is_empty()
                    && self.unsigned_div.get(dest.local.index()) == Some(&true);
                let (v, o) = if unsigned {
                    // The ranges show the dividend `>= 0` and the divisor
                    // `>= 1`: the unsigned operation gives the same value,
                    // and a power of two makes it a shift or a mask.
                    let b = &self.builder;
                    let v = match op {
                        BinOp::Div => b.build_int_unsigned_div(x, y, ""),
                        _ => b.build_int_unsigned_rem(x, y, ""),
                    }
                    .map_err(e)?;
                    (v, self.llcx.bool_type().const_zero())
                } else if by_length {
                    // A length is `>= 0`, and the zero check is the MIR's
                    // own, before this: nothing can overflow.
                    let v = self.binop(*op, at, x.into(), y.into())?.into_int_value();
                    (v, self.llcx.bool_type().const_zero())
                } else if untested {
                    // A pass proved it cannot overflow and took the test.
                    let signed = self.int_of(at).is_some_and(IntTy::signed);
                    let b = &self.builder;
                    let v = match (op, signed) {
                        (BinOp::Add, true) => b.build_int_nsw_add(x, y, ""),
                        (BinOp::Add, false) => b.build_int_nuw_add(x, y, ""),
                        (BinOp::Sub, true) => b.build_int_nsw_sub(x, y, ""),
                        (BinOp::Sub, false) => b.build_int_nuw_sub(x, y, ""),
                        (_, true) => b.build_int_nsw_mul(x, y, ""),
                        (_, false) => b.build_int_nuw_mul(x, y, ""),
                    }
                    .map_err(e)?;
                    (v, self.llcx.bool_type().const_zero())
                } else {
                    self.checked(*op, at, x, y)?
                };
                let off1 = layout::field_offset(self.tys, ty, None, 1)
                    .ok_or("a checked operation's result is not a pair")?;
                self.store(dst, v.into())?;
                let o = self
                    .builder
                    .build_int_z_extend(o, self.llcx.i8_type(), "")
                    .map_err(e)?;
                let at = self.offset(dst, off1)?;
                self.store(at, o.into())
            }
            Rvalue::UnaryOp(op, a) => {
                let at = self.operand_type(a)?;
                if let Some((et, n)) = self.vector_of(at) {
                    let (src, es) = (self.operand_ptr(a)?, self.layout(et)?.size);
                    for i in 0..n {
                        let x = self.load(self.offset(src, i * es)?, et)?;
                        let v = self.unop_value(*op, et, x)?;
                        self.store(self.offset(dst, i * es)?, v)?;
                    }
                    return Ok(());
                }
                let x = self.operand_scalar(a)?;
                let v = self.unop_value(*op, at, x)?;
                self.store(dst, v)
            }
            Rvalue::Cast(kind, a, to) => self.cast(dst, *kind, a, *to),
            Rvalue::Discriminant(place) => {
                let pty = self.place_type(place)?;
                let p = self.place_ptr(place)?;
                let tag = self.load_tag(p, pty)?;
                let it = self.llvm_ty(ty)?.into_int_type();
                let v = self
                    .builder
                    .build_int_z_extend_or_bit_cast(tag, it, "")
                    .map_err(e)?;
                self.store(dst, v.into())
            }
            Rvalue::Len(place) => {
                let pty = self.place_type(place)?;
                let n = match self.tys.kind(pty) {
                    TyKind::Array(_, n) => self.i64(n),
                    TyKind::Intrinsic(crate::mir::ty::IntrinsicTy::Vec(el)) => {
                        let p = self.place_ptr(place)?;
                        self.load_vec_len(self.offset(p, 8)?, el)?
                    }
                    TyKind::Slice(_)
                    | TyKind::Str
                    | TyKind::Intrinsic(crate::mir::ty::IntrinsicTy::String) => {
                        let p = self.place_ptr(place)?;
                        self.load_len(self.offset(p, 8)?)?
                    }
                    _ => {
                        return Err(format!(
                            "MIR to LLVM: the length of a `{}`",
                            self.tys.display(pty)
                        ))
                    }
                };
                let it = self.llvm_ty(ty)?.into_int_type();
                let n = self
                    .builder
                    .build_int_truncate_or_bit_cast(n, it, "")
                    .map_err(e)?;
                self.store(dst, n.into())
            }
            Rvalue::Aggregate(kind, ops) => self.aggregate(dst, ty, kind, ops),
            Rvalue::NullaryOp(op, t) => {
                let l = self.layout(*t)?;
                let v = match op {
                    NullOp::SizeOf => l.size,
                    NullOp::AlignOf => l.align,
                };
                let it = self.llvm_ty(ty)?.into_int_type();
                self.store(dst, it.const_int(v, false).into())
            }
        }
    }

    /// `strong += 1` on the `shared` box `h`, atomically when `atomic`
    /// ([`Cx::atomic_counts`]).
    pub(super) fn retain(&self, h: PointerValue<'ctx>, atomic: bool) -> R<()> {
        self.add_count(h, true, atomic)?;
        Ok(())
    }

    /// Whether the box a handle of type `ty` points at is counted
    /// atomically: a `sync` type's is (core-semantics §6.3), as a task on
    /// another thread may hold one. `ty` is the `shared` or `weak` handle,
    /// behind any references, or an `Option` of one.
    pub(super) fn atomic_counts(&self, ty: Ty) -> bool {
        self.shared_adt(ty).is_some_and(|a| self.tys.adt(a).sync)
    }

    /// The `shared` type a handle of type `ty` points at: `ty` is the
    /// `shared` or `weak` handle, behind any references, or an `Option` of
    /// one.
    pub(super) fn shared_adt(&self, ty: Ty) -> Option<AdtId> {
        let mut t = ty;
        loop {
            match self.tys.kind(t) {
                TyKind::Ref(i) | TyKind::MutRef(i) | TyKind::Weak(i) => t = i,
                TyKind::Shared(a) => return Some(a),
                TyKind::Adt(_) => match self.tys.tcx().adt_of(t) {
                    Some((adt, args)) if adt.name == "Option" && !args.is_empty() => t = args[0],
                    _ => return None,
                },
                _ => return None,
            }
        }
    }

    /// Whether the box a handle of type `ty` points at carries a weak
    /// count: its type is one some `weak` type names ([`Cx::weak_shared`]).
    pub(super) fn has_weak_count(&self, ty: Ty) -> bool {
        self.shared_adt(ty)
            .is_some_and(|a| self.weak_shared.contains(&a))
    }

    /// The bytes of counts before the body of the box a handle of type
    /// `ty` points at.
    pub(super) fn shared_header(&self, ty: Ty) -> u64 {
        if self.has_weak_count(ty) {
            SHARED_COUNTS
        } else {
            SHARED_STRONG_ONLY
        }
    }

    /// Where the box of the `shared` type `ty` keeps its body.
    pub(super) fn shared_body_off(&self, ty: Ty) -> Option<u64> {
        layout::shared_body_offset(self.tys, ty, self.shared_header(ty))
    }

    /// The weak count of the box `h` a handle of type `ty` points at. A
    /// type no `weak` type named when code generation began has none, and
    /// reaching for it is a compiler fault, never a write past the strong
    /// count.
    pub(super) fn weak_count_ptr(&self, h: PointerValue<'ctx>, ty: Ty) -> R<PointerValue<'ctx>> {
        if !self.has_weak_count(ty) {
            return Err(format!(
                "a weak handle to `{}`, which no `weak` type named before code generation",
                self.tys.display(ty)
            ));
        }
        self.offset(h, 8)
    }

    /// `*w += 1` (`up`) or `*w -= 1` on the count word `w` of a box,
    /// atomically when `atomic`; answers the count after. An atomic
    /// decrement is acquire-release, so the drop that follows the last
    /// one sees every write made through the other handles.
    pub(super) fn add_count(
        &self,
        w: PointerValue<'ctx>,
        up: bool,
        atomic: bool,
    ) -> R<IntValue<'ctx>> {
        let one = self.i64(1);
        if atomic {
            let (op, order) = if up {
                (AtomicRMWBinOp::Add, AtomicOrdering::Monotonic)
            } else {
                (AtomicRMWBinOp::Sub, AtomicOrdering::AcquireRelease)
            };
            let old = self.builder.build_atomicrmw(op, w, one, order).map_err(e)?;
            return if up {
                self.builder.build_int_add(old, one, "count")
            } else {
                self.builder.build_int_sub(old, one, "count")
            }
            .map_err(e);
        }
        let n = self.load_i64(w)?;
        let n = if up {
            self.builder.build_int_add(n, one, "count")
        } else {
            self.builder.build_int_sub(n, one, "count")
        }
        .map_err(e)?;
        self.builder.build_store(w, n).map_err(e)?;
        Ok(n)
    }

    /// The count word at `w`, read atomically when `atomic`.
    pub(super) fn load_count(&self, w: PointerValue<'ctx>, atomic: bool) -> R<IntValue<'ctx>> {
        let n = self
            .builder
            .build_load(self.llcx.i64_type(), w, "count")
            .map_err(e)?
            .into_int_value();
        let i = n.as_instruction().ok_or("a load")?;
        i.set_alignment(8).map_err(e)?;
        if atomic {
            i.set_atomic_ordering(AtomicOrdering::Acquire).map_err(e)?;
        }
        Ok(n)
    }

    /// `strong += 1` on the box `h` when its object still lives (its strong
    /// count is not 0), as upgrading a `weak` handle does; answers whether
    /// it did. Atomically, the count is read and raised in one step, so an
    /// object another thread is dropping is never raised.
    pub(super) fn retain_if_alive(
        &mut self,
        h: PointerValue<'ctx>,
        atomic: bool,
    ) -> R<IntValue<'ctx>> {
        if !atomic {
            let n = self.load_i64(h)?;
            let alive = self
                .builder
                .build_int_compare(IntPredicate::NE, n, self.i64(0), "")
                .map_err(e)?;
            self.if_then(alive, |cx| cx.retain(h, false))?;
            return Ok(alive);
        }
        let f = self.cur_fn()?;
        let (top, try_raise, done) = (
            self.llcx.append_basic_block(f, "upgrade"),
            self.llcx.append_basic_block(f, "upgrade.raise"),
            self.llcx.append_basic_block(f, "upgraded"),
        );
        self.builder.build_unconditional_branch(top).map_err(e)?;
        self.builder.position_at_end(top);
        let n = self.load_count(h, true)?;
        let alive = self
            .builder
            .build_int_compare(IntPredicate::NE, n, self.i64(0), "")
            .map_err(e)?;
        self.builder
            .build_conditional_branch(alive, try_raise, done)
            .map_err(e)?;
        self.builder.position_at_end(try_raise);
        let up = self.builder.build_int_add(n, self.i64(1), "").map_err(e)?;
        let r = self
            .builder
            .build_cmpxchg(h, n, up, AtomicOrdering::Acquire, AtomicOrdering::Monotonic)
            .map_err(e)?;
        let swapped = self
            .builder
            .build_extract_value(r, 1, "swapped")
            .map_err(e)?
            .into_int_value();
        let raised = self.builder.get_insert_block().ok_or("no block")?;
        self.builder
            .build_conditional_branch(swapped, done, top)
            .map_err(e)?;
        self.builder.position_at_end(done);
        let phi = self
            .builder
            .build_phi(self.llcx.bool_type(), "alive")
            .map_err(e)?;
        phi.add_incoming(&[
            (&self.llcx.bool_type().const_zero(), top),
            (&self.llcx.bool_type().const_all_ones(), raised),
        ]);
        Ok(phi.as_basic_value().into_int_value())
    }

    /// `op` on the scalar `x` of type `at`.
    fn unop_value(&mut self, op: UnOp, at: Ty, x: BasicValueEnum<'ctx>) -> R<BasicValueEnum<'ctx>> {
        // `-MIN` overflows (and negating a non-zero unsigned value
        // leaves its range): C8 traps it, as the interpreter does.
        if let (UnOp::Neg, TyKind::Int(it)) = (op, self.tys.kind(at)) {
            let x = x.into_int_value();
            let signed = matches!(
                it,
                IntTy::I8 | IntTy::I16 | IntTy::I32 | IntTy::I64 | IntTy::I128 | IntTy::Isize
            );
            let bad = if signed {
                let min = super::signed_min(x.get_type());
                self.builder.build_int_compare(IntPredicate::EQ, x, min, "")
            } else {
                self.builder
                    .build_int_compare(IntPredicate::NE, x, x.get_type().const_zero(), "")
            }
            .map_err(e)?;
            let ok = self.builder.build_not(bad, "").map_err(e)?;
            self.abort_unless(ok, "integer overflow")?;
        }
        let b = &self.builder;
        let v: BasicValueEnum = match (op, self.tys.kind(at)) {
            (UnOp::Not, TyKind::Bool) => b
                .build_xor(
                    x.into_int_value(),
                    self.llcx.i8_type().const_int(1, false),
                    "",
                )
                .map_err(e)?
                .into(),
            (UnOp::Not, _) => b.build_not(x.into_int_value(), "").map_err(e)?.into(),
            (UnOp::Neg, TyKind::Float(FloatTy::F16 | FloatTy::BF16)) => b
                .build_xor(
                    x.into_int_value(),
                    self.llcx.i16_type().const_int(0x8000, false),
                    "",
                )
                .map_err(e)?
                .into(),
            (UnOp::Neg, TyKind::Float(_)) => b
                .build_float_neg(x.into_float_value(), "")
                .map_err(e)?
                .into(),
            (UnOp::Neg, _) => b.build_int_neg(x.into_int_value(), "").map_err(e)?.into(),
        };
        Ok(v)
    }

    /// `x / y` or `x % y` on one integer lane, as deferred.md § Portable
    /// SIMD has it: a zero divisor panics with `div_by_zero`, as scalar
    /// division does, and `MIN / -1` wraps to `MIN` (`MIN % -1` is 0).
    /// LLVM's `sdiv` / `srem` of `MIN` by -1 is undefined, so a signed lane
    /// divides by 1 there instead, which gives both answers
    /// (B-2026-11-26-87).
    fn lane_divide(
        &mut self,
        op: BinOp,
        et: Ty,
        x: IntValue<'ctx>,
        y: IntValue<'ctx>,
    ) -> R<BasicValueEnum<'ctx>> {
        let it = y.get_type();
        let nz = self
            .builder
            .build_int_compare(IntPredicate::NE, y, it.const_zero(), "")
            .map_err(e)?;
        self.abort_unless(nz, Self::abort_text(&AbortReason::DivByZero))?;
        let mut y = y;
        if self.int_of(et).is_some_and(IntTy::signed) {
            let w = it.get_bit_width();
            let min = if w > 64 {
                let mut words = vec![0u64; w.div_ceil(64) as usize];
                if let Some(top) = words.last_mut() {
                    *top = 1 << ((w - 1) % 64);
                }
                it.const_int_arbitrary_precision(&words)
            } else {
                it.const_int(1 << (w - 1), false)
            };
            let b = &self.builder;
            let at_min = b
                .build_int_compare(IntPredicate::EQ, x, min, "")
                .map_err(e)?;
            let by_neg1 = b
                .build_int_compare(IntPredicate::EQ, y, it.const_all_ones(), "")
                .map_err(e)?;
            let wraps = b.build_and(at_min, by_neg1, "").map_err(e)?;
            y = b
                .build_select(wraps, it.const_int(1, false), y, "")
                .map_err(e)?
                .into_int_value();
        }
        self.binop(op, et, x.into(), y.into())
    }

    /// The lane type and count of a lane vector type.
    pub(super) fn vector_of(&self, t: Ty) -> Option<(Ty, u64)> {
        match self.tys.kind(t) {
            TyKind::Array(et, n) if self.tys.is_vector(t) => Some((et, n)),
            _ => None,
        }
    }

    /// `x op y` on two lane vectors at `pa` and `pb` as one LLVM vector
    /// operation (`<n x T>`), when it means what the same operator does on
    /// each lane: wrapping integer add, sub, mul and bit operations, and
    /// f32 / f64 arithmetic. The target lowers it to its vector unit, or
    /// to scalars when it has none (`-simd128`). False when `op` on `et`
    /// stays lane by lane (division traps per lane, shifts mask per lane).
    fn vector_binop(
        &self,
        op: BinOp,
        et: Ty,
        n: u64,
        dst: PointerValue<'ctx>,
        pa: PointerValue<'ctx>,
        pb: PointerValue<'ctx>,
    ) -> R<bool> {
        let float =
            matches!(self.tys.kind(et), TyKind::Float(_)) && self.narrow_float(et).is_none();
        let int = self.int_of(et).is_some();
        let ok = match op {
            BinOp::Add | BinOp::Sub | BinOp::Mul => float || int,
            BinOp::Div => float,
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor => int,
            _ => false,
        };
        let Ok(lanes) = u32::try_from(n) else {
            return Ok(false);
        };
        if !ok || lanes == 0 {
            return Ok(false);
        }
        let b = &self.builder;
        let vt: BasicTypeEnum<'ctx> = match self.llvm_ty(et)? {
            BasicTypeEnum::IntType(t) => t.vec_type(lanes).into(),
            BasicTypeEnum::FloatType(t) => t.vec_type(lanes).into(),
            _ => return Ok(false),
        };
        let load = |p: PointerValue<'ctx>| -> R<VectorValue<'ctx>> {
            let v = b.build_load(vt, p, "").map_err(e)?;
            if let Some(i) = v.as_instruction_value() {
                i.set_alignment(1).map_err(e)?;
            }
            Ok(v.into_vector_value())
        };
        let (x, y) = (load(pa)?, load(pb)?);
        let r: VectorValue<'ctx> = match (op, float) {
            (BinOp::Add, true) => b.build_float_add(x, y, ""),
            (BinOp::Sub, true) => b.build_float_sub(x, y, ""),
            (BinOp::Mul, true) => b.build_float_mul(x, y, ""),
            (BinOp::Div, _) => b.build_float_div(x, y, ""),
            (BinOp::Add, false) => b.build_int_add(x, y, ""),
            (BinOp::Sub, false) => b.build_int_sub(x, y, ""),
            (BinOp::Mul, false) => b.build_int_mul(x, y, ""),
            (BinOp::BitAnd, _) => b.build_and(x, y, ""),
            (BinOp::BitOr, _) => b.build_or(x, y, ""),
            _ => b.build_xor(x, y, ""),
        }
        .map_err(e)?;
        let st = b.build_store(dst, r).map_err(e)?;
        st.set_alignment(1).map_err(e)?;
        Ok(true)
    }

    pub(super) fn binop(
        &self,
        op: BinOp,
        ty: Ty,
        x: BasicValueEnum<'ctx>,
        y: BasicValueEnum<'ctx>,
    ) -> R<BasicValueEnum<'ctx>> {
        let b = &self.builder;
        let bool8 = |v: IntValue<'ctx>| -> R<BasicValueEnum<'ctx>> {
            Ok(b.build_int_z_extend(v, self.llcx.i8_type(), "")
                .map_err(e)?
                .into())
        };
        if let TyKind::Float(_) = self.tys.kind(ty) {
            let narrow = self.narrow_float(ty);
            let (x, y) = (self.float_of(x, ty)?, self.float_of(y, ty)?);
            if let (Some(ft), BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem) =
                (narrow, op)
            {
                let r = match op {
                    BinOp::Add => b.build_float_add(x, y, ""),
                    BinOp::Sub => b.build_float_sub(x, y, ""),
                    BinOp::Mul => b.build_float_mul(x, y, ""),
                    BinOp::Div => b.build_float_div(x, y, ""),
                    _ => b.build_float_rem(x, y, ""),
                }
                .map_err(e)?;
                return Ok(self.narrow_bits(r, ft)?.into());
            }
            let cmp = |p| -> R<BasicValueEnum<'ctx>> {
                bool8(b.build_float_compare(p, x, y, "").map_err(e)?)
            };
            return match op {
                BinOp::Add => Ok(b.build_float_add(x, y, "").map_err(e)?.into()),
                BinOp::Sub => Ok(b.build_float_sub(x, y, "").map_err(e)?.into()),
                BinOp::Mul => Ok(b.build_float_mul(x, y, "").map_err(e)?.into()),
                BinOp::Div => Ok(b.build_float_div(x, y, "").map_err(e)?.into()),
                BinOp::Rem => Ok(b.build_float_rem(x, y, "").map_err(e)?.into()),
                BinOp::Eq => cmp(FloatPredicate::OEQ),
                BinOp::Ne => cmp(FloatPredicate::UNE),
                BinOp::Lt => cmp(FloatPredicate::OLT),
                BinOp::Le => cmp(FloatPredicate::OLE),
                BinOp::Gt => cmp(FloatPredicate::OGT),
                BinOp::Ge => cmp(FloatPredicate::OGE),
                _ => Err(format!("MIR to LLVM: {} on floats", op.name())),
            };
        }
        let signed = self.int_of(ty).is_some_and(IntTy::signed);
        if !x.is_int_value() || !y.is_int_value() {
            return Err(format!(
                "MIR to LLVM: {} on a `{}`",
                op.name(),
                self.tys.display(ty)
            ));
        }
        let (x, mut y) = (x.into_int_value(), y.into_int_value());
        if matches!(op, BinOp::Shl | BinOp::Shr) && y.get_type() != x.get_type() {
            y = b
                .build_int_cast_sign_flag(y, x.get_type(), false, "")
                .map_err(e)?;
        }
        let cmp = |s: IntPredicate, u: IntPredicate| -> R<BasicValueEnum<'ctx>> {
            bool8(
                b.build_int_compare(if signed { s } else { u }, x, y, "")
                    .map_err(e)?,
            )
        };
        Ok(match op {
            BinOp::Add => b.build_int_add(x, y, "").map_err(e)?.into(),
            BinOp::Sub => b.build_int_sub(x, y, "").map_err(e)?.into(),
            BinOp::Mul => b.build_int_mul(x, y, "").map_err(e)?.into(),
            BinOp::Div if signed => b.build_int_signed_div(x, y, "").map_err(e)?.into(),
            BinOp::Div => b.build_int_unsigned_div(x, y, "").map_err(e)?.into(),
            BinOp::Rem if signed => b.build_int_signed_rem(x, y, "").map_err(e)?.into(),
            BinOp::Rem => b.build_int_unsigned_rem(x, y, "").map_err(e)?.into(),
            BinOp::BitAnd => b.build_and(x, y, "").map_err(e)?.into(),
            BinOp::BitOr => b.build_or(x, y, "").map_err(e)?.into(),
            BinOp::BitXor => b.build_xor(x, y, "").map_err(e)?.into(),
            BinOp::Shl => b.build_left_shift(x, y, "").map_err(e)?.into(),
            BinOp::Shr => b.build_right_shift(x, y, signed, "").map_err(e)?.into(),
            BinOp::Eq => cmp(IntPredicate::EQ, IntPredicate::EQ)?,
            BinOp::Ne => cmp(IntPredicate::NE, IntPredicate::NE)?,
            BinOp::Lt => cmp(IntPredicate::SLT, IntPredicate::ULT)?,
            BinOp::Le => cmp(IntPredicate::SLE, IntPredicate::ULE)?,
            BinOp::Gt => cmp(IntPredicate::SGT, IntPredicate::UGT)?,
            BinOp::Ge => cmp(IntPredicate::SGE, IntPredicate::UGE)?,
            BinOp::Offset => return Err("MIR to LLVM: Offset on an integer".to_string()),
        })
    }

    /// `p.offset(n)` and a comparison of raw pointers, each pointer read as
    /// the 64-bit address it is stored as.
    fn ptr_binop(
        &mut self,
        dst: PointerValue<'ctx>,
        op: BinOp,
        pointee: Ty,
        a: &Operand,
        b: &Operand,
    ) -> R<()> {
        let pa = self.operand_ptr(a)?;
        let x = self.load_i64(pa)?;
        let v: BasicValueEnum = match op {
            BinOp::Offset => {
                let n = self.operand_scalar(b)?.into_int_value();
                let size = self.i64(self.layout(pointee)?.size);
                let bd = &self.builder;
                let by = bd.build_int_mul(n, size, "").map_err(e)?;
                bd.build_int_add(x, by, "").map_err(e)?.into()
            }
            BinOp::Eq | BinOp::Ne => {
                let pb = self.operand_ptr(b)?;
                let y = self.load_i64(pb)?;
                let bd = &self.builder;
                let pred = if op == BinOp::Eq {
                    IntPredicate::EQ
                } else {
                    IntPredicate::NE
                };
                let c = bd.build_int_compare(pred, x, y, "").map_err(e)?;
                bd.build_int_z_extend(c, self.llcx.i8_type(), "")
                    .map_err(e)?
                    .into()
            }
            _ => return Err(format!("MIR to LLVM: {} on raw pointers", op.name())),
        };
        self.store(dst, v)
    }

    /// `x op y` and whether it overflowed `ty`.
    pub(super) fn checked(
        &self,
        op: BinOp,
        ty: Ty,
        x: IntValue<'ctx>,
        y: IntValue<'ctx>,
    ) -> R<(IntValue<'ctx>, IntValue<'ctx>)> {
        let signed = self.int_of(ty).is_some_and(IntTy::signed);
        let it = x.get_type();
        let bits = it.get_bit_width();
        let b = &self.builder;
        let intrinsic = |name: &str| -> R<(IntValue<'ctx>, IntValue<'ctx>)> {
            let i = inkwell::intrinsics::Intrinsic::find(name)
                .ok_or_else(|| format!("no intrinsic {name}"))?;
            let f = i
                .get_declaration(&self.module, &[it.into()])
                .ok_or_else(|| format!("no declaration of {name}"))?;
            let r = b
                .build_call(f, &[x.into(), y.into()], "")
                .map_err(e)?
                .try_as_basic_value()
                .basic()
                .ok_or("an overflow intrinsic returns nothing")?
                .into_struct_value();
            let v = b.build_extract_value(r, 0, "").map_err(e)?.into_int_value();
            let o = b.build_extract_value(r, 1, "").map_err(e)?.into_int_value();
            Ok((v, o))
        };
        // `x ± c` for a constant `c` overflows exactly when `x` is past a
        // bound: a compare and a `nsw`/`nuw` operation, which LLVM's loop
        // and range analyses see through where they do not see through
        // the overflow intrinsics (a bit-count loop becomes `popcnt`).
        let (cx, cy) = (x.is_const(), y.is_const());
        if matches!(op, BinOp::Add | BinOp::Sub) && bits <= 64 && (cy || (cx && op == BinOp::Add)) {
            let (v, c) = if cy { (x, y) } else { (y, x) };
            let width = |n: i128| -> i128 {
                if signed {
                    n
                } else {
                    n & ((1i128 << bits) - 1)
                }
            };
            let c = if signed {
                c.get_sign_extended_constant().map(i128::from)
            } else {
                c.get_zero_extended_constant().map(i128::from)
            };
            if let Some(c) = c.map(width) {
                let (min, max) = if signed {
                    (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
                } else {
                    (0, (1i128 << bits) - 1)
                };
                // The overflow test as `v pred bound`, or none when `c` is 0.
                let test = match (op, c.signum()) {
                    (_, 0) => None,
                    (BinOp::Add, 1) | (BinOp::Sub, -1) => {
                        let bound = if op == BinOp::Add { max - c } else { max + c };
                        Some((
                            if signed {
                                IntPredicate::SGT
                            } else {
                                IntPredicate::UGT
                            },
                            bound,
                        ))
                    }
                    _ => {
                        let bound = if op == BinOp::Add { min - c } else { min + c };
                        Some((
                            if signed {
                                IntPredicate::SLT
                            } else {
                                IntPredicate::ULT
                            },
                            bound,
                        ))
                    }
                };
                let o = match test {
                    None => self.llcx.bool_type().const_zero(),
                    Some((pred, bound)) => {
                        let bound = it.const_int(bound as u64, signed);
                        b.build_int_compare(pred, v, bound, "").map_err(e)?
                    }
                };
                let r = match (op, signed) {
                    (BinOp::Add, true) => b.build_int_nsw_add(x, y, ""),
                    (BinOp::Add, false) => b.build_int_nuw_add(x, y, ""),
                    (_, true) => b.build_int_nsw_sub(x, y, ""),
                    (_, false) => b.build_int_nuw_sub(x, y, ""),
                }
                .map_err(e)?;
                return Ok((r, o));
            }
        }
        let s = if signed { "s" } else { "u" };
        match op {
            BinOp::Add => intrinsic(&format!("llvm.{s}add.with.overflow")),
            BinOp::Sub => intrinsic(&format!("llvm.{s}sub.with.overflow")),
            BinOp::Mul => intrinsic(&format!("llvm.{s}mul.with.overflow")),
            BinOp::Shl | BinOp::Shr => {
                // The amount is range-checked in the wider of its own width
                // and the value's, before it is cut to the value's: an
                // `i128` amount of 2^64 shifting an `i8` must trap, not
                // shift by its low bits (B-2026-11-16-322). Unsigned, a
                // negative amount reads as at least the bit width.
                let yt = y.get_type();
                let wide = if yt.get_bit_width() > bits { yt } else { it };
                let yw = b.build_int_cast_sign_flag(y, wide, false, "").map_err(e)?;
                let o = b
                    .build_int_compare(
                        IntPredicate::UGE,
                        yw,
                        wide.const_int(u64::from(bits), false),
                        "",
                    )
                    .map_err(e)?;
                let y = b.build_int_cast_sign_flag(yw, it, false, "").map_err(e)?;
                let masked = b
                    .build_and(y, it.const_int(u64::from(bits - 1), false), "")
                    .map_err(e)?;
                let v = match op {
                    BinOp::Shl => b.build_left_shift(x, masked, "").map_err(e)?,
                    _ => b.build_right_shift(x, masked, signed, "").map_err(e)?,
                };
                Ok((v, o))
            }
            BinOp::Div | BinOp::Rem => {
                // `MIN / -1` overflows; division by zero is its own abort,
                // checked before this.
                let o = if signed {
                    let min = it.const_int(1u64 << ((bits - 1).min(63)), false);
                    let min = if bits > 64 {
                        b.build_left_shift(
                            it.const_int(1, false),
                            it.const_int(u64::from(bits - 1), false),
                            "",
                        )
                        .map_err(e)?
                    } else {
                        min
                    };
                    let is_min = b
                        .build_int_compare(IntPredicate::EQ, x, min, "")
                        .map_err(e)?;
                    let neg1 = b
                        .build_int_compare(IntPredicate::EQ, y, it.const_all_ones(), "")
                        .map_err(e)?;
                    b.build_and(is_min, neg1, "").map_err(e)?
                } else {
                    self.llcx.bool_type().const_zero()
                };
                // Divide by 1 where it would overflow, so the instruction
                // itself never traps.
                let safe_y = b
                    .build_select(o, it.const_int(1, false), y, "")
                    .map_err(e)?
                    .into_int_value();
                let v = self
                    .binop(op, ty, x.into(), safe_y.into())?
                    .into_int_value();
                Ok((v, o))
            }
            _ => Err(format!("MIR to LLVM: checked {}", op.name())),
        }
    }

    /// `VolatileRead` / `VolatileWrite` (B-2026-11-26-97): the value copied
    /// as it is, with the access behind the raw pointer volatile: the load
    /// of the operand when `read`, the store into `dst` otherwise. A scalar
    /// moves as one load and one store, the volatile one at the type's
    /// alignment (an access split into bytes is no register access); a
    /// wider value as one volatile `llvm.memcpy`. The other side stays an
    /// ordinary access to a local, so it still promotes to a register.
    fn volatile_copy(&mut self, dst: PointerValue<'ctx>, read: bool, a: &Operand, ty: Ty) -> R<()> {
        let lay = self.layout(ty)?;
        if lay.size == 0 {
            return Ok(());
        }
        let src = self.operand_ptr(a)?;
        let lt = self.llvm_ty(ty)?;
        let align = u32::try_from(lay.align.max(1)).unwrap_or(1);
        if lt.is_int_type() || lt.is_float_type() || lt.is_pointer_type() {
            let v = self.builder.build_load(lt, src, "").map_err(e)?;
            let li = v
                .as_instruction_value()
                .ok_or("MIR to LLVM: a volatile load that is no instruction")?;
            let si = self.builder.build_store(dst, v).map_err(e)?;
            let (vol, plain) = if read { (li, si) } else { (si, li) };
            vol.set_volatile(true).map_err(|m| m.to_string())?;
            vol.set_alignment(align).map_err(|m| m.to_string())?;
            plain.set_alignment(1).map_err(|m| m.to_string())?;
            return Ok(());
        }
        let i = inkwell::intrinsics::Intrinsic::find("llvm.memcpy")
            .ok_or("no intrinsic llvm.memcpy")?;
        let pt = self.ptr_ty();
        let f = i
            .get_declaration(
                &self.module,
                &[pt.into(), pt.into(), self.llcx.i64_type().into()],
            )
            .ok_or("llvm.memcpy has no declaration")?;
        let volatile = self.llcx.bool_type().const_int(1, false);
        self.builder
            .build_call(
                f,
                &[
                    dst.into(),
                    src.into(),
                    self.i64(lay.size).into(),
                    volatile.into(),
                ],
                "",
            )
            .map_err(e)?;
        Ok(())
    }

    fn cast(&mut self, dst: PointerValue<'ctx>, kind: CastKind, a: &Operand, to: Ty) -> R<()> {
        if let CastKind::VolatileRead | CastKind::VolatileWrite = kind {
            return self.volatile_copy(dst, kind == CastKind::VolatileRead, a, to);
        }
        let from = self.operand_type(a)?;
        if self.narrow_float(from).is_some() || self.narrow_float(to).is_some() {
            return self.narrow_cast(dst, kind, a, from, to);
        }
        match kind {
            CastKind::RefToPtr | CastKind::PtrToPtr => return self.store_operand(dst, a),
            // A raw pointer is stored as its 64-bit address.
            CastKind::PtrToInt => {
                let pa = self.operand_ptr(a)?;
                let x = self.load_i64(pa)?;
                let tt = self.llvm_ty(to)?.into_int_type();
                let v = self
                    .builder
                    .build_int_cast_sign_flag(x, tt, false, "")
                    .map_err(e)?;
                return self.store(dst, v.into());
            }
            CastKind::IntToPtr => {
                let x = self.operand_scalar(a)?.into_int_value();
                let v = self
                    .builder
                    .build_int_cast_sign_flag(x, self.llcx.i64_type(), false, "")
                    .map_err(e)?;
                return self.store(dst, v.into());
            }
            CastKind::Downgrade => {
                // A new weak handle to what a `ref shared T`, `ref weak T`
                // or `ref Option[shared T]` reaches: one more weak count;
                // nothing gives the empty (null) weak handle.
                let h = self.handle_behind(a)?;
                let atomic = self.atomic_counts(from);
                let live = self.builder.build_is_not_null(h, "").map_err(e)?;
                self.if_then(live, |cx| {
                    let w = cx.weak_count_ptr(h, from)?;
                    cx.add_count(w, true, atomic)?;
                    Ok(())
                })?;
                return self.store(dst, h.into());
            }
            CastKind::Upgrade => return self.upgrade(dst, a, to),
            CastKind::Erase => return self.erase(dst, a, from, to),
            CastKind::ToDyn(vt) => return self.coerce_dyn(dst, a, vt, to),
            _ => {}
        }
        let x = self.operand_scalar(a)?;
        let tt: BasicTypeEnum = self.llvm_ty(to)?;
        let b = &self.builder;
        let src_signed = self.int_of(from).is_some_and(IntTy::signed);
        let v: BasicValueEnum = match kind {
            CastKind::IntToInt
            | CastKind::IntToChar
            | CastKind::CharToInt
            | CastKind::BoolToInt => b
                .build_int_cast_sign_flag(x.into_int_value(), tt.into_int_type(), src_signed, "")
                .map_err(e)?
                .into(),
            CastKind::IntToFloat if src_signed => b
                .build_signed_int_to_float(x.into_int_value(), tt.into_float_type(), "")
                .map_err(e)?
                .into(),
            CastKind::IntToFloat => b
                .build_unsigned_int_to_float(x.into_int_value(), tt.into_float_type(), "")
                .map_err(e)?
                .into(),
            CastKind::FloatToInt => {
                // Saturating, NaN to 0, as the interpreter's `as` is.
                let dst_signed = self.int_of(to).is_some_and(IntTy::signed);
                let name = if dst_signed {
                    "llvm.fptosi.sat"
                } else {
                    "llvm.fptoui.sat"
                };
                let i = inkwell::intrinsics::Intrinsic::find(name).ok_or("no fpto*i.sat")?;
                let f = i
                    .get_declaration(&self.module, &[tt, x.get_type()])
                    .ok_or("no fpto*i.sat declaration")?;
                b.build_call(f, &[x.into()], "")
                    .map_err(e)?
                    .try_as_basic_value()
                    .basic()
                    .ok_or("fpto*i.sat returns nothing")?
            }
            CastKind::FloatToFloat => b
                .build_float_cast(x.into_float_value(), tt.into_float_type(), "")
                .map_err(e)?
                .into(),
            _ => unreachable!("handled above"),
        };
        self.store(dst, v)
    }

    /// A cast from or to `f16` / `bf16`, through `f32` as the interpreter
    /// rounds: an integer or an `f64` reaches `f32` first.
    fn narrow_cast(
        &mut self,
        dst: PointerValue<'ctx>,
        kind: CastKind,
        a: &Operand,
        from: Ty,
        to: Ty,
    ) -> R<()> {
        let x = self.operand_scalar(a)?;
        let f32t = self.llcx.f32_type();
        let f64t = self.llcx.f64_type();
        // The source as an `f32`, or an integer as it is.
        let v: BasicValueEnum = match kind {
            CastKind::IntToFloat => {
                let signed = self.int_of(from).is_some_and(IntTy::signed);
                let b = &self.builder;
                let w = if signed {
                    b.build_signed_int_to_float(x.into_int_value(), f64t, "")
                } else {
                    b.build_unsigned_int_to_float(x.into_int_value(), f64t, "")
                }
                .map_err(e)?;
                b.build_float_trunc(w, f32t, "").map_err(e)?.into()
            }
            CastKind::FloatToFloat | CastKind::FloatToInt => {
                let f = self.float_of(x, from)?;
                if self.narrow_float(from).is_some() {
                    f.into()
                } else {
                    self.builder
                        .build_float_cast(f, f32t, "")
                        .map_err(e)?
                        .into()
                }
            }
            _ => {
                return Err(format!(
                    "MIR to LLVM: a cast from `{}` to `{}` is not lowered yet",
                    self.tys.display(from),
                    self.tys.display(to)
                ))
            }
        };
        if let Some(ft) = self.narrow_float(to) {
            let h = self.narrow_bits(v.into_float_value(), ft)?;
            return self.store(dst, h.into());
        }
        // From a narrow float to a wider float or an integer: the widened
        // value, cast on.
        let f = v.into_float_value();
        let tt = self.llvm_ty(to)?;
        let out: BasicValueEnum = match kind {
            CastKind::FloatToInt => {
                let signed = self.int_of(to).is_some_and(IntTy::signed);
                let name = if signed {
                    "llvm.fptosi.sat"
                } else {
                    "llvm.fptoui.sat"
                };
                let i = inkwell::intrinsics::Intrinsic::find(name).ok_or("no fpto*i.sat")?;
                let fd = i
                    .get_declaration(&self.module, &[tt, f32t.into()])
                    .ok_or("no fpto*i.sat declaration")?;
                self.builder
                    .build_call(fd, &[f.into()], "")
                    .map_err(e)?
                    .try_as_basic_value()
                    .basic()
                    .ok_or("fpto*i.sat returns nothing")?
            }
            _ => self
                .builder
                .build_float_cast(f, tt.into_float_type(), "")
                .map_err(e)?
                .into(),
        };
        self.store(dst, out)
    }

    /// A closure or function item as an erased `Fn` value.
    fn erase(&mut self, dst: PointerValue<'ctx>, a: &Operand, from: Ty, to: Ty) -> R<()> {
        self.erase_into(dst, a, from, to)
    }

    /// `weak T` to `Option[shared T]`: `Some` with one more strong count
    /// while the object lives, else `None`.
    fn upgrade(&mut self, dst: PointerValue<'ctx>, a: &Operand, to: Ty) -> R<()> {
        let (adt, _) = self
            .tys
            .tcx()
            .adt_of(to)
            .ok_or("an upgrade does not make an Option")?;
        let some = adt
            .variants
            .iter()
            .position(|v| v.name == "Some")
            .ok_or("an upgrade's Option has no Some")? as u32;
        let none = 1 - some;
        let h = self.handle_behind(a)?;
        let atomic = self.atomic_counts(to);
        self.store_tag(dst, to, none)?;
        let live = self.builder.build_is_not_null(h, "").map_err(e)?;
        self.if_then(live, |cx| {
            let alive = cx.retain_if_alive(h, atomic)?;
            cx.if_then(alive, |cx| {
                cx.store_tag(dst, to, some)?;
                let off =
                    layout::field_offset(cx.tys, to, Some(some), 0).ok_or("Some has no field")?;
                let at = cx.offset(dst, off)?;
                cx.store(at, h.into())
            })
        })
    }

    /// The handle (null for none) that the operand reaches through its
    /// references: a `shared T` or `weak T` slot holds it, and an
    /// `Option[shared T]` holds it in `Some`.
    fn handle_behind(&mut self, a: &Operand) -> R<PointerValue<'ctx>> {
        let mut t = self.operand_type(a)?;
        let mut p = self.operand_ptr(a)?;
        while let TyKind::Ref(i) | TyKind::MutRef(i) = self.tys.kind(t) {
            p = self.load_ptr(p)?;
            t = i;
        }
        match self.tys.kind(t) {
            TyKind::Shared(_) | TyKind::Weak(_) => self.load_ptr(p),
            TyKind::Adt(_) => {
                let (adt, _) = self.tys.tcx().adt_of(t).ok_or("not an Option")?;
                let some = adt
                    .variants
                    .iter()
                    .position(|v| v.name == "Some")
                    .ok_or("a handle behind a non-Option")? as u32;
                let off = self.field_offset(t, Some(some), 0)?;
                let tag = self.load_tag(p, t)?;
                let is_some = self
                    .builder
                    .build_int_compare(
                        IntPredicate::EQ,
                        tag,
                        tag.get_type().const_int(u64::from(some), false),
                        "",
                    )
                    .map_err(e)?;
                let h = self.load_ptr(self.offset(p, off)?)?;
                let null = self.ptr_ty().const_null();
                Ok(self
                    .builder
                    .build_select(is_some, h, null, "")
                    .map_err(e)?
                    .into_pointer_value())
            }
            _ => Err(format!(
                "MIR to LLVM: a handle behind a `{}`",
                self.tys.display(t)
            )),
        }
    }

    // ── aggregates and enums ───────────────────────────────────────

    fn aggregate(
        &mut self,
        dst: PointerValue<'ctx>,
        ty: Ty,
        kind: &AggregateKind,
        ops: &[Operand],
    ) -> R<()> {
        match kind {
            AggregateKind::Tuple | AggregateKind::Closure { .. } => {
                for (i, op) in ops.iter().enumerate() {
                    let off = self.field_offset(ty, None, i as u32)?;
                    let at = self.offset(dst, off)?;
                    self.store_operand(at, op)?;
                }
                Ok(())
            }
            AggregateKind::Array(el) => {
                let size = self.layout(*el)?.size;
                if let Some(g) = self.const_array_global(ty, ops)? {
                    let total = self.layout(ty)?.size;
                    self.builder
                        .build_memcpy(dst, 1, g, 8, self.i64(total))
                        .map_err(e)?;
                    return Ok(());
                }
                // A repeat literal (`[0; 65536]`) comes as N copies of one
                // place: a loop, not N stores.
                if ops.len() > 16
                    && matches!(&ops[0], Operand::Copy(_))
                    && ops.iter().all(|o| o == &ops[0])
                {
                    let src = self.operand_ptr(&ops[0])?;
                    let n = self.i64(ops.len() as u64);
                    return self.count_loop(n, |cx, i| {
                        let at = cx.elem_ptr(dst, i, size)?;
                        cx.copy(at, src, *el)
                    });
                }
                for (i, op) in ops.iter().enumerate() {
                    let at = self.offset(dst, size * i as u64)?;
                    self.store_operand(at, op)?;
                }
                Ok(())
            }
            AggregateKind::Adt { ty: aty, variant } => self.fill_adt(dst, *aty, variant.0, ops),
            AggregateKind::Shared { ty: sty, variant } => {
                let body = layout::body_layout(self.tys, *sty)
                    .ok_or("a shared type has no body layout")?;
                let off = self.shared_body_off(*sty).unwrap_or(SHARED_COUNTS);
                let malloc = self.libc_fn("malloc");
                let h = self
                    .builder
                    .build_call(malloc, &[self.i64(off + body.size.max(1)).into()], "box")
                    .map_err(e)?
                    .try_as_basic_value()
                    .basic()
                    .ok_or("malloc returns nothing")?
                    .into_pointer_value();
                self.builder.build_store(h, self.i64(1)).map_err(e)?;
                // The strong handles together hold one weak count, given
                // back once the body is dropped ([`Cx::release_last`]).
                if self.has_weak_count(*sty) {
                    let w = self.offset(h, 8)?;
                    self.builder.build_store(w, self.i64(1)).map_err(e)?;
                }
                let b = self.offset(h, off)?;
                self.fill_adt(b, *sty, variant.0, ops)?;
                self.store(dst, h.into())
            }
        }
    }

    /// A private constant global holding the array literal `ty = [ops]`
    /// when every element is a constant: a scalar, or a tuple, array or
    /// plain struct of them built in a temporary just before (`_5 = (const
    /// 1, const 2); ...; _4 = [copy _5, ...]`, how `const MOVES: Array[(i64,
    /// i64), 8]` reaches a use). Copied from the global, the literal is one
    /// `memcpy`, and LLVM, seeing the slot written only by a copy of
    /// constant memory, reads the global in its place: the loop over it
    /// then folds each element to a constant once unrolled, where N stores
    /// per use and loads of unknown values were left before (kata 1197's
    /// `for (dx, dy) in MOVES`, B-2026-11-18-39). The global is an array of
    /// the narrowest scalar any element has, so LLVM's unroller can read an
    /// `i64` element out of an `[N x i64]` while weighing the loop.
    fn const_array_global(&self, ty: Ty, ops: &[Operand]) -> R<Option<PointerValue<'ctx>>> {
        if ops.len() < 2 || std::env::var("KARAC_MIR_CONST_ARRAYS").as_deref() == Ok("0") {
            return Ok(None);
        }
        let Some(stmt) = self.aggregate_index(ops) else {
            return Ok(None);
        };
        let kind = AggregateKind::Array(match self.tys.kind(ty) {
            TyKind::Array(el, _) => el,
            _ => return Ok(None),
        });
        let mut leaves = Vec::new();
        if !self.const_leaves(ty, &kind, ops, 0, stmt, 0, &mut leaves)? {
            return Ok(None);
        }
        let total = self.layout(ty)?.size;
        let Some(w) = leaves.iter().map(|l| l.1).min() else {
            return Ok(None);
        };
        if !matches!(w, 1 | 2 | 4 | 8)
            || total % w != 0
            || leaves.iter().any(|l| l.0 % w != 0 || l.1 % w != 0)
        {
            return Ok(None);
        }
        let mut bytes = vec![0u8; total as usize];
        for (off, size, bits) in &leaves {
            let b = bits.to_le_bytes();
            bytes[*off as usize..(*off + *size) as usize].copy_from_slice(&b[..*size as usize]);
        }
        let it = match w {
            1 => self.llcx.i8_type(),
            2 => self.llcx.i16_type(),
            4 => self.llcx.i32_type(),
            _ => self.llcx.i64_type(),
        };
        let words: Vec<_> = bytes
            .chunks(w as usize)
            .map(|c| {
                let mut v = [0u8; 8];
                v[..c.len()].copy_from_slice(c);
                it.const_int(u64::from_le_bytes(v), false)
            })
            .collect();
        let data = it.const_array(&words);
        let g = self.module.add_global(data.get_type(), None, "const.array");
        g.set_initializer(&data);
        g.set_constant(true);
        g.set_linkage(Linkage::Private);
        g.set_unnamed_addr(true);
        // Aligned as the array's layout says: a `ref` to it promises that
        // alignment (B-2026-12-04-55).
        g.set_alignment(self.layout(ty)?.align.max(8) as u32);
        Ok(Some(g.as_pointer_value()))
    }

    /// The index in the block being lowered of the aggregate statement
    /// whose operands are `ops`.
    fn aggregate_index(&self, ops: &[Operand]) -> Option<usize> {
        let body = self.body?;
        let block = body.blocks.get(self.cur_block)?;
        block.statements.iter().position(|s| {
            matches!(&s.kind, StatementKind::Assign(_, Rvalue::Aggregate(_, o))
                if std::ptr::eq(o.as_ptr(), ops.as_ptr()))
        })
    }

    /// Collects the scalar leaves (offset, size, little-endian bits) of the
    /// aggregate `ty = kind(ops)` placed at `base`; `false` when one is not
    /// a constant. `before` is the statement index in the block being
    /// lowered that a temporary's one write must precede.
    #[allow(clippy::too_many_arguments)]
    fn const_leaves(
        &self,
        ty: Ty,
        kind: &AggregateKind,
        ops: &[Operand],
        base: u64,
        before: usize,
        depth: u32,
        out: &mut Vec<(u64, u64, u128)>,
    ) -> R<bool> {
        if depth > 4 {
            return Ok(false);
        }
        for (i, op) in ops.iter().enumerate() {
            let off = match kind {
                AggregateKind::Array(el) => self.layout(*el)?.size * i as u64,
                AggregateKind::Tuple => self.field_offset(ty, None, i as u32)?,
                AggregateKind::Adt { ty: aty, .. }
                    if layout::enum_tag(self.tys, *aty).is_none()
                        && !layout::boxed_field(self.tys, *aty, None, i as u32) =>
                {
                    self.field_offset(ty, None, i as u32)?
                }
                _ => return Ok(false),
            };
            let at = base + off;
            match op {
                Operand::Const(c) => {
                    let size = self.layout(c.ty)?.size;
                    let bits = match (&c.kind, self.tys.kind(c.ty)) {
                        (ConstKind::Scalar(v), TyKind::Int(_) | TyKind::Bool | TyKind::Char) => *v,
                        (ConstKind::Float(b), TyKind::Float(FloatTy::F64)) => u128::from(*b),
                        (ConstKind::Float(b), TyKind::Float(FloatTy::F32)) => {
                            u128::from((f64::from_bits(*b) as f32).to_bits())
                        }
                        _ => return Ok(false),
                    };
                    match size {
                        1 | 2 | 4 | 8 => {
                            out.push((at, size, bits & ((1u128 << (size * 8)) - 1)));
                        }
                        // A 16-byte leaf is two 8-byte ones.
                        16 => {
                            out.push((at, 8, bits & u128::from(u64::MAX)));
                            out.push((at + 8, 8, bits >> 64));
                        }
                        _ => return Ok(false),
                    }
                }
                Operand::Copy(p) | Operand::Move(p) if p.projection.is_empty() => {
                    let Some((k, o)) = self.single_aggregate_def(p.local, before) else {
                        return Ok(false);
                    };
                    let lty = self.place_type(p)?;
                    if !self.const_leaves(lty, k, o, at, before, depth + 1, out)? {
                        return Ok(false);
                    }
                }
                _ => return Ok(false),
            }
        }
        Ok(true)
    }

    /// The aggregate that is local `l`'s only write, when that write is a
    /// statement of the block being lowered before `before`, `l` is no
    /// parameter, and nothing borrows it or takes a call's result in it.
    fn single_aggregate_def(
        &self,
        l: Local,
        before: usize,
    ) -> Option<(&AggregateKind, &[Operand])> {
        let body = self.body?;
        if (l.0 as usize) <= body.arg_count {
            return None;
        }
        let mut found = None;
        for (bi, b) in body.blocks.iter().enumerate() {
            for (si, s) in b.statements.iter().enumerate() {
                match &s.kind {
                    StatementKind::Assign(p, rv) => {
                        if p.local == l {
                            match rv {
                                Rvalue::Aggregate(k, o)
                                    if p.projection.is_empty()
                                        && found.is_none()
                                        && bi == self.cur_block
                                        && si < before =>
                                {
                                    found = Some((k, o.as_slice()));
                                }
                                _ => return None,
                            }
                        }
                        if let Rvalue::Ref(_, q) = rv {
                            if q.local == l {
                                return None;
                            }
                        }
                    }
                    StatementKind::SetDiscriminant(p, _) if p.local == l => return None,
                    _ => {}
                }
            }
            if let TerminatorKind::Call { destination, .. } = &b.terminator.kind {
                if destination.local == l {
                    return None;
                }
            }
        }
        found
    }

    /// Writes variant `v` of the ADT `ty` (plain, or the body of a
    /// `shared` one) with `ops` as its fields at `dst`.
    fn fill_adt(&mut self, dst: PointerValue<'ctx>, ty: Ty, v: u32, ops: &[Operand]) -> R<()> {
        let enum_ = layout::enum_tag(self.tys, ty).is_some();
        let var = enum_.then_some(v);
        for (i, op) in ops.iter().enumerate() {
            let off = self.field_offset(ty, var, i as u32)?;
            let mut at = self.offset(dst, off)?;
            if layout::boxed_field(self.tys, ty, var, i as u32) {
                let fty = self
                    .tys
                    .field_ty(ty, var, i as u32)
                    .ok_or("a boxed field has no type")?;
                at = self.new_box(at, fty)?;
            }
            self.store_operand(at, op)?;
        }
        if enum_ {
            // `dst` is the body itself, also for a `shared` type.
            let plain = match self.tys.kind(ty) {
                TyKind::Shared(a) => self.tys.intern(TyKind::Adt(a)),
                _ => ty,
            };
            self.store_tag(dst, plain, v)?;
        }
        Ok(())
    }

    /// The tag of the enum of type `ty` at `p` (through the handle for a
    /// `shared` one), as an integer of its own width.
    pub(super) fn load_tag(&mut self, p: PointerValue<'ctx>, ty: Ty) -> R<IntValue<'ctx>> {
        let (p, ty) = self.through_shared(p, ty)?;
        self.tag_at(p, ty)
    }

    /// The tag of the enum body of type `ty` at `p` (no `shared` handle to
    /// go through), as an integer of [`layout::enum_tag`]'s width. An
    /// `Option` held as a bare pointer ([`layout::null_niche`]) is `None`
    /// when the pointer is null.
    pub(super) fn tag_at(&mut self, p: PointerValue<'ctx>, ty: Ty) -> R<IntValue<'ctx>> {
        let Some(tag) = layout::enum_tag(self.tys, ty) else {
            // A struct (or an enum with no variants) has discriminant 0.
            return Ok(self.llcx.i8_type().const_zero());
        };
        let it = self.int_ty(tag.size as u32 * 8);
        if let Some((none, some)) = layout::null_niche(self.tys, ty) {
            let q = self.load_ptr(p)?;
            let null = self.builder.build_is_null(q, "").map_err(e)?;
            let v = self
                .builder
                .build_select(
                    null,
                    it.const_int(u64::from(none), false),
                    it.const_int(u64::from(some), false),
                    "tag",
                )
                .map_err(e)?;
            return Ok(v.into_int_value());
        }
        let v = self.builder.build_load(it, p, "tag").map_err(e)?;
        let v = v.into_int_value();
        let Some(c) = self.c_tag_values(ty) else {
            return Ok(v);
        };
        // A `#[repr]` enum stores its declared discriminant, as C does: the
        // variant is the one whose value it is (B-2026-11-16-233).
        let mut k = it.const_zero();
        for (i, &val) in c.values.iter().enumerate().rev() {
            let hit = self
                .builder
                .build_int_compare(IntPredicate::EQ, v, it.const_int(val as u64, true), "")
                .map_err(e)?;
            k = self
                .builder
                .build_select(hit, it.const_int(i as u64, false), k, "")
                .map_err(e)?
                .into_int_value();
        }
        Ok(k)
    }

    /// The C tag of the enum `ty` when the values it stores are not its
    /// variant indices (a `#[repr]` enum with declared discriminants).
    pub(super) fn c_tag_values(&self, ty: Ty) -> Option<std::rc::Rc<crate::ty::CTag>> {
        let (adt, _) = self.tys.tcx().adt_of(ty)?;
        self.tys.tcx().c_tag(adt.def).filter(|c| !c.is_index())
    }

    pub(super) fn store_tag(&mut self, p: PointerValue<'ctx>, ty: Ty, v: u32) -> R<()> {
        let (p, ty) = self.through_shared(p, ty)?;
        let Some(tag) = layout::enum_tag(self.tys, ty) else {
            return Ok(());
        };
        if let Some((none, _)) = layout::null_niche(self.tys, ty) {
            // `Some` is its payload, written on its own; `None` is null.
            if v == none {
                let null = self.ptr_ty().const_null();
                self.store(p, null.into())?;
            }
            return Ok(());
        }
        let it = self.int_ty(tag.size as u32 * 8);
        if let Some(c) = self.c_tag_values(ty) {
            let val = c.values.get(v as usize).copied().unwrap_or(0);
            return self.store(p, it.const_int(val as u64, true).into());
        }
        self.store(p, it.const_int(u64::from(v), false).into())
    }

    /// For a `shared` handle at `p`, its body and the ADT type; otherwise
    /// `p` and `ty` unchanged.
    fn through_shared(&mut self, p: PointerValue<'ctx>, ty: Ty) -> R<(PointerValue<'ctx>, Ty)> {
        match self.tys.kind(ty) {
            TyKind::Shared(_) => self.deref(p, ty),
            _ => Ok((p, ty)),
        }
    }
}

/// `KARAC_MIR_REF_LOADS=0` loads references without what they guarantee
/// ([`Cx::load_ref`]).
fn ref_loads_flag() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| std::env::var("KARAC_MIR_REF_LOADS").as_deref() != Ok("0"))
}
