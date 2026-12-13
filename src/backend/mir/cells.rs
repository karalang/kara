//! The library cells whose methods are lowered here: `Atomic[T]`, the
//! `T` held in place (`src/mir/layout.rs`), and `OnceLock` / `OnceCell`,
//! a handle on the runtime's write-once cell (`karac_runtime_once_*`).
//! Their reference semantics are the interpreter's `atomic_method` and
//! `once_method` (`src/mir/interp.rs`). One task runs at a time on this
//! backend, so an atomic's operations are plain loads and stores.

use inkwell::basic_block::BasicBlock;
use inkwell::values::{IntValue, PointerValue};
use inkwell::{AtomicOrdering, AtomicRMWBinOp, IntPredicate};

use super::callable::Callee;
use super::{Cx, R};
use crate::mir::layout::{library_cell, Cell};
use crate::mir::ty::{FnKind, IntTy};
use crate::mir::{Operand, Place, Ty, TyKind};

fn e<T: ToString>(x: T) -> String {
    x.to_string()
}

impl<'ctx> Cx<'ctx, '_> {
    /// The cell an operand is or points at, and where it is.
    pub(super) fn cell_arg(&mut self, a: &Operand) -> R<(PointerValue<'ctx>, Ty)> {
        let mut t = self.operand_type(a)?;
        let mut p = self.operand_ptr(a)?;
        while let TyKind::Ref(i) | TyKind::MutRef(i) = self.tys.kind(t) {
            p = self.load_ptr(p)?;
            t = i;
        }
        Ok((p, t))
    }

    /// `Semaphore` and `RateLimiter`, one-field handles naming the
    /// runtime's registries; `None` for a method not lowered.
    pub(super) fn limit_native(
        &mut self,
        base: &str,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let dty = self.place_type(dest)?;
        match (base, method, args) {
            ("Semaphore", "new", [n]) => {
                let n = self.int_arg(n)?;
                let id = self.mrt_i64("sem_new", &[n.into()])?;
                let d = self.place_ptr(dest)?;
                self.store(d, id.into())?;
            }
            ("RateLimiter", "new_token_bucket", [r, c]) => {
                let (r, c) = (self.int_arg(r)?, self.int_arg(c)?);
                let id = self.mrt_i64("limiter_new", &[r.into(), c.into()])?;
                let d = self.place_ptr(dest)?;
                self.store(d, id.into())?;
            }
            ("Semaphore" | "RateLimiter", "drop", _) => {}
            ("Semaphore", "acquire", [recv, ms]) => {
                let (cell, _) = self.cell_arg(recv)?;
                let id = self.load_i64(cell)?;
                let ms = self.int_arg(ms)?;
                let d = self.place_ptr(dest)?;
                let ok = self.rt_flag("sem_acquire", &[id.into(), ms.into()])?;
                self.store_result_flag(d, dty, ok, Some("Timeout"))?;
            }
            ("Semaphore", "release", [recv]) => {
                let (cell, _) = self.cell_arg(recv)?;
                let id = self.load_i64(cell)?;
                self.rt("sem_release", &[id.into()])?;
            }
            ("RateLimiter", "try_acquire", [recv, key]) => {
                let (cell, _) = self.cell_arg(recv)?;
                let id = self.load_i64(cell)?;
                let (p, n) = self.str_parts(key)?;
                let ok = self.rt_flag("limiter_try", &[id.into(), p.into(), n.into()])?;
                self.store_bool(dest, ok)?;
                self.drop_moved(&args[1..])?;
            }
            _ => return Ok(None),
        }
        Ok(Some(()))
    }

    /// `CStr` and `CString` (design.md § C-String Literals), each a pointer
    /// to NUL-terminated bytes: a literal's in a private constant, a
    /// `CString`'s in a buffer it owns. `None` for a method not lowered.
    pub(super) fn cstr_native(
        &mut self,
        base: &str,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let dty = self.place_type(dest)?;
        match (base, method) {
            ("CStr", "from_bytes") => {
                let mut bytes = Vec::with_capacity(args.len() + 1);
                for a in args {
                    let v = self.operand_scalar(a)?.into_int_value();
                    let Some(b) = v.get_zero_extended_constant() else {
                        return Err("MIR to LLVM: a `CStr` of non-constant bytes".into());
                    };
                    bytes.push(b as u8);
                }
                bytes.push(0);
                let i8t = self.llcx.i8_type();
                let vals: Vec<_> = bytes
                    .iter()
                    .map(|b| i8t.const_int(u64::from(*b), false))
                    .collect();
                let arr = i8t.const_array(&vals);
                let g = self.module.add_global(arr.get_type(), None, "karac.cstr");
                g.set_initializer(&arr);
                g.set_constant(true);
                g.set_linkage(inkwell::module::Linkage::Private);
                let d = self.place_ptr(dest)?;
                self.store(d, g.as_pointer_value().into())?;
                return Ok(Some(()));
            }
            ("CStr", "from_ptr") => {
                // A `ref CStr`: a slot of this call's frame holding the
                // pointer.
                let p = self.operand_scalar(&args[0])?;
                let slot = self.entry_slot(8, "cstr")?;
                self.store(slot, p)?;
                let d = self.place_ptr(dest)?;
                self.store(d, slot.into())?;
                return Ok(Some(()));
            }
            // A `Str` view converts as its `String` does (example:litesql).
            ("String" | "str", "to_cstring") => {
                let (p, n) = self.str_parts(&args[0])?;
                let d = self.place_ptr(dest)?;
                let ok = self.variant_of(dty, "Ok")?;
                let q = self.offset(d, self.field_offset(dty, Some(ok), 0)?)?;
                let made = self.rt_flag("to_cstring", &[q.into(), p.into(), n.into()])?;
                self.store_result_flag(d, dty, made, Some("InteriorNul"))?;
                self.drop_moved(args)?;
                return Ok(Some(()));
            }
            // `CString.from_bytes(bytes: Slice[u8])`: `to_cstring` over a
            // byte view, which stays its holder's (B-2026-11-06-32).
            ("CString", "from_bytes") => {
                let (p, n, _) = self.view_parts(&args[0])?;
                let d = self.place_ptr(dest)?;
                let ok = self.variant_of(dty, "Ok")?;
                let q = self.offset(d, self.field_offset(dty, Some(ok), 0)?)?;
                let made = self.rt_flag("to_cstring", &[q.into(), p.into(), n.into()])?;
                self.store_result_flag(d, dty, made, Some("InteriorNul"))?;
                self.drop_moved(args)?;
                return Ok(Some(()));
            }
            ("CStr" | "CString", _) => {}
            _ => return Ok(None),
        }
        let Some(recv) = args.first() else {
            return Ok(None);
        };
        let (cell, _) = self.cell_arg(recv)?;
        let h = self.load_ptr(cell)?;
        match method {
            "len" | "is_empty" => {
                let n = self.mrt_i64("cstr_len", &[h.into()])?;
                if method == "len" {
                    self.store_int_as(dest, n, false)?;
                } else {
                    let z = self.is_zero(n)?;
                    self.store_bool(dest, z)?;
                }
            }
            "as_ptr" => {
                let d = self.place_ptr(dest)?;
                self.store(d, h.into())?;
            }
            "bytes" | "as_bytes" => {
                let n = self.mrt_i64("cstr_len", &[h.into()])?;
                let d = self.place_ptr(dest)?;
                self.store(d, h.into())?;
                self.store(self.offset(d, 8)?, n.into())?;
            }
            "to_string_lossy" => {
                // A `String` whatever the bytes (strings.md § C strings).
                let d = self.place_ptr(dest)?;
                let f = self.extern_fn(
                    "karac_mir_cstr_to_string",
                    self.llcx.i32_type().fn_type(
                        &[
                            self.ptr_ty().into(),
                            self.ptr_ty().into(),
                            self.llcx.i8_type().into(),
                        ],
                        false,
                    ),
                );
                let lossy = self.llcx.i8_type().const_int(2, false);
                self.builder
                    .build_call(f, &[d.into(), h.into(), lossy.into()], "")
                    .map_err(e)?;
            }
            "to_string" | "to_str" | "to_string_slice" => {
                let d = self.place_ptr(dest)?;
                let ok = self.variant_of(dty, "Ok")?;
                let q = self.offset(d, self.field_offset(dty, Some(ok), 0)?)?;
                let view = self
                    .llcx
                    .i8_type()
                    .const_int(u64::from(method != "to_string"), false);
                let i32t = self.llcx.i32_type();
                let f = self.extern_fn(
                    "karac_mir_cstr_to_string",
                    i32t.fn_type(
                        &[
                            self.ptr_ty().into(),
                            self.ptr_ty().into(),
                            self.llcx.i8_type().into(),
                        ],
                        false,
                    ),
                );
                let r = self
                    .builder
                    .build_call(f, &[q.into(), h.into(), view.into()], "")
                    .map_err(e)?
                    .try_as_basic_value()
                    .unwrap_basic()
                    .into_int_value();
                let good = self.is_zero(r)?;
                let incomplete = self
                    .builder
                    .build_int_compare(IntPredicate::EQ, r, i32t.const_int(1, false), "")
                    .map_err(e)?;
                let errv = self.variant_of(dty, "Err")?;
                let et = self
                    .tys
                    .field_ty(dty, Some(errv), 0)
                    .ok_or("an `Err` without a payload")?;
                let eq = self.offset(d, self.field_offset(dty, Some(errv), 0)?)?;
                let (inc, bad) = (
                    self.variant_of(et, "IncompleteSequence")?,
                    self.variant_of(et, "InvalidByte")?,
                );
                self.store_result_flag(d, dty, good, None)?;
                let not_good = self.builder.build_not(good, "").map_err(e)?;
                self.if_then(not_good, |cx| {
                    let k = cx
                        .builder
                        .build_select(
                            incomplete,
                            cx.i64(u64::from(inc)),
                            cx.i64(u64::from(bad)),
                            "",
                        )
                        .map_err(e)?
                        .into_int_value();
                    cx.store_tag_dyn(eq, et, k)
                })?;
            }
            _ => return Ok(None),
        }
        Ok(Some(()))
    }

    /// `Mutex[T].acquire(ref self) -> mut ref T` and `release(ref self)`
    /// (B-2026-10-19-23): the runtime keeps the held set, by the cell's
    /// address; the acquire runs once its `__ready` saw the mutex free.
    pub(super) fn mutex_native(
        &mut self,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let ([recv], "acquire" | "release" | "try_mark" | "held_value") = (args, method) else {
            return Ok(None);
        };
        let (cell, _) = self.cell_arg(recv)?;
        if method == "release" {
            self.rt("mutex_release", &[cell.into()])?;
            return Ok(Some(()));
        }
        // `try_lock`'s halves (B-2026-11-19-30): the mark never waits, so
        // it has no wait site, and the value is the cell it marked.
        if method == "try_mark" {
            let ok = self.rt_flag("mutex_try_acquire", &[cell.into()])?;
            self.store_bool(dest, ok)?;
            return Ok(Some(()));
        }
        if method == "held_value" {
            let d = self.place_ptr(dest)?;
            self.store(d, cell.into())?;
            return Ok(Some(()));
        }
        self.wait_site()?;
        self.rt("mutex_acquire", &[cell.into()])?;
        let d = self.place_ptr(dest)?;
        self.store(d, cell.into())?;
        Ok(Some(()))
    }

    /// The methods of `Atomic[T]`, or `None` for one not lowered here.
    pub(super) fn atomic_native(
        &mut self,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let dty = self.place_type(dest)?;
        if method == "new" {
            let d = self.place_ptr(dest)?;
            self.store_operand(d, &args[0])?;
            return Ok(Some(()));
        }
        let Some(recv) = args.first() else {
            return Ok(None);
        };
        let (cell, ct) = self.cell_arg(recv)?;
        let Some(Cell::Inline(t)) = library_cell(self.tys, ct) else {
            return Ok(None);
        };
        // Every operation is sequentially consistent (concurrency.md
        // "Atomics"); a trailing ordering argument is the deprecated form
        // and only ever as strong.
        let seq = AtomicOrdering::SequentiallyConsistent;
        // `Mutex[T].into_inner(own self)` takes the value whatever `T` is,
        // a struct included, so it is answered before the width an atomic
        // operation needs (B-2026-11-15-75).
        if method == "into_inner" {
            let d = self.place_ptr(dest)?;
            self.copy(d, cell, t)?;
            return Ok(Some(()));
        }
        // So is `get_mut`, the reference to the value in place, which
        // `suspending_drop`'s glue drops a `Mutex[T]`'s value through.
        if let ("get_mut", [_]) = (method, args) {
            let d = self.place_ptr(dest)?;
            self.store(d, cell.into())?;
            return Ok(Some(()));
        }
        let width = self.llvm_ty(t)?.into_int_type();
        let align = width.get_bit_width().div_ceil(8);
        match (method, &args[1..]) {
            ("load", [..]) => {
                let v = self.atomic_load(cell, t)?;
                let d = self.place_ptr(dest)?;
                self.store(d, v.into())?;
            }
            ("store", [v, ..]) => {
                let v = self.operand_scalar(v)?;
                let i = self.builder.build_store(cell, v).map_err(e)?;
                i.set_alignment(align).map_err(e)?;
                i.set_atomic_ordering(seq).map_err(e)?;
            }
            ("swap", [v, ..]) => {
                let v = self.operand_scalar(v)?.into_int_value();
                let old = self
                    .builder
                    .build_atomicrmw(AtomicRMWBinOp::Xchg, cell, v, seq)
                    .map_err(e)?;
                let d = self.place_ptr(dest)?;
                self.store(d, old.into())?;
            }
            ("compare_exchange" | "compare_exchange_weak", [x, v, ..]) => {
                let want = self.operand_scalar(x)?.into_int_value();
                let new = self.operand_scalar(v)?.into_int_value();
                let r = self
                    .builder
                    .build_cmpxchg(cell, want, new, seq, seq)
                    .map_err(e)?;
                let old = self
                    .builder
                    .build_extract_value(r, 0, "")
                    .map_err(e)?
                    .into_int_value();
                let same = self
                    .builder
                    .build_extract_value(r, 1, "")
                    .map_err(e)?
                    .into_int_value();
                let d = self.place_ptr(dest)?;
                let (ok, er) = (self.variant_of(dty, "Ok")?, self.variant_of(dty, "Err")?);
                self.store_tag(d, dty, er)?;
                let off = self.field_offset(dty, Some(er), 0)?;
                self.store(self.offset(d, off)?, old.into())?;
                let ok_off = self.field_offset(dty, Some(ok), 0)?;
                self.if_then(same, |cx| {
                    cx.store_tag(d, dty, ok)?;
                    cx.store(cx.offset(d, ok_off)?, old.into())
                })?;
            }
            (m, [v, ..]) if m.starts_with("fetch_") => {
                let rhs = self.operand_scalar(v)?.into_int_value();
                let signed = matches!(
                    self.tys.kind(t),
                    TyKind::Int(
                        IntTy::I8
                            | IntTy::I16
                            | IntTy::I32
                            | IntTy::I64
                            | IntTy::I128
                            | IntTy::Isize
                    )
                );
                let bool = matches!(self.tys.kind(t), TyKind::Bool);
                let op = &m["fetch_".len()..];
                let rmw = match (op, signed) {
                    ("add", _) => Some(AtomicRMWBinOp::Add),
                    ("sub", _) => Some(AtomicRMWBinOp::Sub),
                    ("and", _) => Some(AtomicRMWBinOp::And),
                    ("or", _) => Some(AtomicRMWBinOp::Or),
                    ("xor", _) => Some(AtomicRMWBinOp::Xor),
                    // A bool's nand is masked back to one bit below.
                    ("nand", _) if !bool => Some(AtomicRMWBinOp::Nand),
                    ("max", true) => Some(AtomicRMWBinOp::Max),
                    ("max", false) => Some(AtomicRMWBinOp::UMax),
                    ("min", true) => Some(AtomicRMWBinOp::Min),
                    ("min", false) => Some(AtomicRMWBinOp::UMin),
                    _ => None,
                };
                let old = match rmw {
                    Some(rmw) => self
                        .builder
                        .build_atomicrmw(rmw, cell, rhs, seq)
                        .map_err(e)?,
                    None => {
                        // A compare-and-swap loop over the plain update.
                        let f = self.cur_fn()?;
                        let (top, done) = (
                            self.llcx.append_basic_block(f, "atomic.update"),
                            self.llcx.append_basic_block(f, "atomic.updated"),
                        );
                        let first = self.atomic_load(cell, t)?;
                        let from = self.builder.get_insert_block().ok_or("no block")?;
                        self.builder.build_unconditional_branch(top).map_err(e)?;
                        self.builder.position_at_end(top);
                        let phi = self.builder.build_phi(width, "").map_err(e)?;
                        let old = phi.as_basic_value().into_int_value();
                        let Some(new) = self.fetch_op(op, old, rhs, signed)? else {
                            return Ok(None);
                        };
                        let new = if bool {
                            let one = new.get_type().const_int(1, false);
                            self.builder.build_and(new, one, "").map_err(e)?
                        } else {
                            new
                        };
                        let r = self
                            .builder
                            .build_cmpxchg(cell, old, new, seq, seq)
                            .map_err(e)?;
                        let seen = self
                            .builder
                            .build_extract_value(r, 0, "")
                            .map_err(e)?
                            .into_int_value();
                        let swapped = self
                            .builder
                            .build_extract_value(r, 1, "")
                            .map_err(e)?
                            .into_int_value();
                        let again = self.builder.get_insert_block().ok_or("no block")?;
                        phi.add_incoming(&[(&first, from), (&seen, again)]);
                        self.builder
                            .build_conditional_branch(swapped, done, top)
                            .map_err(e)?;
                        self.builder.position_at_end(done);
                        old
                    }
                };
                let d = self.place_ptr(dest)?;
                self.store(d, old.into())?;
            }
            _ => return Ok(None),
        }
        Ok(Some(()))
    }

    /// The sequentially consistent load of the `Atomic[T]` cell at `cell`.
    fn atomic_load(&self, cell: PointerValue<'ctx>, t: Ty) -> R<IntValue<'ctx>> {
        let width = self.llvm_ty(t)?.into_int_type();
        let v = self
            .builder
            .build_load(width, cell, "")
            .map_err(e)?
            .into_int_value();
        let i = v.as_instruction().ok_or("a load")?;
        i.set_alignment(width.get_bit_width().div_ceil(8))
            .map_err(e)?;
        i.set_atomic_ordering(AtomicOrdering::SequentiallyConsistent)
            .map_err(e)?;
        Ok(v)
    }

    fn fetch_op(
        &self,
        op: &str,
        a: IntValue<'ctx>,
        b: IntValue<'ctx>,
        signed: bool,
    ) -> R<Option<IntValue<'ctx>>> {
        let bl = &self.builder;
        let v = match op {
            "add" => bl.build_int_add(a, b, ""),
            "sub" => bl.build_int_sub(a, b, ""),
            "and" => bl.build_and(a, b, ""),
            "or" => bl.build_or(a, b, ""),
            "xor" => bl.build_xor(a, b, ""),
            "nand" => {
                let x = bl.build_and(a, b, "").map_err(e)?;
                bl.build_not(x, "")
            }
            "max" | "min" => {
                let pred = match (op == "max", signed) {
                    (true, true) => IntPredicate::SGT,
                    (true, false) => IntPredicate::UGT,
                    (false, true) => IntPredicate::SLT,
                    (false, false) => IntPredicate::ULT,
                };
                let c = bl.build_int_compare(pred, a, b, "").map_err(e)?;
                return Ok(Some(
                    bl.build_select(c, a, b, "").map_err(e)?.into_int_value(),
                ));
            }
            _ => return Ok(None),
        };
        Ok(Some(v.map_err(e)?))
    }

    /// `LazyLock[T]`: its one word points at a block holding a `OnceLock`
    /// handle and the erased initializer after it. `get` runs the
    /// initializer the first time and hands out the held value after, as
    /// the interpreter's `LazyLock` does. A `LazyLock` is a module-level
    /// binding that lives as long as the program, so the block is never
    /// freed. `None` for a method not lowered here.
    pub(super) fn lazy_native(
        &mut self,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        match (method, args) {
            ("new", [f]) => {
                let ft = self.operand_type(f)?;
                if !matches!(self.tys.kind(ft), TyKind::Fn { .. }) {
                    return Ok(None);
                }
                let size = 8 + self.layout(ft)?.size;
                let malloc = self.libc_fn("malloc");
                let block = self
                    .builder
                    .build_call(malloc, &[self.i64(size).into()], "lazy")
                    .map_err(e)?
                    .try_as_basic_value()
                    .unwrap_basic()
                    .into_pointer_value();
                let h = self.mrt_ptr_named("karac_runtime_once_new", &[])?;
                self.store(block, h.into())?;
                let fp = self.operand_ptr(f)?;
                self.copy(self.offset(block, 8)?, fp, ft)?;
                let d = self.place_ptr(dest)?;
                self.store(d, block.into())?;
                Ok(Some(()))
            }
            ("get", [recv]) => {
                let (cell, ct) = self.cell_arg(recv)?;
                let Some(t) = self
                    .tys
                    .tcx()
                    .adt_of(ct)
                    .and_then(|(_, a)| a.first().copied())
                else {
                    return Ok(None);
                };
                let ft = self.tys.intern(TyKind::Fn {
                    ref_captures: false,
                    params: Vec::new(),
                    ret: t,
                    kind: FnKind::Fn,
                });
                let size = self.layout(t)?.size;
                let block = self.load_ptr(cell)?;
                let h = self.load_ptr(block)?;
                let p = self.mrt_ptr_named("karac_runtime_once_get", &[h.into()])?;
                let unset = self.builder.build_is_null(p, "").map_err(e)?;
                let at = self.offset(block, 8)?;
                self.if_then(unset, |cx| {
                    let tmp = cx.temp(t, "lazy")?;
                    let c = Callee::Erased {
                        at,
                        ty: ft,
                        consume: false,
                    };
                    cx.call_callee(&c, tmp, &[])?;
                    cx.rt_int_named(
                        "karac_runtime_once_set",
                        &[h.into(), tmp.into(), cx.i64(size).into()],
                        8,
                    )?;
                    Ok(())
                })?;
                let p = self.mrt_ptr_named("karac_runtime_once_get", &[h.into()])?;
                let d = self.place_ptr(dest)?;
                self.store(d, p.into())?;
                Ok(Some(()))
            }
            _ => Ok(None),
        }
    }

    /// The methods of `OnceLock[T]` / `OnceCell[T]`, or `None` for one not
    /// lowered here.
    pub(super) fn once_native(
        &mut self,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let dty = self.place_type(dest)?;
        if method == "new" {
            let h = self.mrt_ptr_named("karac_runtime_once_new", &[])?;
            let d = self.place_ptr(dest)?;
            self.store(d, h.into())?;
            return Ok(Some(()));
        }
        let Some(recv) = args.first() else {
            return Ok(None);
        };
        let (cell, ct) = self.cell_arg(recv)?;
        let Some(t) = self
            .tys
            .tcx()
            .adt_of(ct)
            .and_then(|(_, a)| a.first().copied())
        else {
            return Ok(None);
        };
        let size = self.layout(t)?.size;
        let h = self.load_ptr(cell)?;
        match (method, &args[1..]) {
            // The value, if set, moved out into a `Vec`, the cell left
            // empty (`suspending_drop`'s glue, B-2026-11-17-127).
            ("drain_entries", []) => {
                let s = self.rt_int_named("karac_runtime_once_is_set", &[h.into()], 8)?;
                let n = self
                    .builder
                    .build_int_z_extend(s, self.llcx.i64_type(), "")
                    .map_err(e)?;
                let d = self.place_ptr(dest)?;
                self.vec_alloc(d, n, size)?;
                let set = self
                    .builder
                    .build_int_compare(IntPredicate::NE, n, self.i64(0), "")
                    .map_err(e)?;
                self.if_then(set, |cx| {
                    let buf = cx.load_ptr(d)?;
                    cx.rt_int_named(
                        "karac_runtime_once_take",
                        &[h.into(), buf.into(), cx.i64(size).into()],
                        8,
                    )?;
                    Ok(())
                })?;
            }
            ("is_set", []) => {
                let s = self.rt_int_named("karac_runtime_once_is_set", &[h.into()], 8)?;
                let s = self
                    .builder
                    .build_int_compare(IntPredicate::NE, s, s.get_type().const_zero(), "")
                    .map_err(e)?;
                self.store_bool(dest, s)?;
            }
            ("get", []) => {
                let p = self.mrt_ptr_named("karac_runtime_once_get", &[h.into()])?;
                let d = self.place_ptr(dest)?;
                let (some, none) = self.option_variants(dty)?;
                self.store_tag(d, dty, none)?;
                let set = self.builder.build_is_not_null(p, "").map_err(e)?;
                self.if_then(set, |cx| {
                    cx.store_tag(d, dty, some)?;
                    cx.store_found(d, dty, some, p, t)
                })?;
            }
            ("set", [v]) => {
                let vp = self.operand_ptr(v)?;
                let won = self.rt_int_named(
                    "karac_runtime_once_set",
                    &[h.into(), vp.into(), self.i64(size).into()],
                    8,
                )?;
                let won = self
                    .builder
                    .build_int_compare(IntPredicate::NE, won, won.get_type().const_zero(), "")
                    .map_err(e)?;
                let d = self.place_ptr(dest)?;
                let (ok, er) = (self.variant_of(dty, "Ok")?, self.variant_of(dty, "Err")?);
                self.store_tag(d, dty, ok)?;
                let off = self.field_offset(dty, Some(er), 0)?;
                let lost = self.builder.build_not(won, "").map_err(e)?;
                self.if_then(lost, |cx| {
                    cx.store_tag(d, dty, er)?;
                    cx.copy(cx.offset(d, off)?, vp, t)
                })?;
            }
            ("get_or_init", [f]) => {
                let p = self.mrt_ptr_named("karac_runtime_once_get", &[h.into()])?;
                let unset = self.builder.build_is_null(p, "").map_err(e)?;
                let c = self.callee_of(f)?;
                self.if_then(unset, |cx| {
                    let tmp = cx.temp(t, "once")?;
                    cx.call_callee(&c, tmp, &[])?;
                    cx.rt_int_named(
                        "karac_runtime_once_set",
                        &[h.into(), tmp.into(), cx.i64(size).into()],
                        8,
                    )?;
                    Ok(())
                })?;
                // The call disposes of a consumed closure; otherwise, or
                // when the cell was already set, the moved closure drops here.
                let f1 = std::slice::from_ref(f);
                if Self::consumes(&c) {
                    let set = self.builder.build_not(unset, "").map_err(e)?;
                    self.if_then(set, |cx| cx.drop_moved(f1))?;
                } else {
                    self.drop_moved(f1)?;
                }
                let p = self.mrt_ptr_named("karac_runtime_once_get", &[h.into()])?;
                let d = self.place_ptr(dest)?;
                self.store(d, p.into())?;
            }
            _ => return Ok(None),
        }
        Ok(Some(()))
    }

    /// The `fs` functions through `karac_mir_fs`, as the interpreter's
    /// `fs_method`: `exists`' bool, or `Ok` of nothing, the text, its lines
    /// or a directory's names, `copy`'s count or `metadata`'s `Metadata`;
    /// `Err` of the failure's `IoError`.
    pub(super) fn fs_native(
        &mut self,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let op = match method {
            "write" => 0,
            "read_to_string" => 1,
            "read_lines" => 2,
            "exists" => 3,
            "metadata" => 4,
            "read_dir" => 5,
            "create_dir" => 6,
            "create_dir_all" => 7,
            "remove_file" => 8,
            "remove_dir" => 9,
            "remove_dir_all" => 10,
            "rename" => 11,
            "copy" => 12,
            "read_bytes" => 13,
            "write_bytes" => 14,
            "symlink" => 15,
            "read_link" => 16,
            "symlink_metadata" => 17,
            "set_permissions" => 18,
            "set_modified" => 19,
            _ => return Ok(None),
        };
        let dty = self.place_type(dest)?;
        let (pp, pn) = self.str_parts(&args[0])?;
        let value = self.entry_slot(48, "fs.value")?;
        let (tp, tn) = match args.get(1) {
            // `write_bytes`' content is a `Slice[u8]` (B-2026-10-15-28).
            Some(t) if op == 14 => self.view_of(t)?,
            // The mode or the time goes in through `value[0]`
            // (B-2026-10-15-59).
            Some(t) if op == 18 || op == 19 => {
                let n = self.operand_ptr(t)?;
                let n = self.load_i64(n)?;
                self.store(value, n.into())?;
                (self.ptr_ty().const_null(), self.i64(0))
            }
            Some(t) => self.str_parts(t)?,
            None => (self.ptr_ty().const_null(), self.i64(0)),
        };
        let out = self.temp(
            self.tys
                .intern(TyKind::Intrinsic(crate::mir::ty::IntrinsicTy::String)),
            "fs",
        )?;
        let i32t = self.llcx.i32_type();
        let code = self.rt_int(
            "fs",
            &[
                i32t.const_int(op, false).into(),
                pp.into(),
                pn.into(),
                tp.into(),
                tn.into(),
                out.into(),
                value.into(),
            ],
            32,
        )?;
        self.drop_moved(args)?;
        let d = self.place_ptr(dest)?;
        if op == 3 {
            let b = self
                .builder
                .build_int_truncate(code, self.llcx.i8_type(), "")
                .map_err(e)?;
            self.store(d, b.into())?;
            return Ok(Some(()));
        }
        let (ok, er) = (self.variant_of(dty, "Ok")?, self.variant_of(dty, "Err")?);
        let okt = self
            .tys
            .field_ty(dty, Some(ok), 0)
            .ok_or("Result.Ok has no payload")?;
        let et = self
            .tys
            .field_ty(dty, Some(er), 0)
            .ok_or("Result.Err has no payload")?;
        let ok_off = self.field_offset(dty, Some(ok), 0)?;
        let ep = self.offset(d, self.field_offset(dty, Some(er), 0)?)?;
        let done = self
            .builder
            .build_int_compare(IntPredicate::SLT, code, i32t.const_zero(), "")
            .map_err(e)?;
        self.store_tag(d, dty, er)?;
        self.if_then(done, |cx| {
            cx.store_tag(d, dty, ok)?;
            let at = cx.offset(d, ok_off)?;
            match op {
                1 | 2 | 5 | 13 | 16 => cx.copy(at, out, okt)?,
                12 => {
                    let n = cx.load_i64(value)?;
                    cx.store(at, n.into())?;
                }
                4 | 17 => cx.store_metadata(at, okt, value)?,
                _ => {}
            }
            Ok(())
        })?;
        for (k, name) in super::io::IO_ERRORS.iter().enumerate() {
            let v = self.variant_of(et, name)?;
            let is = self
                .builder
                .build_int_compare(IntPredicate::EQ, code, i32t.const_int(k as u64, false), "")
                .map_err(e)?;
            let other = *name == "Other";
            let off = if other {
                self.field_offset(et, Some(v), 0)?
            } else {
                0
            };
            let st = out;
            self.if_then(is, |cx| {
                cx.store_tag(ep, et, v)?;
                if other {
                    let s = cx
                        .tys
                        .intern(TyKind::Intrinsic(crate::mir::ty::IntrinsicTy::String));
                    cx.copy(cx.offset(ep, off)?, st, s)?;
                }
                Ok(())
            })?;
        }
        Ok(Some(()))
    }

    /// `Metadata { len, is_file, is_dir, modified_ms, is_symlink, mode }`
    /// at `at`, of type `okt`, from the six words at `value`: `fs.metadata`'s
    /// and `File.metadata`'s (B-2026-11-27-99).
    pub(super) fn store_metadata(
        &mut self,
        at: PointerValue<'ctx>,
        okt: Ty,
        value: PointerValue<'ctx>,
    ) -> R<()> {
        for i in 0..6u32 {
            let w = self.offset(value, 8 * i as u64)?;
            let w = self.load_i64(w)?;
            let f = self.offset(at, self.field_offset(okt, None, i)?)?;
            let v: inkwell::values::BasicValueEnum = if matches!(i, 1 | 2 | 4) {
                self.builder
                    .build_int_truncate(w, self.llcx.i8_type(), "")
                    .map_err(e)?
                    .into()
            } else {
                w.into()
            };
            self.store(f, v)?;
        }
        Ok(())
    }

    /// The place an operand of a (possibly borrowed) value points at, and
    /// the value's type.
    pub(super) fn behind_refs(&mut self, a: &Operand) -> R<(PointerValue<'ctx>, Ty)> {
        let mut t = self.operand_type(a)?;
        let mut p = self.operand_ptr(a)?;
        while let TyKind::Ref(i) | TyKind::MutRef(i) = self.tys.kind(t) {
            p = self.load_ptr(p)?;
            t = i;
        }
        Ok((p, t))
    }

    /// `Arena[T]`: a handle to a `RawArena` (`runtime/src/mir.rs`), its
    /// items in a vector, and `ArenaRef` / `ArenaCheckpoint` values of the
    /// arena's id and an index, as the interpreter's `arena_method`.
    pub(super) fn arena_native(
        &mut self,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let dty = self.place_type(dest)?;
        if method == "new" {
            let h = self.mrt_ptr("arena_new", &[])?;
            let d = self.place_ptr(dest)?;
            self.store(d, h.into())?;
            return Ok(Some(()));
        }
        let Some(recv) = args.first() else {
            return Ok(None);
        };
        let (ap, at) = self.behind_refs(recv)?;
        let Some(el) = self
            .tys
            .tcx()
            .adt_of(at)
            .and_then(|(_, a)| a.first().copied())
        else {
            return Ok(None);
        };
        let size = self.layout(el)?.size;
        let h = self.load_ptr(ap)?;
        let len = self.load_i64(self.offset(h, 8)?)?;
        let id = self.load_i64(self.offset(h, 24)?)?;
        // The arena id and index of a handle or checkpoint argument.
        let pair = |cx: &mut Self, a: &Operand| -> R<(IntValue<'ctx>, IntValue<'ctx>)> {
            let (p, t) = cx.behind_refs(a)?;
            let o = cx.load_i64(cx.offset(p, cx.field_offset(t, None, 0)?)?)?;
            let i = cx.load_i64(cx.offset(p, cx.field_offset(t, None, 1)?)?)?;
            Ok((o, i))
        };
        let owned_in = |cx: &mut Self, o: IntValue<'ctx>, i: IntValue<'ctx>| -> R<IntValue<'ctx>> {
            let b = &cx.builder;
            let mine = b
                .build_int_compare(IntPredicate::EQ, o, id, "")
                .map_err(e)?;
            let inb = b
                .build_int_compare(IntPredicate::ULT, i, len, "")
                .map_err(e)?;
            b.build_and(mine, inb, "").map_err(e)
        };
        let store_pair = |cx: &mut Self, a: IntValue<'ctx>, b: IntValue<'ctx>| -> R<()> {
            let d = cx.place_ptr(dest)?;
            cx.store(cx.offset(d, cx.field_offset(dty, None, 0)?)?, a.into())?;
            cx.store(cx.offset(d, cx.field_offset(dty, None, 1)?)?, b.into())
        };
        match (method, &args[1..]) {
            ("len", []) => {
                let d = self.place_ptr(dest)?;
                let it = self.llvm_ty(dty)?.into_int_type();
                let n = self
                    .builder
                    .build_int_truncate_or_bit_cast(len, it, "")
                    .map_err(e)?;
                self.store(d, n.into())?;
            }
            ("push", [v]) => {
                let x = self.operand_ptr(v)?;
                self.rt("vec_push", &[h.into(), x.into(), self.i64(size).into()])?;
                store_pair(self, id, len)?;
            }
            ("get" | "get_mut", [r]) => {
                let (o, i) = pair(self, r)?;
                let ok = owned_in(self, o, i)?;
                self.abort_unless(ok, "index out of bounds")?;
                let buf = self.load_ptr(h)?;
                let at = self.elem_ptr(buf, i, size)?;
                let d = self.place_ptr(dest)?;
                self.store(d, at.into())?;
            }
            ("high_water_mark", []) => store_pair(self, id, len)?,
            ("rewind_to", [cp]) => {
                // A checkpoint of another arena is ignored; the items past
                // the mark drop, last pushed first.
                let (o, m) = pair(self, cp)?;
                let ok = owned_in(self, o, m)?;
                self.if_then(ok, |cx| {
                    cx.drop_back_to(h, m, len, el)?;
                    cx.store(cx.offset(h, 8)?, m.into())
                })?;
            }
            _ => return Ok(None),
        }
        Ok(Some(()))
    }

    /// `Interner`: a handle to the runtime's `MirInterner`; a `Symbol` is
    /// its string's id.
    pub(super) fn interner_native(
        &mut self,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let dty = self.place_type(dest)?;
        if method == "new" {
            let h = self.mrt_ptr("interner_new", &[])?;
            let d = self.place_ptr(dest)?;
            self.store(d, h.into())?;
            return Ok(Some(()));
        }
        let Some(recv) = args.first() else {
            return Ok(None);
        };
        let (ip, _) = self.behind_refs(recv)?;
        let h = self.load_ptr(ip)?;
        match (method, &args[1..]) {
            ("intern", [s]) => {
                let (p, n) = self.str_parts(s)?;
                let id = self.mrt_i64("interner_intern", &[h.into(), p.into(), n.into()])?;
                self.drop_moved(&args[1..])?;
                let d = self.place_ptr(dest)?;
                self.store(d, id.into())?;
            }
            ("resolve", [sym]) => {
                let (sp, _) = self.behind_refs(sym)?;
                let id = self.load_i64(sp)?;
                let s = self.mrt_ptr("interner_resolve", &[h.into(), id.into()])?;
                let d = self.place_ptr(dest)?;
                self.store(d, s.into())?;
            }
            ("len", []) => {
                let n = self.mrt_i64("interner_len", &[h.into()])?;
                let it = self.llvm_ty(dty)?.into_int_type();
                let n = self
                    .builder
                    .build_int_truncate_or_bit_cast(n, it, "")
                    .map_err(e)?;
                let d = self.place_ptr(dest)?;
                self.store(d, n.into())?;
            }
            _ => return Ok(None),
        }
        Ok(Some(()))
    }

    fn mrt_ptr_named(
        &self,
        name: &str,
        args: &[inkwell::values::BasicMetadataValueEnum<'ctx>],
    ) -> R<PointerValue<'ctx>> {
        let tys = self.arg_tys(args);
        let f = self.extern_fn(name, self.ptr_ty().fn_type(&tys, false));
        let v = self.builder.build_call(f, args, "").map_err(e)?;
        Ok(v.try_as_basic_value().unwrap_basic().into_pointer_value())
    }

    fn rt_int_named(
        &self,
        name: &str,
        args: &[inkwell::values::BasicMetadataValueEnum<'ctx>],
        bits: u32,
    ) -> R<IntValue<'ctx>> {
        let tys = self.arg_tys(args);
        let f = self.extern_fn(name, self.int_ty(bits).fn_type(&tys, false));
        let v = self.builder.build_call(f, args, "").map_err(e)?;
        Ok(v.try_as_basic_value().unwrap_basic().into_int_value())
    }
}

impl<'ctx> Cx<'ctx, '_> {
    /// The channels (`Channel`, its `Sender` and `Receiver` ends, and
    /// `BoundedChannel`), a handle on the runtime's queue
    /// (`karac_mir_chan_*`), with the interpreter's `channel_method`
    /// semantics; `None` for a method not lowered.
    pub(super) fn chan_native(
        &mut self,
        base: &str,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let dty = self.place_type(dest)?;
        let elem_of = |me: &Self, t: Ty| -> R<Ty> {
            me.tys
                .tcx()
                .adt_of(t)
                .and_then(|(_, a)| a.first().copied())
                .ok_or_else(|| format!("`{}` needs its element type", me.tys.display(t)))
        };
        match (base, method, args) {
            ("Channel", "new" | "bounded", _) => {
                let cap = match args {
                    [] => self.i64(0),
                    [n] => self.int_arg(n)?,
                    _ => return Ok(None),
                };
                let end = self.tys.field_ty(dty, None, 0).ok_or("a channel pair")?;
                let el = elem_of(self, end)?;
                let h = self.chan_new(el, cap, false)?;
                let d = self.place_ptr(dest)?;
                for f in 0..2 {
                    let q = self.offset(d, self.field_offset(dty, None, f)?)?;
                    self.store(q, h.into())?;
                }
            }
            ("BoundedChannel", "new", [n, _]) => {
                let n = self.int_arg(n)?;
                let el = elem_of(self, dty)?;
                let h = self.chan_new(el, n, true)?;
                let d = self.place_ptr(dest)?;
                self.store(d, h.into())?;
                self.drop_moved(&args[1..])?;
            }
            (_, "drop", [recv]) => {
                let h = self.chan_handle(recv)?;
                let i8t = self.llcx.i8_type();
                for s in [1, 0] {
                    self.rt("chan_end", &[h.into(), i8t.const_int(s, false).into()])?;
                }
            }
            // At the channel's last end, what is still queued moved out
            // into a `Vec`, oldest first; at any other end, nothing. The end
            // itself goes by its plain drop after (`suspending_drop`'s glue,
            // B-2026-11-17-127).
            (_, "drain_entries", [recv]) => {
                let h = self.chan_handle(recv)?;
                let (_, t) = self.cell_arg(recv)?;
                let el = elem_of(self, t)?;
                let size = self.layout(el)?.size;
                let kind = match base {
                    "Sender" => 1,
                    "Receiver" => 0,
                    _ => 2,
                };
                let kind = self.llcx.i8_type().const_int(kind, false);
                let n = self.rt_int("chan_last_len", &[h.into(), kind.into()], 64)?;
                let d = self.place_ptr(dest)?;
                self.vec_alloc(d, n, size)?;
                let any = self
                    .builder
                    .build_int_compare(IntPredicate::NE, n, self.i64(0), "")
                    .map_err(e)?;
                self.if_then(any, |cx| {
                    let buf = cx.load_ptr(d)?;
                    cx.rt("chan_drain_into", &[h.into(), buf.into()])
                })?;
            }
            ("Sender" | "Receiver", "clone", [recv]) => {
                let h = self.chan_handle(recv)?;
                let s = self
                    .llcx
                    .i8_type()
                    .const_int(u64::from(base == "Sender"), false);
                let h = self.mrt_ptr("chan_clone", &[h.into(), s.into()])?;
                let d = self.place_ptr(dest)?;
                self.store(d, h.into())?;
            }
            (_, "send" | "try_send", [recv, v]) => {
                let h = self.chan_handle(recv)?;
                let (_, t) = self.cell_arg(recv)?;
                let el = elem_of(self, t)?;
                let vp = self.operand_ptr(v)?;
                let r = self.rt_int("chan_send", &[h.into(), vp.into()], 32)?;
                // A `send` typed `Result` (the MIR pipeline's, as the spec
                // has it; B-2026-10-15-11) hands the value back as
                // `try_send` does.
                let method = if base != "BoundedChannel" && self.adt_named(dty, "Result") {
                    "try_send"
                } else {
                    method
                };
                // 3: an armed send found the channel full after all and
                // did nothing; its readiness loop asks `__ready` again,
                // the value still in place (B-2026-10-31-34).
                let after = self.unless_not_ready(r, 3)?;
                self.chan_send_result(base, method, dty, dest, r, vp, el)?;
                self.builder.build_unconditional_branch(after).map_err(e)?;
                self.builder.position_at_end(after);
            }
            // Whether every sender is gone, for a `select`'s receive arm.
            ("Receiver", "__closed", [recv]) => {
                let h = self.chan_handle(recv)?;
                let closed = self.rt_flag("chan_closed", &[h.into()])?;
                self.store_bool(dest, closed)?;
            }
            (_, "recv" | "recv_blocking" | "try_recv", [recv]) => {
                let h = self.chan_handle(recv)?;
                let d = self.place_ptr(dest)?;
                // A `recv` typed `Option` is `None` once the channel is
                // closed and drained (B-2026-10-15-11).
                // 2: an armed recv found the channel empty after all, a
                // sender left, and did nothing; its readiness loop asks
                // `__ready` again, `dest` untouched (B-2026-10-31-34).
                if base == "BoundedChannel" || method == "try_recv" || self.adt_named(dty, "Option")
                {
                    let (some, none) = self.option_variants(dty)?;
                    let q = self.offset(d, self.field_offset(dty, Some(some), 0)?)?;
                    let code = self.rt_u8("chan_recv", &[h.into(), q.into()])?;
                    let after = self.unless_not_ready(code, 2)?;
                    let got = self
                        .builder
                        .build_int_compare(IntPredicate::NE, code, code.get_type().const_zero(), "")
                        .map_err(e)?;
                    let i32t = self.llcx.i32_type();
                    let k = self
                        .builder
                        .build_select(
                            got,
                            i32t.const_int(u64::from(some), false),
                            i32t.const_int(u64::from(none), false),
                            "",
                        )
                        .map_err(e)?
                        .into_int_value();
                    self.store_tag_dyn(d, dty, k)?;
                    self.builder.build_unconditional_branch(after).map_err(e)?;
                    self.builder.position_at_end(after);
                } else {
                    let code = self.rt_u8("chan_recv", &[h.into(), d.into()])?;
                    let after = self.unless_not_ready(code, 2)?;
                    let got = self
                        .builder
                        .build_int_compare(IntPredicate::NE, code, code.get_type().const_zero(), "")
                        .map_err(e)?;
                    self.abort_unless(got, "explicit panic")?;
                    self.builder.build_unconditional_branch(after).map_err(e)?;
                    self.builder.position_at_end(after);
                }
            }
            _ => return Ok(None),
        }
        Ok(Some(()))
    }

    /// Branches past what follows when the runtime's answer `r` is `code`,
    /// a call that found its channel not ready and did nothing: the block
    /// to continue at once the answer is handled. The builder is left at
    /// the handling.
    fn unless_not_ready(&mut self, r: IntValue<'ctx>, code: u64) -> R<BasicBlock<'ctx>> {
        let f = self.cur_fn()?;
        let (go, after) = (
            self.llcx.append_basic_block(f, "chan.go"),
            self.llcx.append_basic_block(f, "chan.again"),
        );
        let again = self
            .builder
            .build_int_compare(IntPredicate::EQ, r, r.get_type().const_int(code, false), "")
            .map_err(e)?;
        self.builder
            .build_conditional_branch(again, after, go)
            .map_err(e)?;
        self.builder.position_at_end(go);
        Ok(after)
    }

    /// Whether `t` is an instance of the library type `name`.
    fn adt_named(&self, t: Ty, name: &str) -> bool {
        self.tys
            .tcx()
            .adt_of(t)
            .is_some_and(|(a, _)| a.name == name)
    }

    /// A new runtime channel of `el` values holding at most `cap`.
    fn chan_new(&mut self, el: Ty, cap: IntValue<'ctx>, bounded: bool) -> R<PointerValue<'ctx>> {
        let size = self.i64(self.layout(el)?.size);
        let glue = if self.tys.needs_drop(el) {
            self.glue_fn(el).as_global_value().as_pointer_value()
        } else {
            self.ptr_ty().const_null()
        };
        let cap = self
            .builder
            .build_int_cast_sign_flag(cap, self.llcx.i64_type(), true, "")
            .map_err(e)?;
        let b = self.llcx.i8_type().const_int(u64::from(bounded), false);
        self.mrt_ptr(
            "chan_new",
            &[size.into(), cap.into(), b.into(), glue.into()],
        )
    }

    /// The runtime channel a channel end or `BoundedChannel` operand holds
    /// (its first word), through references.
    pub(super) fn chan_handle(&mut self, a: &Operand) -> R<PointerValue<'ctx>> {
        let (cell, _) = self.cell_arg(a)?;
        self.load_ptr(cell)
    }

    /// What a send returns, given the runtime's answer `r` (0 queued, 1
    /// full, 2 closed): `try_send`'s `Result` carrying the value back, a
    /// `BoundedChannel`'s `Result` dropping it when full, or a `Sender`'s
    /// panic when closed.
    #[allow(clippy::too_many_arguments)]
    fn chan_send_result(
        &mut self,
        base: &str,
        method: &str,
        dty: Ty,
        dest: &Place,
        r: IntValue<'ctx>,
        vp: PointerValue<'ctx>,
        el: Ty,
    ) -> R<()> {
        let f = self.cur_fn()?;
        let i32t = self.llcx.i32_type();
        if method == "try_send" || base == "BoundedChannel" {
            let d = self.place_ptr(dest)?;
            let okv = self.variant_of(dty, "Ok")?;
            let errv = self.variant_of(dty, "Err")?;
            let et = self
                .tys
                .field_ty(dty, Some(errv), 0)
                .ok_or("an `Err` without a payload")?;
            let q = self.offset(d, self.field_offset(dty, Some(errv), 0)?)?;
            let (ok_b, full_b, closed_b, done) = (
                self.llcx.append_basic_block(f, "send.ok"),
                self.llcx.append_basic_block(f, "send.full"),
                self.llcx.append_basic_block(f, "send.closed"),
                self.llcx.append_basic_block(f, "send"),
            );
            self.builder
                .build_switch(
                    r,
                    ok_b,
                    &[
                        (i32t.const_int(1, false), full_b),
                        (i32t.const_int(2, false), closed_b),
                    ],
                )
                .map_err(e)?;
            self.builder.position_at_end(ok_b);
            self.store_tag(d, dty, okv)?;
            self.builder.build_unconditional_branch(done).map_err(e)?;
            for (b, name) in [(full_b, "Full"), (closed_b, "Closed")] {
                self.builder.position_at_end(b);
                if base == "BoundedChannel" && name == "Closed" {
                    // Never answered: a `BoundedChannel` has no ends.
                    self.builder.build_unreachable().map_err(e)?;
                    continue;
                }
                let ev = self.variant_of(et, name)?;
                if method == "try_send" {
                    let at = self.offset(q, self.field_offset(et, Some(ev), 0)?)?;
                    self.copy(at, vp, el)?;
                } else if self.tys.needs_drop(el) {
                    self.call_glue(vp, el)?;
                }
                self.store_tag(q, et, ev)?;
                self.store_tag(d, dty, errv)?;
                self.builder.build_unconditional_branch(done).map_err(e)?;
            }
            self.builder.position_at_end(done);
            return Ok(());
        }
        let closed = self
            .builder
            .build_int_compare(IntPredicate::EQ, r, i32t.const_int(2, false), "")
            .map_err(e)?;
        let (bad, good) = (
            self.llcx.append_basic_block(f, "send.closed"),
            self.llcx.append_basic_block(f, "send"),
        );
        self.builder
            .build_conditional_branch(closed, bad, good)
            .map_err(e)?;
        self.builder.position_at_end(bad);
        if self.tys.needs_drop(el) {
            self.call_glue(vp, el)?;
        }
        self.abort_with("explicit panic")?;
        self.builder.position_at_end(good);
        Ok(())
    }
}

impl<'ctx> Cx<'ctx, '_> {
    /// `TaskGroup` and `TaskHandle`, as the interpreter's `task_method`.
    /// A handle points at a malloc'd block holding its task's state and
    /// result (`task.rs`), which `join` moves out (leaving a handle lent to
    /// it null) and the handle's glue drops otherwise. A plain `spawn` runs
    /// the closure at once; under the coroutine transform a spawn is
    /// `spawn_frame`, which queues the closure as a task. `None` for a
    /// method not lowered.
    pub(super) fn task_native(
        &mut self,
        base: &str,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let dty = self.place_type(dest)?;
        match (base, method, args) {
            // The runtime counts a group's running tasks against its
            // `limit`, which a spawn waits on under the executor
            // (B-2026-10-15-30); a plain spawn runs its task to completion,
            // so none waits on it there.
            // An isolating group (core-semantics §11.12) is the one group
            // it holds, which the runtime marks as taking its tasks' panics.
            ("TaskGroup", "new" | "isolating", [] | [_]) => {
                let limit = match args {
                    [l] => self.int_arg(l)?,
                    _ => self.i64(i64::MAX as u64),
                };
                let p = self.ptr_ty();
                let i64t = self.llcx.i64_type();
                // A `par` block's group carries its place and branch count,
                // for `Runtime.list_par_blocks` (design.md § Debugger
                // contract, B-2026-11-05-34).
                let par = match self.par_sites.get(&self.cur_block) {
                    Some(site) if method == "new" => Some((
                        site.span,
                        site.workers,
                        site.branches
                            .iter()
                            .flatten()
                            .filter_map(|&t| self.body_of_def(t).ok())
                            .map(|b| self.body_start(b))
                            .filter(|&s| self.in_user_source(s) && s.line > 0)
                            .map(Self::site_text)
                            .collect::<Vec<_>>()
                            .join("\n"),
                    )),
                    _ => None,
                };
                let g = match par {
                    Some((span, workers, branches)) => {
                        let (at, n) = self.meta_site(span)?;
                        let (bat, bn) = self.str_const(&branches)?;
                        let i32t = self.llcx.i32_type();
                        let f = self.extern_fn(
                            "karac_mir_group_new_at",
                            p.fn_type(
                                &[
                                    i64t.into(),
                                    p.into(),
                                    i64t.into(),
                                    i32t.into(),
                                    p.into(),
                                    i64t.into(),
                                ],
                                false,
                            ),
                        );
                        let w = i32t.const_int(u64::from(workers), false);
                        self.builder.build_call(
                            f,
                            &[
                                limit.into(),
                                at.into(),
                                n.into(),
                                w.into(),
                                bat.into(),
                                bn.into(),
                            ],
                            "group",
                        )
                    }
                    None => {
                        let f = self.extern_fn(
                            &format!("karac_mir_group_{method}"),
                            p.fn_type(&[i64t.into()], false),
                        );
                        self.builder.build_call(f, &[limit.into()], "group")
                    }
                }
                .map_err(e)?
                .try_as_basic_value()
                .unwrap_basic();
                let mut d = self.place_ptr(dest)?;
                if method == "isolating" {
                    d = self.offset(d, self.field_offset(dty, None, 0)?)?;
                }
                self.store(d, g)?;
            }
            // `end` waits in its readiness loop; the drop frees the group.
            ("TaskGroup", "drop" | "end", _) => {}
            // Core-semantics §11.9 and §11.10: the executor tears the
            // group's tasks down, now or once the clock reads `at`.
            ("TaskGroup", "cancel", [g]) => {
                let g = self.group_handle(g)?;
                self.rt("group_cancel", &[g.into()])?;
            }
            // Auto-par's group (B-2026-10-27-22): its tasks log as their
            // spawner, released in spawn order at its drop.
            ("TaskGroup", "__hidden", [g]) => {
                let g = self.group_handle(g)?;
                self.rt("group_hide", &[g.into()])?;
            }
            ("TaskGroup", "__deadline_at", [g, at]) => {
                let at = self.int_arg(at)?;
                let gp = self.group_handle(g)?;
                self.rt("group_deadline", &[gp.into(), at.into()])?;
                let d = self.place_ptr(dest)?;
                self.store(d, gp.into())?;
            }
            ("TaskGroup", "spawn", [_, f]) => {
                let held = self
                    .tys
                    .tcx()
                    .adt_of(dty)
                    .and_then(|(_, a)| a.first().copied())
                    .ok_or("a TaskHandle without its result type")?;
                let c = self.callee_of(f)?;
                let off = self.task_result_offset(held)?;
                let size = off + self.layout(held)?.size;
                let malloc = self.libc_fn("malloc");
                let block = self
                    .builder
                    .build_call(malloc, &[self.i64(size).into()], "task")
                    .map_err(e)?
                    .try_as_basic_value()
                    .unwrap_basic()
                    .into_pointer_value();
                self.store(block, self.i64(super::task::DONE).into())?;
                let at = self.offset(block, off)?;
                let rt = self.callee_ret(&c)?;
                if rt != held && self.widens(rt, held) {
                    let t = self.temp(rt, "task.ret")?;
                    self.call_callee(&c, t, &[])?;
                    self.widen_into(at, t, rt, held)?;
                } else {
                    self.call_callee(&c, at, &[])?;
                }
                if !Self::consumes(&c) {
                    self.drop_moved(&args[1..])?;
                }
                let d = self.place_ptr(dest)?;
                self.store(d, block.into())?;
            }
            // Under the executor, the coroutine transform's spawns.
            ("TaskGroup", "spawn_frame", _) => self.spawn_frame(args, dest)?,
            // A cancelled task has no value to join (core-semantics §11.9).
            ("TaskHandle", "join", [h]) => {
                let (cell, _) = self.cell_arg(h)?;
                let block = self.load_ptr(cell)?;
                let state = self.load_count(block, true)?;
                let ok = self
                    .builder
                    .build_int_compare(
                        IntPredicate::NE,
                        state,
                        self.i64(super::task::CANCELLED),
                        "",
                    )
                    .map_err(e)?;
                self.abort_unless(ok, "joined a cancelled task")?;
                let d = self.place_ptr(dest)?;
                let at = self.offset(block, self.task_result_offset(dty)?)?;
                self.copy(d, at, dty)?;
                self.free(block)?;
                self.store(cell, self.ptr_ty().const_null().into())?;
            }
            // `Ok` of what `join` gives, or `Err(TaskFailed.Cancelled)`.
            ("TaskHandle", "try_join", [h]) => {
                let (cell, _) = self.cell_arg(h)?;
                let block = self.load_ptr(cell)?;
                let state = self.load_count(block, true)?;
                let cancelled = self
                    .builder
                    .build_int_compare(
                        IntPredicate::EQ,
                        state,
                        self.i64(super::task::CANCELLED),
                        "",
                    )
                    .map_err(e)?;
                let d = self.place_ptr(dest)?;
                let held = self
                    .tys
                    .field_ty(dty, Some(self.variant_of(dty, "Ok")?), 0)
                    .ok_or("a try_join without its Ok type")?;
                let failed = self
                    .tys
                    .field_ty(dty, Some(self.variant_of(dty, "Err")?), 0)
                    .ok_or("a try_join without its Err type")?;
                let f = self.cur_fn()?;
                let (yes, no, end) = (
                    self.llcx.append_basic_block(f, "joined.cancelled"),
                    self.llcx.append_basic_block(f, "joined"),
                    self.llcx.append_basic_block(f, "try_joined"),
                );
                self.builder
                    .build_conditional_branch(cancelled, yes, no)
                    .map_err(e)?;
                self.builder.position_at_end(yes);
                let errv = self.variant_of(dty, "Err")?;
                self.store_tag(d, dty, errv)?;
                let fp = self.offset(d, self.field_offset(dty, Some(errv), 0)?)?;
                let cv = self.variant_of(failed, "Cancelled")?;
                self.store_tag(fp, failed, cv)?;
                self.builder.build_unconditional_branch(end).map_err(e)?;
                self.builder.position_at_end(no);
                let okv = self.variant_of(dty, "Ok")?;
                self.store_tag(d, dty, okv)?;
                let vp = self.offset(d, self.field_offset(dty, Some(okv), 0)?)?;
                let at = self.offset(block, self.task_result_offset(held)?)?;
                self.copy(vp, at, held)?;
                self.builder.build_unconditional_branch(end).map_err(e)?;
                self.builder.position_at_end(end);
                self.free(block)?;
                self.store(cell, self.ptr_ty().const_null().into())?;
            }
            _ => return Ok(None),
        }
        Ok(Some(()))
    }
}
