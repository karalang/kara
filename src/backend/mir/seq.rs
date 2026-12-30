//! The text and sequence natives: `String` methods over the runtime's
//! `karac_mir_str_*`, and the methods of a view (a slice, an array or a
//! `Vec` seen as one) and of a `Vec` itself. Their reference semantics
//! are the interpreter's `string_method`, `view_method` and
//! `vec_more_method` (`src/mir/interp.rs`).

use inkwell::attributes::{Attribute, AttributeLoc};
use inkwell::values::{BasicMetadataValueEnum, FunctionValue, IntValue, PointerValue};
use inkwell::IntPredicate;

use super::callable::Shim;
use super::key::KeyOp;
use super::{Cx, R};
use crate::mir::ty::{IntTy, IntrinsicTy};
use crate::mir::{Operand, Place, Ty, TyKind};

/// The longest haystack whose `contains` of a needle of 2 to 16 bytes is
/// scanned inline; a longer one calls the runtime (B-2026-10-29-32).
const STR_CONTAINS_INLINE_HAY: u64 = 64;

fn e<T: ToString>(x: T) -> String {
    x.to_string()
}

impl<'ctx> Cx<'ctx, '_> {
    /// `karac_mir_<name>(args)` returning an integer of `bits` bits.
    pub(super) fn rt_int(
        &self,
        name: &str,
        args: &[BasicMetadataValueEnum<'ctx>],
        bits: u32,
    ) -> R<IntValue<'ctx>> {
        let tys = self.arg_tys(args);
        let f = self.extern_fn(
            &format!("karac_mir_{name}"),
            self.int_ty(bits).fn_type(&tys, false),
        );
        let v = self.builder.build_call(f, args, "").map_err(e)?;
        Ok(v.try_as_basic_value().unwrap_basic().into_int_value())
    }

    /// [`Self::rt_int`] for a runtime function that only reads memory its
    /// arguments point at (`memory(argmem: read)`, `nounwind`,
    /// `willreturn`): a loop around it keeps what it loaded and stored
    /// elsewhere in registers, such as a `chars()` walk's text and cursor.
    pub(super) fn rt_int_reads_args(
        &self,
        name: &str,
        args: &[BasicMetadataValueEnum<'ctx>],
        bits: u32,
    ) -> R<IntValue<'ctx>> {
        let tys = self.arg_tys(args);
        let f = self.extern_fn(
            &format!("karac_mir_{name}"),
            self.int_ty(bits).fn_type(&tys, false),
        );
        let v = self.builder.build_call(f, args, "").map_err(e)?;
        // `memory`: two bits a location, argmem lowest; 0b01 is read.
        for (name, val) in [("memory", 0b00_00_01), ("nounwind", 0), ("willreturn", 0)] {
            v.add_attribute(
                AttributeLoc::Function,
                self.llcx
                    .create_enum_attribute(Attribute::get_named_enum_kind_id(name), val),
            );
        }
        Ok(v.try_as_basic_value().unwrap_basic().into_int_value())
    }

    /// Appends the `et` at `x` to the `Vec` at `v`: in line while there
    /// is room (a typed copy and a length bump), through the runtime only
    /// to grow.
    pub(super) fn vec_push(
        &mut self,
        v: PointerValue<'ctx>,
        x: PointerValue<'ctx>,
        et: Ty,
    ) -> R<()> {
        self.vec_push_within(v, x, et, None)
    }

    /// [`Self::vec_push`] inside a fill `mir::presize` reserved `room`
    /// elements for (`Vec.__push_within`): below `room` the buffer has
    /// space by construction, so the capacity is not consulted, and LLVM,
    /// which can count the fill against `room`, drops the growth path.
    pub(super) fn vec_push_within(
        &mut self,
        v: PointerValue<'ctx>,
        x: PointerValue<'ctx>,
        et: Ty,
        room: Option<(IntValue<'ctx>, bool)>,
    ) -> R<()> {
        let size = self.layout(et)?.size;
        if size == 0 {
            return self.rt("vec_push", &[v.into(), x.into(), self.i64(0).into()]);
        }
        let lenp = self.offset(v, 8)?;
        let len = self.load_i64(lenp)?;
        let cap = self.load_i64(self.offset(v, 16)?)?;
        let mut full = self
            .builder
            .build_int_compare(IntPredicate::UGE, len, cap, "full")
            .map_err(e)?;
        if let Some((room, _)) = room {
            let within = self
                .builder
                .build_int_compare(IntPredicate::SLT, len, room, "within")
                .map_err(e)?;
            let outside = self.builder.build_not(within, "").map_err(e)?;
            full = self.builder.build_and(outside, full, "full").map_err(e)?;
        }
        self.if_then(full, |cx| cx.grow_by_one(v, len, cap, size))?;
        let buf = self.load_ptr(v)?;
        let at = self.elem_ptr(buf, len, size)?;
        self.copy(at, x, et)?;
        // `len < cap` here, and a capacity's bytes fit an `isize`, so the
        // bump cannot wrap. In a fill copy whose room is its exact length,
        // saying so (`nsw`) lets LLVM compare the fill's lengths against
        // that reach, signed, and drop the growth path (B-2026-11-09-26).
        // Elsewhere it only moved registers around: kata 459's search
        // spilled a base, and a reserved fill indexed later lost LLVM's
        // proof of its length.
        let len = if matches!(room, Some((_, true))) {
            self.builder.build_int_nsw_add(len, self.i64(1), "")
        } else {
            self.builder.build_int_add(len, self.i64(1), "")
        }
        .map_err(e)?;
        self.store(lenp, len.into())
    }

    /// A push into room the caller has shown is there: no capacity test
    /// and no growth path, only the store and the length bump, which
    /// cannot wrap since `len < cap` (B-2026-11-09-47).
    pub(super) fn vec_push_reserved(
        &mut self,
        v: PointerValue<'ctx>,
        x: PointerValue<'ctx>,
        et: Ty,
    ) -> R<()> {
        let size = self.layout(et)?.size;
        if size == 0 {
            return self.rt("vec_push", &[v.into(), x.into(), self.i64(0).into()]);
        }
        let lenp = self.offset(v, 8)?;
        let len = self.load_i64(lenp)?;
        let buf = self.load_ptr(v)?;
        let at = self.elem_ptr(buf, len, size)?;
        self.copy(at, x, et)?;
        let len = self
            .builder
            .build_int_nsw_add(len, self.i64(1), "")
            .map_err(e)?;
        self.store(lenp, len.into())
    }

    /// Appends the `n` bytes at `s` to the `String` at `v` in line: the
    /// bytes are copied straight in while they fit, and only a full
    /// buffer (or a borrowed literal, whose capacity is 0) goes to the
    /// runtime's reservation. Through `karac_mir_string_push_str` every
    /// append cost a call and a `memcpy` call, most of a string built a
    /// letter at a time (kata 763, B-2026-11-09-9); in line, a slice whose
    /// length LLVM can work out is copied as that many bytes.
    pub(super) fn string_append(
        &mut self,
        v: PointerValue<'ctx>,
        s: PointerValue<'ctx>,
        n: IntValue<'ctx>,
    ) -> R<()> {
        let lenp = self.offset(v, 8)?;
        let len = self.load_i64(lenp)?;
        let cap = self.load_i64(self.offset(v, 16)?)?;
        let need = self.builder.build_int_add(len, n, "need").map_err(e)?;
        let short = self
            .builder
            .build_int_compare(IntPredicate::ULT, cap, need, "short")
            .map_err(e)?;
        self.if_then(short, |cx| {
            let ptr = cx.load_ptr(v)?;
            let grow = cx.shim_fn(Shim::StrReserve);
            let words = cx
                .builder
                .build_call(
                    grow,
                    &[ptr.into(), len.into(), cap.into(), n.into()],
                    "grown",
                )
                .map_err(e)?
                .try_as_basic_value()
                .unwrap_basic()
                .into_struct_value();
            let buf = cx.builder.build_extract_value(words, 0, "").map_err(e)?;
            let cap = cx.builder.build_extract_value(words, 1, "").map_err(e)?;
            cx.store(v, buf)?;
            cx.store(cx.offset(v, 16)?, cap)
        })?;
        let buf = self.load_ptr(v)?;
        let at = self.elem_ptr(buf, len, 1)?;
        self.builder.build_memcpy(at, 1, s, 1, n).map_err(e)?;
        self.store(lenp, need.into())
    }

    /// `s.repeat(n)` (`n` below 0 taken as 0) appended to the `String` at
    /// `v`, with no `String` of its own between them (`mir::lower`'s
    /// `push_str` of a `repeat`, B-2026-11-12-15): one reservation, then a
    /// `memset` of a one-byte `s`, else a copy of `s` doubled in place.
    /// A length past `i64::MAX` panics with `repeat`'s capacity overflow.
    pub(super) fn string_push_repeat(
        &mut self,
        v: PointerValue<'ctx>,
        s: PointerValue<'ctx>,
        sn: IntValue<'ctx>,
        n: IntValue<'ctx>,
    ) -> R<()> {
        let i64t = self.llcx.i64_type();
        let neg = self
            .builder
            .build_int_compare(IntPredicate::SLT, n, self.i64(0), "")
            .map_err(e)?;
        let n = self
            .builder
            .build_select(neg, self.i64(0), n, "")
            .map_err(e)?
            .into_int_value();
        let (total, over) = self.with_overflow("mul", false, sn, n)?;
        let huge = self
            .builder
            .build_int_compare(IntPredicate::SLT, total, self.i64(0), "")
            .map_err(e)?;
        let bad = self.builder.build_or(over, huge, "").map_err(e)?;
        let f = self.cur_fn()?;
        let fail = self.llcx.append_basic_block(f, "repeat.overflow");
        let ok = self.llcx.append_basic_block(f, "repeat.ok");
        self.builder
            .build_conditional_branch(bad, fail, ok)
            .map_err(e)?;
        self.builder.position_at_end(fail);
        self.abort_with("capacity overflow")?;
        self.builder.position_at_end(ok);
        let any = self
            .builder
            .build_int_compare(IntPredicate::NE, total, self.i64(0), "")
            .map_err(e)?;
        self.if_then(any, |cx| {
            let lenp = cx.offset(v, 8)?;
            let len = cx.load_i64(lenp)?;
            let cap = cx.load_i64(cx.offset(v, 16)?)?;
            let need = cx.builder.build_int_add(len, total, "need").map_err(e)?;
            let short = cx
                .builder
                .build_int_compare(IntPredicate::ULT, cap, need, "short")
                .map_err(e)?;
            cx.if_then(short, |cx| {
                let ptr = cx.load_ptr(v)?;
                let grow = cx.shim_fn(Shim::StrReserve);
                let words = cx
                    .builder
                    .build_call(
                        grow,
                        &[ptr.into(), len.into(), cap.into(), total.into()],
                        "grown",
                    )
                    .map_err(e)?
                    .try_as_basic_value()
                    .unwrap_basic()
                    .into_struct_value();
                let buf = cx.builder.build_extract_value(words, 0, "").map_err(e)?;
                let cap = cx.builder.build_extract_value(words, 1, "").map_err(e)?;
                cx.store(v, buf)?;
                cx.store(cx.offset(v, 16)?, cap)
            })?;
            let buf = cx.load_ptr(v)?;
            let at = cx.elem_ptr(buf, len, 1)?;
            let one = cx
                .builder
                .build_int_compare(IntPredicate::EQ, sn, cx.i64(1), "")
                .map_err(e)?;
            let f = cx.cur_fn()?;
            let fill = cx.llcx.append_basic_block(f, "repeat.fill");
            let copy = cx.llcx.append_basic_block(f, "repeat.copy");
            let head = cx.llcx.append_basic_block(f, "repeat.head");
            let body = cx.llcx.append_basic_block(f, "repeat.double");
            let done = cx.llcx.append_basic_block(f, "repeat.done");
            cx.builder
                .build_conditional_branch(one, fill, copy)
                .map_err(e)?;
            cx.builder.position_at_end(fill);
            let i8t = cx.llcx.i8_type();
            let byte = cx
                .builder
                .build_load(i8t, s, "")
                .map_err(e)?
                .into_int_value();
            cx.builder.build_memset(at, 1, byte, total).map_err(e)?;
            cx.builder.build_unconditional_branch(done).map_err(e)?;
            // Each round copies what is written so far after itself, so
            // `total` bytes take about log2(n) copies.
            cx.builder.position_at_end(copy);
            cx.builder.build_memcpy(at, 1, s, 1, sn).map_err(e)?;
            cx.builder.build_unconditional_branch(head).map_err(e)?;
            cx.builder.position_at_end(head);
            let filled = cx.builder.build_phi(i64t, "filled").map_err(e)?;
            let fv = filled.as_basic_value().into_int_value();
            let more = cx
                .builder
                .build_int_compare(IntPredicate::ULT, fv, total, "")
                .map_err(e)?;
            cx.builder
                .build_conditional_branch(more, body, done)
                .map_err(e)?;
            cx.builder.position_at_end(body);
            let left = cx.builder.build_int_sub(total, fv, "").map_err(e)?;
            let lt = cx
                .builder
                .build_int_compare(IntPredicate::ULT, fv, left, "")
                .map_err(e)?;
            let c = cx
                .builder
                .build_select(lt, fv, left, "")
                .map_err(e)?
                .into_int_value();
            let to = cx.elem_ptr(at, fv, 1)?;
            cx.builder.build_memcpy(to, 1, at, 1, c).map_err(e)?;
            let next = cx.builder.build_int_add(fv, c, "").map_err(e)?;
            cx.builder.build_unconditional_branch(head).map_err(e)?;
            filled.add_incoming(&[(&sn, copy), (&next, body)]);
            cx.builder.position_at_end(done);
            cx.store(lenp, need.into())
        })
    }

    /// Grow the `Vec` or `String` at `v` (holding `len` of `cap`) by one
    /// `size`-byte element: [`Self::reserve_via_copy`] with the header
    /// already loaded.
    ///
    /// The growth itself is a call of the `size`'s [`Shim::GrowByOne`],
    /// which takes and returns the header's words, so the runtime still
    /// never sees `v`. In line, its three paths cost each push site some
    /// 150 of LLVM's inline budget, and a function holding a push missed
    /// being inlined into its caller; there a `mut ref` struct's fields
    /// stayed in memory through the caller's loop (kata 225,
    /// B-2026-11-02-2).
    pub(super) fn grow_by_one(
        &mut self,
        v: PointerValue<'ctx>,
        len: IntValue<'ctx>,
        cap: IntValue<'ctx>,
        size: u64,
    ) -> R<()> {
        let ptr = self.load_ptr(v)?;
        if size == 0 {
            return self.reserve_header(v, ptr, len, cap, self.i64(1), self.i64(size));
        }
        let grow = self.shim_fn(Shim::GrowByOne { size });
        let words = self
            .builder
            .build_call(grow, &[ptr.into(), len.into(), cap.into()], "grown")
            .map_err(e)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_struct_value();
        let buf = self.builder.build_extract_value(words, 0, "").map_err(e)?;
        let cap = self.builder.build_extract_value(words, 1, "").map_err(e)?;
        self.store(v, buf)?;
        self.store(self.offset(v, 16)?, cap)
    }

    /// The body of [`Shim::StrReserve`]: the header `{buf, len, cap}`
    /// with room made for `more` bytes through the runtime's reserve, its
    /// new buffer and capacity returned.
    pub(super) fn build_str_reserve(&mut self, f: FunctionValue<'ctx>) -> R<()> {
        let word = |i: u32| f.get_nth_param(i).ok_or("str_reserve is missing a word");
        let ptr = word(0)?.into_pointer_value();
        let len = word(1)?.into_int_value();
        let cap = word(2)?.into_int_value();
        let more = word(3)?.into_int_value();
        let v = self.entry_slot(24, "hdr")?;
        self.store(v, ptr.into())?;
        self.store(self.offset(v, 8)?, len.into())?;
        self.store(self.offset(v, 16)?, cap.into())?;
        self.reserve_header(v, ptr, len, cap, more, self.i64(1))?;
        let buf = self.load_ptr(v)?;
        let cap = self.load_i64(self.offset(v, 16)?)?;
        let ty = f
            .get_type()
            .get_return_type()
            .ok_or("str_reserve returns nothing")?;
        let mut out = ty.into_struct_type().get_undef();
        out = self
            .builder
            .build_insert_value(out, buf, 0, "")
            .map_err(e)?
            .into_struct_value();
        out = self
            .builder
            .build_insert_value(out, cap, 1, "")
            .map_err(e)?
            .into_struct_value();
        self.builder.build_return(Some(&out)).map_err(e)?;
        Ok(())
    }

    /// The body of [`Shim::GrowByOne`]: the header `{buf, len, cap}` in a
    /// slot of the shim's own, grown by one `size`-byte element, its new
    /// buffer and capacity returned.
    pub(super) fn build_grow_by_one(&mut self, f: FunctionValue<'ctx>, size: u64) -> R<()> {
        let word = |i: u32| f.get_nth_param(i).ok_or("grow1 is missing a word");
        let ptr = word(0)?.into_pointer_value();
        let len = word(1)?.into_int_value();
        let cap = word(2)?.into_int_value();
        let v = self.entry_slot(24, "hdr")?;
        self.store(v, ptr.into())?;
        self.store(self.offset(v, 8)?, len.into())?;
        self.store(self.offset(v, 16)?, cap.into())?;
        self.grow_in_line(v, ptr, len, cap, size)?;
        let buf = self.load_ptr(v)?;
        let cap = self.load_i64(self.offset(v, 16)?)?;
        let ty = f
            .get_type()
            .get_return_type()
            .ok_or("grow1 returns nothing")?;
        let mut out = ty.into_struct_type().get_undef();
        out = self
            .builder
            .build_insert_value(out, buf, 0, "")
            .map_err(e)?
            .into_struct_value();
        out = self
            .builder
            .build_insert_value(out, cap, 1, "")
            .map_err(e)?
            .into_struct_value();
        self.builder.build_return(Some(&out)).map_err(e)?;
        Ok(())
    }

    /// [`Self::grow_by_one`]'s growth paths, emitted where the builder is.
    fn grow_in_line(
        &mut self,
        v: PointerValue<'ctx>,
        ptr: PointerValue<'ctx>,
        len: IntValue<'ctx>,
        cap: IntValue<'ctx>,
        size: u64,
    ) -> R<()> {
        // A full buffer doubles, and an empty Vec takes its first block,
        // straight through `karac_realloc_or_panic`; only a borrowed
        // literal (no capacity, some length) goes to `karac_mir_vec_reserve`.
        // That wrapper's checks cost some 40 instructions a growth, most of
        // a short Vec's build (kata 679, B-2026-10-15-56). `cap * size` is
        // at most `KARAC_MAX_ALLOC_BYTES`, so doubling it cannot wrap, and
        // `karac_realloc_or_panic` panics past that ceiling as the wrapper
        // did.
        let f = self.cur_fn()?;
        let (zero, double, first, literal, done) = (
            self.llcx.append_basic_block(f, "grow.zero"),
            self.llcx.append_basic_block(f, "grow.double"),
            self.llcx.append_basic_block(f, "grow.first"),
            self.llcx.append_basic_block(f, "grow.literal"),
            self.llcx.append_basic_block(f, "grow.done"),
        );
        let none = self.is_zero(cap)?;
        self.builder
            .build_conditional_branch(none, zero, double)
            .map_err(e)?;
        self.builder.position_at_end(zero);
        let empty = self.is_zero(len)?;
        self.builder
            .build_conditional_branch(empty, first, literal)
            .map_err(e)?;
        let realloc = self.extern_fn(
            "karac_realloc_or_panic",
            self.ptr_ty()
                .fn_type(&[self.ptr_ty().into(), self.llcx.i64_type().into()], false),
        );
        let grow_to = |cx: &mut Self, from: PointerValue<'ctx>, n: IntValue<'ctx>| -> R<()> {
            let bytes = cx
                .builder
                .build_int_nuw_mul(n, cx.i64(size), "")
                .map_err(e)?;
            let p = cx
                .builder
                .build_call(realloc, &[from.into(), bytes.into()], "buf")
                .map_err(e)?
                .try_as_basic_value()
                .unwrap_basic();
            cx.store(v, p)?;
            cx.store(cx.offset(v, 16)?, n.into())?;
            cx.builder.build_unconditional_branch(done).map_err(e)?;
            Ok(())
        };
        self.builder.position_at_end(double);
        let twice = self
            .builder
            .build_int_nuw_mul(cap, self.i64(2), "")
            .map_err(e)?;
        grow_to(self, ptr, twice)?;
        self.builder.position_at_end(first);
        let null = self.ptr_ty().const_null();
        let n = self.i64(min_first_cap(size));
        grow_to(self, null, n)?;
        self.builder.position_at_end(literal);
        self.reserve_header(v, ptr, len, cap, self.i64(1), self.i64(size))?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(done);
        Ok(())
    }

    /// `karac_mir_vec_reserve` on a copy of the header at `v`, with the
    /// pointer and capacity stored back. The runtime never sees `v`
    /// itself, so a local's header stays in registers and LLVM keeps
    /// what it knows of its length across the call.
    pub(super) fn reserve_via_copy(
        &mut self,
        v: PointerValue<'ctx>,
        more: IntValue<'ctx>,
        size: IntValue<'ctx>,
    ) -> R<()> {
        let ptr = self.load_ptr(v)?;
        let len = self.load_i64(self.offset(v, 8)?)?;
        let cap = self.load_i64(self.offset(v, 16)?)?;
        self.reserve_header(v, ptr, len, cap, more, size)
    }

    /// [`Self::reserve_via_copy`] for the fallible twins, through
    /// `karac_mir_vec_try_reserve`: -1 when the room was made, -2 when the
    /// capacity cannot be represented, or the byte count the allocator
    /// refused; the vector is unchanged unless it is -1.
    pub(super) fn try_reserve_header(
        &mut self,
        v: PointerValue<'ctx>,
        more: IntValue<'ctx>,
        size: IntValue<'ctx>,
    ) -> R<IntValue<'ctx>> {
        let tmp = self.entry_slot(24, "grow")?;
        self.store(tmp, self.load_ptr(v)?.into())?;
        self.store(
            self.offset(tmp, 8)?,
            self.load_i64(self.offset(v, 8)?)?.into(),
        )?;
        self.store(
            self.offset(tmp, 16)?,
            self.load_i64(self.offset(v, 16)?)?.into(),
        )?;
        let code = self.rt_int(
            "vec_try_reserve",
            &[tmp.into(), more.into(), size.into()],
            64,
        )?;
        self.store(v, self.load_ptr(tmp)?.into())?;
        let cap = self.load_i64(self.offset(tmp, 16)?)?;
        self.store(self.offset(v, 16)?, cap.into())?;
        Ok(code)
    }

    /// `String.try_reserve(n)` / `try_reserve_exact(n)`: room for `n` more
    /// bytes, or the `AllocError`; a non-positive `n` changes nothing.
    pub(super) fn string_try_reserve(&mut self, args: &[Operand], dest: &Place) -> R<()> {
        let [recv, k] = args else {
            return Err("String.try_reserve takes one count".into());
        };
        let k = self.int_arg(k)?;
        let pos = self
            .builder
            .build_int_compare(IntPredicate::SGT, k, self.i64(0), "")
            .map_err(e)?;
        let v = self.ref_arg(recv)?;
        let code = self.entry_slot(8, "try.code")?;
        self.store(code, self.i64(u64::MAX).into())?;
        self.if_then(pos, |cx| {
            let c = cx.try_reserve_header(v, k, cx.i64(1))?;
            cx.store(code, c.into())
        })?;
        let code = self.load_i64(code)?;
        self.store_alloc_result(dest, code)
    }

    /// Writes the `Result[_, AllocError]` a fallible twin returns at
    /// `dest`, from the code [`Self::try_reserve_header`] and
    /// `karac_mir_vec_try_alloc` return: -1 is `Ok` (its payload, if any,
    /// already written), -2 `Err(CapacityOverflow)`, and any other value
    /// `Err(OutOfMemory { requested_bytes })` of that many bytes.
    pub(super) fn store_alloc_result(&mut self, dest: &Place, code: IntValue<'ctx>) -> R<()> {
        let dty = self.place_type(dest)?;
        let d = self.place_ptr(dest)?;
        let ok = self.variant_of(dty, "Ok")?;
        let er = self.variant_of(dty, "Err")?;
        let aty = self
            .tys
            .tcx()
            .field_ty(dty, Some(er), 0)
            .ok_or("Result.Err has no payload")?;
        self.store_tag(d, dty, ok)?;
        let failed = self
            .builder
            .build_int_compare(IntPredicate::NE, code, self.i64(u64::MAX), "")
            .map_err(e)?;
        self.if_then(failed, |cx| {
            cx.store_tag(d, dty, er)?;
            let a = cx.offset(d, cx.field_offset(dty, Some(er), 0)?)?;
            let oom = cx.variant_of(aty, "OutOfMemory")?;
            cx.store_tag(a, aty, oom)?;
            let bytes = cx.offset(a, cx.field_offset(aty, Some(oom), 0)?)?;
            cx.store(bytes, code.into())?;
            let over = cx
                .builder
                .build_int_compare(IntPredicate::EQ, code, cx.i64(u64::MAX - 1), "")
                .map_err(e)?;
            cx.if_then(over, |cx| cx.store_variant(a, aty, "CapacityOverflow"))
        })
    }

    fn reserve_header(
        &mut self,
        v: PointerValue<'ctx>,
        ptr: PointerValue<'ctx>,
        len: IntValue<'ctx>,
        cap: IntValue<'ctx>,
        more: IntValue<'ctx>,
        size: IntValue<'ctx>,
    ) -> R<()> {
        let tmp = self.entry_slot(24, "grow")?;
        self.store(tmp, ptr.into())?;
        self.store(self.offset(tmp, 8)?, len.into())?;
        self.store(self.offset(tmp, 16)?, cap.into())?;
        if self.contain_block().is_some() {
            // In a task of an isolating group the failure is the task's
            // panic, not the process's: the fallible twin leaves the vector
            // as it was, and the call leaves by its cancel exit
            // (core-semantics §11.12, B-2026-11-17-86).
            let code = self.rt_int(
                "vec_try_reserve",
                &[tmp.into(), more.into(), size.into()],
                64,
            )?;
            self.store(v, self.load_ptr(tmp)?.into())?;
            let cap = self.load_i64(self.offset(tmp, 16)?)?;
            self.store(self.offset(v, 16)?, cap.into())?;
            return self.alloc_code_or_panic(code);
        }
        self.rt("vec_reserve", &[tmp.into(), more.into(), size.into()])?;
        self.store(v, self.load_ptr(tmp)?.into())?;
        let cap = self.load_i64(self.offset(tmp, 16)?)?;
        self.store(self.offset(v, 16)?, cap.into())
    }

    /// A fallible twin's `code` (-1 made, -2 a capacity no buffer holds,
    /// else the byte count the allocator refused) as the panicking form's
    /// outcome: "capacity overflow" or "out of memory" unless it is -1.
    pub(super) fn alloc_code_or_panic(&mut self, code: IntValue<'ctx>) -> R<()> {
        let f = self.cur_fn()?;
        let (failed, over, oom, made) = (
            self.llcx.append_basic_block(f, "alloc.failed"),
            self.llcx.append_basic_block(f, "alloc.over"),
            self.llcx.append_basic_block(f, "alloc.oom"),
            self.llcx.append_basic_block(f, "alloc.made"),
        );
        let b = &self.builder;
        let ok = b
            .build_int_compare(IntPredicate::EQ, code, self.i64(u64::MAX), "")
            .map_err(e)?;
        b.build_conditional_branch(ok, made, failed).map_err(e)?;
        b.position_at_end(failed);
        let is_over = b
            .build_int_compare(IntPredicate::EQ, code, self.i64(u64::MAX - 1), "")
            .map_err(e)?;
        b.build_conditional_branch(is_over, over, oom).map_err(e)?;
        self.builder.position_at_end(over);
        self.abort_with("capacity overflow")?;
        self.builder.position_at_end(oom);
        self.abort_with("out of memory")?;
        self.builder.position_at_end(made);
        Ok(())
    }

    /// The char starting at byte `i` of the text `p[..n]`, as an `i32`:
    /// an ASCII byte in line, anything else through the runtime, which
    /// answers -1 when there is none, and that aborts. Each path checks and
    /// narrows its own value and the two meet in one `i32` phi, so a test
    /// of the char that follows (`len_utf8`'s `c < 0x80`, in
    /// `StrChars.next`) is a test of that phi, and JumpThreading answers it
    /// on the ASCII edge; through a slot of the runtime's `i64`, narrowed
    /// after the join, it ran again on every char (B-2026-11-08-6).
    fn char_at_byte(
        &mut self,
        p: PointerValue<'ctx>,
        n: IntValue<'ctx>,
        i: IntValue<'ctx>,
    ) -> R<IntValue<'ctx>> {
        let f = self.cur_fn()?;
        let (look, fast, slow, done) = (
            self.llcx.append_basic_block(f, "ch.look"),
            self.llcx.append_basic_block(f, "ch.ascii"),
            self.llcx.append_basic_block(f, "ch.slow"),
            self.llcx.append_basic_block(f, "ch.done"),
        );
        let i32t = self.llcx.i32_type();
        // Unsigned, so a negative index is out of range too.
        let inside = self
            .builder
            .build_int_compare(IntPredicate::ULT, i, n, "")
            .map_err(e)?;
        let br = self
            .builder
            .build_conditional_branch(inside, look, slow)
            .map_err(e)?;
        self.likely_first(br)?;
        self.builder.position_at_end(look);
        let bp = self.elem_ptr(p, i, 1)?;
        let b = self
            .builder
            .build_load(self.llcx.i8_type(), bp, "")
            .map_err(e)?
            .into_int_value();
        let ascii = self
            .builder
            .build_int_compare(
                IntPredicate::ULT,
                b,
                self.llcx.i8_type().const_int(0x80, false),
                "",
            )
            .map_err(e)?;
        let br = self
            .builder
            .build_conditional_branch(ascii, fast, slow)
            .map_err(e)?;
        self.likely_first(br)?;
        self.builder.position_at_end(fast);
        let a = self.builder.build_int_z_extend(b, i32t, "").map_err(e)?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(slow);
        let c = self.rt_int_reads_args("char_at_byte", &[p.into(), n.into(), i.into()], 64)?;
        let ok = self.non_negative(c)?;
        self.abort_unless(ok, "explicit panic")?;
        let c = self.builder.build_int_truncate(c, i32t, "").map_err(e)?;
        let slow_end = self
            .builder
            .get_insert_block()
            .ok_or("the builder is not in a block")?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(done);
        let phi = self.builder.build_phi(i32t, "ch").map_err(e)?;
        phi.add_incoming(&[(&a, fast), (&c, slow_end)]);
        Ok(phi.as_basic_value().into_int_value())
    }

    /// The char ending at byte `i` of the text `p[..n]` (its last byte is
    /// `i - 1`), or -1 when there is none: an ASCII byte in line, anything
    /// else through the runtime. `StrChars.next_back`'s step.
    pub(super) fn char_before_byte(
        &mut self,
        p: PointerValue<'ctx>,
        n: IntValue<'ctx>,
        i: IntValue<'ctx>,
    ) -> R<IntValue<'ctx>> {
        let f = self.cur_fn()?;
        let slot = self.entry_slot(8, "chb")?;
        let (look, fast, slow, done) = (
            self.llcx.append_basic_block(f, "chb.look"),
            self.llcx.append_basic_block(f, "chb.ascii"),
            self.llcx.append_basic_block(f, "chb.slow"),
            self.llcx.append_basic_block(f, "chb.done"),
        );
        // `i - 1 < n`, unsigned, so `i <= 0` and `i > n` are both out.
        let last = self
            .builder
            .build_int_sub(i, self.llcx.i64_type().const_int(1, false), "")
            .map_err(e)?;
        let inside = self
            .builder
            .build_int_compare(IntPredicate::ULT, last, n, "")
            .map_err(e)?;
        let br = self
            .builder
            .build_conditional_branch(inside, look, slow)
            .map_err(e)?;
        self.likely_first(br)?;
        self.builder.position_at_end(look);
        let bp = self.elem_ptr(p, last, 1)?;
        let b = self
            .builder
            .build_load(self.llcx.i8_type(), bp, "")
            .map_err(e)?
            .into_int_value();
        let ascii = self
            .builder
            .build_int_compare(
                IntPredicate::ULT,
                b,
                self.llcx.i8_type().const_int(0x80, false),
                "",
            )
            .map_err(e)?;
        let br = self
            .builder
            .build_conditional_branch(ascii, fast, slow)
            .map_err(e)?;
        self.likely_first(br)?;
        self.builder.position_at_end(fast);
        let c = self
            .builder
            .build_int_z_extend(b, self.llcx.i64_type(), "")
            .map_err(e)?;
        self.store(slot, c.into())?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(slow);
        let c = self.rt_int_reads_args("char_before_byte", &[p.into(), n.into(), i.into()], 64)?;
        self.store(slot, c.into())?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(done);
        self.load_i64(slot)
    }

    /// The index of the variant named `name` of the enum `ty`.
    pub(super) fn variant_of(&self, ty: Ty, name: &str) -> R<u32> {
        let (adt, _) = self
            .tys
            .tcx()
            .adt_of(ty)
            .ok_or_else(|| format!("`{}` is not an enum", self.tys.display(ty)))?;
        adt.variants
            .iter()
            .position(|v| v.name == name)
            .map(|v| v as u32)
            .ok_or_else(|| format!("`{}` has no variant {name}", adt.name))
    }

    /// Writes the fieldless variant `name` of the enum `ty` at `p`.
    fn store_variant(&mut self, p: PointerValue<'ctx>, ty: Ty, name: &str) -> R<()> {
        let v = self.variant_of(ty, name)?;
        self.store_tag(p, ty, v)
    }

    /// Writes the `Ordering` for -1 / 0 / 1 at `p`, of type `ty`.
    pub(super) fn store_ordering(
        &mut self,
        p: PointerValue<'ctx>,
        ty: Ty,
        o: IntValue<'ctx>,
    ) -> R<()> {
        let f = self.cur_fn()?;
        let done = self.llcx.append_basic_block(f, "ordered");
        let mut arms = Vec::new();
        for (k, name) in [(-1i64, "Less"), (0, "Equal"), (1, "Greater")] {
            let bb = self.llcx.append_basic_block(f, name);
            arms.push((o.get_type().const_int(k as u64, true), bb, name));
        }
        let cases: Vec<_> = arms.iter().map(|(k, bb, _)| (*k, *bb)).collect();
        self.builder.build_switch(o, done, &cases).map_err(e)?;
        for (_, bb, name) in arms {
            self.builder.position_at_end(bb);
            self.store_variant(p, ty, name)?;
            self.builder.build_unconditional_branch(done).map_err(e)?;
        }
        self.builder.position_at_end(done);
        Ok(())
    }

    /// `if code != 0 { abort(msg) }`.
    fn abort_on(&mut self, code: IntValue<'ctx>, msg: &str) -> R<()> {
        let ok = self.is_zero(code)?;
        self.abort_unless(ok, msg)
    }

    /// Whether `n` bytes at `a` and at `b` are equal, through `memcmp`,
    /// which LLVM folds to loads for a constant `n`.
    pub(super) fn mem_eq(
        &mut self,
        a: PointerValue<'ctx>,
        b: PointerValue<'ctx>,
        n: IntValue<'ctx>,
    ) -> R<IntValue<'ctx>> {
        let c = self.memcmp(a, b, n)?;
        self.is_zero(c)
    }

    fn memcmp(
        &mut self,
        a: PointerValue<'ctx>,
        b: PointerValue<'ctx>,
        n: IntValue<'ctx>,
    ) -> R<IntValue<'ctx>> {
        let f = self.libc_fn("memcmp");
        let v = self
            .builder
            .build_call(f, &[a.into(), b.into(), n.into()], "cmp")
            .map_err(e)?;
        Ok(v.try_as_basic_value().unwrap_basic().into_int_value())
    }

    /// `a == b` on two strings into the `bool` at `d`: equal lengths, then
    /// `memcmp`, as legacy does (B-2026-10-15-55).
    pub(super) fn str_eq(
        &mut self,
        d: PointerValue<'ctx>,
        (ap, an): (PointerValue<'ctx>, IntValue<'ctx>),
        (bp, bn): (PointerValue<'ctx>, IntValue<'ctx>),
    ) -> R<()> {
        let i8t = self.llcx.i8_type();
        self.store(d, i8t.const_zero().into())?;
        let same = self
            .builder
            .build_int_compare(IntPredicate::EQ, an, bn, "")
            .map_err(e)?;
        self.if_then(same, |cx| {
            let r = cx.mem_eq(ap, bp, an)?;
            let r = cx.builder.build_int_z_extend(r, i8t, "").map_err(e)?;
            cx.store(d, r.into())
        })
    }

    /// A test of the string `a` against `b` into the `bool` at `d`: 0
    /// `contains`, 1 `starts_with`, 2 `ends_with`, 3 `a < b`. The last
    /// three are a length test and a `memcmp`; `contains` with a needle
    /// of at most 16 bytes scans with `memchr` for its first byte and
    /// compares the rest, and a longer one goes to the runtime's two-way
    /// search (B-2026-10-15-55, B-2026-10-19-26: Rust's `str::contains`
    /// cost a call and a searcher set-up per test, 4.6x legacy on kata 796).
    fn str_test(
        &mut self,
        op: u64,
        d: PointerValue<'ctx>,
        (ap, an): (PointerValue<'ctx>, IntValue<'ctx>),
        (bp, bn): (PointerValue<'ctx>, IntValue<'ctx>),
    ) -> R<()> {
        let i8t = self.llcx.i8_type();
        let bool_of = |cx: &mut Self, r: IntValue<'ctx>| -> R<()> {
            let r = cx.builder.build_int_z_extend(r, i8t, "").map_err(e)?;
            cx.store(d, r.into())
        };
        let ule = |cx: &mut Self, x: IntValue<'ctx>, y: IntValue<'ctx>| {
            cx.builder
                .build_int_compare(IntPredicate::ULE, x, y, "")
                .map_err(e)
        };
        match op {
            1 | 2 => {
                self.store(d, i8t.const_zero().into())?;
                let fits = ule(self, bn, an)?;
                self.if_then(fits, |cx| {
                    let at = if op == 1 {
                        ap
                    } else {
                        let off = cx.builder.build_int_sub(an, bn, "").map_err(e)?;
                        cx.elem_ptr(ap, off, 1)?
                    };
                    let r = cx.mem_eq(at, bp, bn)?;
                    bool_of(cx, r)
                })
            }
            3 => {
                let shorter = self
                    .builder
                    .build_int_compare(IntPredicate::ULT, an, bn, "")
                    .map_err(e)?;
                let m = self
                    .builder
                    .build_select(shorter, an, bn, "")
                    .map_err(e)?
                    .into_int_value();
                let c = self.memcmp(ap, bp, m)?;
                let zero = c.get_type().const_zero();
                let below = self
                    .builder
                    .build_int_compare(IntPredicate::SLT, c, zero, "")
                    .map_err(e)?;
                let tie = self.is_zero(c)?;
                let tie = self.builder.build_and(tie, shorter, "").map_err(e)?;
                let r = self.builder.build_or(below, tie, "").map_err(e)?;
                bool_of(self, r)
            }
            // Rust's `str::eq_ignore_ascii_case`, in the runtime.
            4 => {
                let op = self.llcx.i32_type().const_int(4, false);
                let r = self.rt_int(
                    "str_test",
                    &[op.into(), ap.into(), an.into(), bp.into(), bn.into()],
                    8,
                )?;
                self.store(d, r.into())
            }
            _ => self.str_contains(d, (ap, an), (bp, bn)),
        }
    }

    fn str_contains(
        &mut self,
        d: PointerValue<'ctx>,
        (ap, an): (PointerValue<'ctx>, IntValue<'ctx>),
        (bp, bn): (PointerValue<'ctx>, IntValue<'ctx>),
    ) -> R<()> {
        let i8t = self.llcx.i8_type();
        let f = self.cur_fn()?;
        let block = |n: &str| self.llcx.append_basic_block(f, n);
        let (long, short, fits, pick, pre, head, check, next, yes, done) = (
            block("contains.long"),
            block("contains.short"),
            block("contains.fits"),
            block("contains.pick"),
            block("contains.pre"),
            block("contains.head"),
            block("contains.check"),
            block("contains.next"),
            block("contains.yes"),
            block("contains.done"),
        );
        self.store(d, i8t.const_zero().into())?;
        let is_long = self
            .builder
            .build_int_compare(IntPredicate::UGT, bn, self.i64(16), "")
            .map_err(e)?;
        self.builder
            .build_conditional_branch(is_long, long, short)
            .map_err(e)?;
        self.builder.position_at_end(long);
        let op = self.llcx.i32_type().const_zero();
        let r = self.rt_int(
            "str_test",
            &[op.into(), ap.into(), an.into(), bp.into(), bn.into()],
            8,
        )?;
        self.store(d, r.into())?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        // An empty needle is in every string.
        self.builder.position_at_end(short);
        let empty = self.is_zero(bn)?;
        self.builder
            .build_conditional_branch(empty, yes, fits)
            .map_err(e)?;
        self.builder.position_at_end(fits);
        let ok = self
            .builder
            .build_int_compare(IntPredicate::ULE, bn, an, "")
            .map_err(e)?;
        self.builder
            .build_conditional_branch(ok, pick, done)
            .map_err(e)?;
        // A needle of two bytes or more in a long haystack goes to the
        // runtime's shift-table search: here each place the first byte
        // occurs costs a `memchr` and a `memcmp`, two calls per two bytes
        // of a binary string (B-2026-10-29-32). A short haystack stays
        // inline, where a call would cost more than the scan.
        self.builder.position_at_end(pick);
        let multi = self
            .builder
            .build_int_compare(IntPredicate::UGT, bn, self.i64(1), "")
            .map_err(e)?;
        let far = self
            .builder
            .build_int_compare(IntPredicate::UGT, an, self.i64(STR_CONTAINS_INLINE_HAY), "")
            .map_err(e)?;
        let to_rt = self.builder.build_and(multi, far, "").map_err(e)?;
        let inline = block("contains.inline");
        self.builder
            .build_conditional_branch(to_rt, long, inline)
            .map_err(e)?;
        // One byte in a haystack of at most 16, as `"aeiou".contains(
        // c.to_string())` asks, is a scan in line: a constant haystack
        // unrolls to its compares, where `memchr` cost a call per test and
        // the rest's `memcmp` another (B-2026-11-16-9, kata 2063).
        self.builder.position_at_end(inline);
        let one = self
            .builder
            .build_int_compare(IntPredicate::EQ, bn, self.i64(1), "")
            .map_err(e)?;
        let small = self
            .builder
            .build_int_compare(IntPredicate::ULE, an, self.i64(16), "")
            .map_err(e)?;
        let scan_it = self.builder.build_and(one, small, "").map_err(e)?;
        let (scan, scan_head, scan_body) = (
            block("contains.scan"),
            block("contains.scan.head"),
            block("contains.scan.body"),
        );
        self.builder
            .build_conditional_branch(scan_it, scan, pre)
            .map_err(e)?;
        self.builder.position_at_end(scan);
        let byte = self
            .builder
            .build_load(i8t, bp, "byte")
            .map_err(e)?
            .into_int_value();
        self.builder
            .build_unconditional_branch(scan_head)
            .map_err(e)?;
        self.builder.position_at_end(scan_head);
        let i64t = self.llcx.i64_type();
        let i = self.builder.build_phi(i64t, "i").map_err(e)?;
        i.add_incoming(&[(&self.i64(0), scan)]);
        let iv = i.as_basic_value().into_int_value();
        let more = self
            .builder
            .build_int_compare(IntPredicate::ULT, iv, an, "")
            .map_err(e)?;
        self.builder
            .build_conditional_branch(more, scan_body, done)
            .map_err(e)?;
        self.builder.position_at_end(scan_body);
        // SAFETY of the read: i < an.
        let at = unsafe { self.builder.build_in_bounds_gep(i8t, ap, &[iv], "") }.map_err(e)?;
        let b = self
            .builder
            .build_load(i8t, at, "")
            .map_err(e)?
            .into_int_value();
        let hit = self
            .builder
            .build_int_compare(IntPredicate::EQ, b, byte, "")
            .map_err(e)?;
        let next_i = self.builder.build_int_add(iv, self.i64(1), "").map_err(e)?;
        i.add_incoming(&[(&next_i, scan_body)]);
        self.builder
            .build_conditional_branch(hit, yes, scan_head)
            .map_err(e)?;
        // `end` is one past the last place the needle can start.
        self.builder.position_at_end(pre);
        let starts = self.builder.build_int_sub(an, bn, "").map_err(e)?;
        let starts = self
            .builder
            .build_int_add(starts, self.i64(1), "")
            .map_err(e)?;
        let end = self.elem_ptr(ap, starts, 1)?;
        let first = self
            .builder
            .build_load(i8t, bp, "first")
            .map_err(e)?
            .into_int_value();
        let first = self
            .builder
            .build_int_z_extend(first, self.llcx.i32_type(), "")
            .map_err(e)?;
        let rest_b = self.elem_ptr(bp, self.i64(1), 1)?;
        let rest_n = self.builder.build_int_sub(bn, self.i64(1), "").map_err(e)?;
        self.builder.build_unconditional_branch(head).map_err(e)?;
        self.builder.position_at_end(head);
        let i64t = self.llcx.i64_type();
        let p = self.builder.build_phi(self.ptr_ty(), "at").map_err(e)?;
        p.add_incoming(&[(&ap, pre)]);
        let at = p.as_basic_value().into_pointer_value();
        let hi = self.builder.build_ptr_to_int(end, i64t, "").map_err(e)?;
        let lo = self.builder.build_ptr_to_int(at, i64t, "").map_err(e)?;
        let left = self.builder.build_int_sub(hi, lo, "").map_err(e)?;
        let memchr = self.libc_fn("memchr");
        let q = self
            .builder
            .build_call(memchr, &[at.into(), first.into(), left.into()], "hit")
            .map_err(e)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_pointer_value();
        let none = self.builder.build_is_null(q, "").map_err(e)?;
        self.builder
            .build_conditional_branch(none, done, check)
            .map_err(e)?;
        self.builder.position_at_end(check);
        let after = self.elem_ptr(q, self.i64(1), 1)?;
        let same = self.mem_eq(after, rest_b, rest_n)?;
        self.builder
            .build_conditional_branch(same, yes, next)
            .map_err(e)?;
        self.builder.position_at_end(next);
        p.add_incoming(&[(&after, next)]);
        self.builder.build_unconditional_branch(head).map_err(e)?;
        self.builder.position_at_end(yes);
        self.store(d, i8t.const_int(1, false).into())?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(done);
        Ok(())
    }

    /// The natives of `String`, or `None` for one that is not lowered here.
    pub(super) fn string_native(
        &mut self,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let dty = self.place_type(dest)?;
        let test = match method {
            "contains" => Some(0),
            "starts_with" => Some(1),
            "ends_with" => Some(2),
            "lt" => Some(3),
            "eq_ignore_ascii_case" => Some(4),
            _ => None,
        };
        let map = match method {
            "trim" => Some(0),
            "to_uppercase" => Some(1),
            "to_lowercase" => Some(2),
            "trim_start" => Some(3),
            "trim_end" => Some(4),
            "sorted" => Some(5),
            // Rust's `str::to_ascii_{upper,lower}case` (B-2026-11-26-63).
            "to_ascii_uppercase" => Some(6),
            "to_ascii_lowercase" => Some(7),
            "capitalize" => Some(8),
            _ => None,
        };
        match (method, args) {
            (_, [a, b]) if test.is_some() => {
                if !self.is_text(b)? {
                    return Ok(None);
                }
                let (ap, an) = self.str_parts(a)?;
                let (bp, bn) = self.str_parts(b)?;
                let d = self.place_ptr(dest)?;
                self.str_test(test.unwrap_or(0), d, (ap, an), (bp, bn))?;
            }
            (_, [s]) if map.is_some() => {
                let (p, n) = self.str_parts(s)?;
                let op = self.llcx.i32_type().const_int(map.unwrap_or(0), false);
                let d = self.place_ptr(dest)?;
                self.rt("str_map", &[d.into(), op.into(), p.into(), n.into()])?;
            }
            ("sorted_by", [s, f]) => {
                // The chars, sorted by the comparator, as a new String.
                let (p, n) = self.str_parts(s)?;
                let malloc = self.libc_fn("malloc");
                let room = self.builder.build_int_mul(n, self.i64(4), "").map_err(e)?;
                let room = self
                    .builder
                    .build_int_add(room, self.i64(4), "")
                    .map_err(e)?;
                let buf = self
                    .builder
                    .build_call(malloc, &[room.into()], "chars")
                    .map_err(e)?
                    .try_as_basic_value()
                    .unwrap_basic()
                    .into_pointer_value();
                let k = self.mrt_i64("str_decode", &[buf.into(), p.into(), n.into()])?;
                let ch = self.tys.intern(TyKind::Char);
                let (cmp, ctx) = self.sort_by_args(f, false, ch)?;
                self.rt(
                    "sort_ctx",
                    &[
                        buf.into(),
                        k.into(),
                        self.i64(4).into(),
                        cmp.into(),
                        ctx.into(),
                    ],
                )?;
                let d = self.place_ptr(dest)?;
                self.rt("string_from_chars", &[d.into(), buf.into(), k.into()])?;
                self.free(buf)?;
                self.drop_moved(&args[1..])?;
            }
            ("cmp", [a, b]) => {
                let (ap, an) = self.str_parts(a)?;
                let (bp, bn) = self.str_parts(b)?;
                let o = self.rt_int(
                    "bytes_cmp",
                    &[ap.into(), an.into(), bp.into(), bn.into()],
                    32,
                )?;
                let d = self.place_ptr(dest)?;
                self.store_ordering(d, dty, o)?;
            }
            // A hint, except that a capacity no buffer can hold panics
            // (B-2026-11-16-316); the text's own length, far below the
            // bound, is left out, as the interpreter leaves it.
            ("reserve" | "reserve_exact", [_, k]) => {
                let k = self.int_arg(k)?;
                let fits = self
                    .builder
                    .build_int_compare(IntPredicate::SLE, k, self.i64(Self::max_buf_bytes()), "")
                    .map_err(e)?;
                self.abort_unless(fits, "capacity overflow")?;
            }
            ("reserve" | "reserve_exact" | "shrink_to_fit", _) => {}
            ("slice", [s, lo, hi]) => {
                // The deprecated spelling of `s[lo..hi]`, and exactly it:
                // out of range, inverted or off a char boundary panics with
                // the range index's message (B-2026-11-26-67).
                let (p, n) = self.str_parts(s)?;
                let lo = self.int_arg(lo)?;
                let hi = self.int_arg(hi)?;
                let mode = self.llcx.i32_type().const_int(1, false);
                let d = self.place_ptr(dest)?;
                if self.str_cut(dty) == "str_view" {
                    self.str_view_inline(d, p, n, lo, hi, 1)?;
                    return Ok(Some(()));
                }
                let r = self.rt_int(
                    self.str_cut(dty),
                    &[
                        d.into(),
                        p.into(),
                        n.into(),
                        lo.into(),
                        hi.into(),
                        mode.into(),
                    ],
                    8,
                )?;
                self.abort_on(r, "index out of bounds")?;
            }
            ("substring" | "index_range", [s, lo, rest @ ..]) => {
                let (p, n) = self.str_parts(s)?;
                let lo = self.int_arg(lo)?;
                let hi = match rest {
                    [hi] => self.int_arg(hi)?,
                    _ => self.i64(i64::MAX as u64),
                };
                let mode = self
                    .llcx
                    .i32_type()
                    .const_int(u64::from(method == "index_range"), false);
                let d = self.place_ptr(dest)?;
                // A `String` that is only lent views the text: no capacity,
                // so its drop frees nothing (B-2026-11-21-7).
                if dest.projection.is_empty()
                    && self.cut_views.get(dest.local.index()) == Some(&true)
                {
                    self.str_view_inline(d, p, n, lo, hi, u64::from(method == "index_range"))?;
                    self.store(self.offset(d, 16)?, self.i64(0).into())?;
                    return Ok(Some(()));
                }
                if method == "index_range" && self.str_cut(dty) == "str_view" {
                    self.str_view_inline(d, p, n, lo, hi, 1)?;
                    return Ok(Some(()));
                }
                let r = self.rt_int(
                    self.str_cut(dty),
                    &[
                        d.into(),
                        p.into(),
                        n.into(),
                        lo.into(),
                        hi.into(),
                        mode.into(),
                    ],
                    8,
                )?;
                // The runtime sets the message: the bounds, or the cut char.
                self.abort_on(r, "index out of bounds")?;
            }
            // A splitter's step (runtime/stdlib/source/collections.kara):
            // the first `needle` at or after byte `from`, as an offset into
            // the whole text. The library passes `from <= len`.
            ("find_at_byte", [s, needle, from]) => {
                let (sp, sn) = self.str_parts(s)?;
                let (np, nn) = self.str_parts(needle)?;
                let from = self.int_arg(from)?;
                // SAFETY: `from` is within the text, so the pointer stays
                // inside it or one past its end.
                let p = unsafe {
                    self.builder
                        .build_in_bounds_gep(self.llcx.i8_type(), sp, &[from], "")
                        .map_err(e)?
                };
                let n = self.builder.build_int_sub(sn, from, "").map_err(e)?;
                let at = self.find_text(p, n, np, nn)?;
                let found = self.non_negative(at)?;
                let shifted = self.builder.build_int_add(at, from, "").map_err(e)?;
                let at = self
                    .builder
                    .build_select(found, shifted, at, "")
                    .map_err(e)?
                    .into_int_value();
                self.store_opt_int(dest, at)?;
            }
            ("char_at_byte", [s, i]) => {
                let (p, n) = self.str_parts(s)?;
                let i = self.int_arg(i)?;
                let c = self.char_at_byte(p, n, i)?;
                let d = self.place_ptr(dest)?;
                self.store(d, c.into())?;
            }
            // The `ascii_chars` pass's step over a text it proved ASCII:
            // the byte at `i`, which starts a char of its own.
            ("ascii_at_byte", [s, i]) => {
                let (p, n) = self.str_parts(s)?;
                let i = self.int_arg(i)?;
                let ok = self
                    .builder
                    .build_int_compare(IntPredicate::ULT, i, n, "")
                    .map_err(e)?;
                self.abort_unless(ok, "explicit panic")?;
                let bp = self.elem_ptr(p, i, 1)?;
                let b = self
                    .builder
                    .build_load(self.llcx.i8_type(), bp, "")
                    .map_err(e)?
                    .into_int_value();
                let c = self
                    .builder
                    .build_int_z_extend(b, self.llcx.i32_type(), "")
                    .map_err(e)?;
                let d = self.place_ptr(dest)?;
                self.store(d, c.into())?;
            }
            ("char_before_byte", [s, i]) => {
                let (p, n) = self.str_parts(s)?;
                let i = self.int_arg(i)?;
                let c = self.char_before_byte(p, n, i)?;
                let ok = self.non_negative(c)?;
                self.abort_unless(ok, "explicit panic")?;
                let c = self
                    .builder
                    .build_int_truncate(c, self.llcx.i32_type(), "")
                    .map_err(e)?;
                let d = self.place_ptr(dest)?;
                self.store(d, c.into())?;
            }
            // `s.as_ptr()` (design.md §15): the address of the first byte.
            ("as_ptr", [s]) => {
                let (p, _) = self.str_parts(s)?;
                // Empty text's is dangling, not null, as a vector's is.
                let p = self.non_null_or_dangling(p, 1)?;
                let d = self.place_ptr(dest)?;
                self.store(d, p.into())?;
            }
            ("bytes" | "as_str", [s]) => {
                // A view of the text's own bytes; the borrow keeps it alive
                // and unchanged for as long as the view is used.
                let (p, n) = self.str_parts(s)?;
                let d = self.place_ptr(dest)?;
                self.store(d, p.into())?;
                self.store(self.offset(d, 8)?, n.into())?;
            }
            ("from_utf8_lossy", [b]) => {
                // Each invalid sequence as U+FFFD (B-2026-11-11-24).
                let (p, n, _) = self.view_parts(b)?;
                let d = self.place_ptr(dest)?;
                self.rt("str_from_utf8_lossy", &[d.into(), p.into(), n.into()])?;
            }
            ("from_utf8", [b]) => {
                let (p, n, _) = self.view_parts(b)?;
                let ok = self.variant_of(dty, "Ok")?;
                let errv = self.variant_of(dty, "Err")?;
                let d = self.place_ptr(dest)?;
                let payload = self.offset(d, self.field_offset(dty, Some(ok), 0)?)?;
                // A `Vec[u8]` moved in whose bytes are all ASCII becomes the
                // `String` itself, its buffer kept, as Rust's `from_utf8`
                // keeps it: the runtime's copy and the vector's free cost a
                // second allocation per call (B-2026-11-16-11, kata 2194's
                // `String.from_utf8([col, row].to_vec())`).
                let moved_vec = match b {
                    Operand::Move(place) => {
                        let t = self.place_type(place)?;
                        matches!(self.tys.kind(t), TyKind::Intrinsic(IntrinsicTy::Vec(_)))
                            .then_some(place.clone())
                    }
                    _ => None,
                };
                let join = if let Some(place) = moved_vec {
                    let f = self.cur_fn()?;
                    let (head, body, adopt, copy, join) = (
                        self.llcx.append_basic_block(f, "utf8.head"),
                        self.llcx.append_basic_block(f, "utf8.byte"),
                        self.llcx.append_basic_block(f, "utf8.adopt"),
                        self.llcx.append_basic_block(f, "utf8.copy"),
                        self.llcx.append_basic_block(f, "utf8.done"),
                    );
                    let i64t = self.llcx.i64_type();
                    let i8t = self.llcx.i8_type();
                    let entry = self.builder.get_insert_block().ok_or("no insert block")?;
                    self.builder.build_unconditional_branch(head).map_err(e)?;
                    self.builder.position_at_end(head);
                    let i = self.builder.build_phi(i64t, "i").map_err(e)?;
                    let acc = self.builder.build_phi(i8t, "hi").map_err(e)?;
                    i.add_incoming(&[(&self.i64(0), entry)]);
                    acc.add_incoming(&[(&i8t.const_zero(), entry)]);
                    let iv = i.as_basic_value().into_int_value();
                    let av = acc.as_basic_value().into_int_value();
                    let more = self
                        .builder
                        .build_int_compare(IntPredicate::ULT, iv, n, "")
                        .map_err(e)?;
                    let ascii = self
                        .builder
                        .build_int_compare(IntPredicate::SGE, av, i8t.const_zero(), "")
                        .map_err(e)?;
                    let go = self.builder.build_and(more, ascii, "").map_err(e)?;
                    let tail = self.llcx.append_basic_block(f, "utf8.end");
                    self.builder
                        .build_conditional_branch(go, body, tail)
                        .map_err(e)?;
                    self.builder.position_at_end(body);
                    // SAFETY of the read: i < n.
                    let at = unsafe { self.builder.build_in_bounds_gep(i8t, p, &[iv], "") }
                        .map_err(e)?;
                    let byte = self
                        .builder
                        .build_load(i8t, at, "")
                        .map_err(e)?
                        .into_int_value();
                    let next_acc = self.builder.build_or(av, byte, "").map_err(e)?;
                    let next_i = self.builder.build_int_add(iv, self.i64(1), "").map_err(e)?;
                    i.add_incoming(&[(&next_i, body)]);
                    acc.add_incoming(&[(&next_acc, body)]);
                    self.builder.build_unconditional_branch(head).map_err(e)?;
                    self.builder.position_at_end(tail);
                    let ascii = self
                        .builder
                        .build_int_compare(IntPredicate::SGE, av, i8t.const_zero(), "")
                        .map_err(e)?;
                    self.builder
                        .build_conditional_branch(ascii, adopt, copy)
                        .map_err(e)?;
                    self.builder.position_at_end(adopt);
                    let v = self.place_ptr(&place)?;
                    self.builder
                        .build_memcpy(payload, 8, v, 8, self.i64(24))
                        .map_err(e)?;
                    self.store_tag(d, dty, ok)?;
                    self.builder.build_unconditional_branch(join).map_err(e)?;
                    self.builder.position_at_end(copy);
                    Some(join)
                } else {
                    None
                };
                let r = self.rt_int("str_from_utf8", &[payload.into(), p.into(), n.into()], 32)?;
                self.store_tag(d, dty, ok)?;
                let bad = self
                    .builder
                    .build_int_compare(IntPredicate::NE, r, r.get_type().const_zero(), "")
                    .map_err(e)?;
                let ety = self
                    .tys
                    .field_ty(dty, Some(errv), 0)
                    .ok_or("a from_utf8 Err has no payload")?;
                let eoff = self.field_offset(dty, Some(errv), 0)?;
                self.if_then(bad, |cx| {
                    cx.store_tag(d, dty, errv)?;
                    let q = cx.offset(d, eoff)?;
                    let incomplete = cx
                        .builder
                        .build_int_compare(
                            IntPredicate::EQ,
                            r,
                            r.get_type().const_int(1, false),
                            "",
                        )
                        .map_err(e)?;
                    let (iv, bv) = (
                        cx.variant_of(ety, "IncompleteSequence")?,
                        cx.variant_of(ety, "InvalidByte")?,
                    );
                    let tag_ty = cx.llcx.i32_type();
                    let k = cx
                        .builder
                        .build_select(
                            incomplete,
                            tag_ty.const_int(u64::from(iv), false),
                            tag_ty.const_int(u64::from(bv), false),
                            "",
                        )
                        .map_err(e)?
                        .into_int_value();
                    cx.store_tag_dyn(q, ety, k)
                })?;
                self.drop_moved(args)?;
                if let Some(join) = join {
                    self.builder.build_unconditional_branch(join).map_err(e)?;
                    self.builder.position_at_end(join);
                }
            }
            ("replace", [s, a, b]) => {
                let (sp, sn) = self.str_parts(s)?;
                let (ap, an) = self.str_parts(a)?;
                let (bp, bn) = self.str_parts(b)?;
                let d = self.place_ptr(dest)?;
                self.rt(
                    "str_replace",
                    &[
                        d.into(),
                        sp.into(),
                        sn.into(),
                        ap.into(),
                        an.into(),
                        bp.into(),
                        bn.into(),
                    ],
                )?;
                self.drop_moved(&args[1..])?;
            }
            ("count", [s, needle]) => {
                if !self.is_text(needle)? {
                    return Ok(None);
                }
                let (sp, sn) = self.str_parts(s)?;
                let (np, nn) = self.str_parts(needle)?;
                let v = self.rt_int(
                    "str_count",
                    &[sp.into(), sn.into(), np.into(), nn.into()],
                    64,
                )?;
                let d = self.place_ptr(dest)?;
                self.store(d, v.into())?;
                self.drop_moved(&args[1..])?;
            }
            ("find" | "index_of", [s, needle]) | ("find_from", [s, needle, _]) => {
                let (sp, sn) = self.str_parts(s)?;
                let nt = self.operand_type(needle)?;
                let (np, nn, c) = if matches!(self.tys.kind(nt), TyKind::Char) {
                    let c = self.operand_scalar(needle)?.into_int_value();
                    let c = self
                        .builder
                        .build_int_z_extend(c, self.llcx.i64_type(), "")
                        .map_err(e)?;
                    (sp, self.i64(0), c)
                } else if self.is_text(needle)? {
                    let (np, nn) = self.str_parts(needle)?;
                    (np, nn, self.i64(u64::MAX))
                } else {
                    return Ok(None);
                };
                let at = if let Some(offset) = args.get(2) {
                    let from_ty = self.operand_type(offset)?;
                    let unsigned =
                        matches!(self.tys.kind(from_ty), TyKind::Int(it) if !it.signed());
                    let from = if unsigned {
                        let v = self.operand_scalar(offset)?.into_int_value();
                        if v.get_type().get_bit_width() < 64 {
                            self.builder
                                .build_int_z_extend(v, self.llcx.i64_type(), "")
                                .map_err(e)?
                        } else {
                            v
                        }
                    } else {
                        self.int_arg(offset)?
                    };
                    self.rt_int(
                        "str_find_from",
                        &[
                            sp.into(),
                            sn.into(),
                            np.into(),
                            nn.into(),
                            c.into(),
                            from.into(),
                        ],
                        64,
                    )?
                } else {
                    self.rt_int(
                        "str_find",
                        &[sp.into(), sn.into(), np.into(), nn.into(), c.into()],
                        64,
                    )?
                };
                self.store_opt_int(dest, at)?;
                self.drop_moved(&args[1..])?;
            }
            ("char_at" | "char_count", [s, rest @ ..]) => {
                let (sp, sn) = self.str_parts(s)?;
                let (op, i) = match rest {
                    [i] => (0, self.int_arg(i)?),
                    _ => (1, self.i64(0)),
                };
                let op = self.llcx.i32_type().const_int(op, false);
                let v = self.rt_int(
                    "str_chars",
                    &[op.into(), sp.into(), sn.into(), i.into()],
                    64,
                )?;
                if method == "char_at" {
                    self.store_opt_int(dest, v)?;
                } else {
                    self.store_int_as(dest, v, true)?;
                }
            }
            ("strip_prefix" | "strip_suffix", [s, p]) => {
                if !self.is_text(p)? {
                    return Ok(None);
                }
                let (sp, sn) = self.str_parts(s)?;
                let (pp, pn) = self.str_parts(p)?;
                let d = self.place_ptr(dest)?;
                let (some, none) = self.option_variants(dty)?;
                self.store_tag(d, dty, none)?;
                let q = self.offset(d, self.field_offset(dty, Some(some), 0)?)?;
                let op = self
                    .llcx
                    .i32_type()
                    .const_int(u64::from(method == "strip_suffix"), false);
                let r = self.rt_int(
                    "str_strip",
                    &[
                        q.into(),
                        op.into(),
                        sp.into(),
                        sn.into(),
                        pp.into(),
                        pn.into(),
                    ],
                    8,
                )?;
                let found = self
                    .builder
                    .build_int_compare(IntPredicate::NE, r, r.get_type().const_zero(), "")
                    .map_err(e)?;
                self.if_then(found, |cx| cx.store_tag(d, dty, some))?;
                self.drop_moved(&args[1..])?;
            }
            ("replacen", [s, a, b, n]) => {
                let (sp, sn) = self.str_parts(s)?;
                let (ap, an) = self.str_parts(a)?;
                let (bp, bn) = self.str_parts(b)?;
                let n = self.int_arg(n)?;
                let d = self.place_ptr(dest)?;
                self.rt(
                    "str_replacen",
                    &[
                        d.into(),
                        sp.into(),
                        sn.into(),
                        ap.into(),
                        an.into(),
                        bp.into(),
                        bn.into(),
                        n.into(),
                    ],
                )?;
                self.drop_moved(&args[1..3])?;
            }
            ("repeat", [s, n]) => {
                let (sp, sn) = self.str_parts(s)?;
                let n = self.int_arg(n)?;
                let d = self.place_ptr(dest)?;
                if self.contain_block().is_some() {
                    // A task of an isolating group takes the failure
                    // (core-semantics §11.12, B-2026-11-17-86).
                    let code = self.rt_int(
                        "str_try_repeat",
                        &[d.into(), sp.into(), sn.into(), n.into()],
                        64,
                    )?;
                    self.alloc_code_or_panic(code)?;
                } else {
                    self.rt("str_repeat", &[d.into(), sp.into(), sn.into(), n.into()])?;
                }
            }
            ("split" | "split_whitespace" | "lines" | "windows", [s, rest @ ..]) => {
                let (sp, sn) = self.str_parts(s)?;
                let mut sep_buf = None;
                let (op, (pp, pn)) = match (method, rest) {
                    ("split", [sep]) if self.is_char(sep)? => {
                        // A `char` separator, encoded into a scratch
                        // `String` that drops after the split.
                        let string = self.tys.intern(TyKind::Intrinsic(IntrinsicTy::String));
                        let tmp = self.temp(string, "sep")?;
                        self.store(tmp, self.llvm_ty(string)?.const_zero())?;
                        let c = self.operand_scalar(sep)?;
                        self.rt("string_push_char", &[tmp.into(), c.into()])?;
                        sep_buf = Some((tmp, string));
                        (
                            0,
                            (self.load_ptr(tmp)?, self.load_i64(self.offset(tmp, 8)?)?),
                        )
                    }
                    ("split", [sep]) => {
                        if !self.is_text(sep)? {
                            return Ok(None);
                        }
                        (0, self.str_parts(sep)?)
                    }
                    ("split_whitespace", []) => (1, (sp, self.i64(0))),
                    ("lines", []) => (2, (sp, self.i64(0))),
                    ("windows", [n]) => {
                        let nv = self.operand_scalar(n)?.into_int_value();
                        let pos = self
                            .builder
                            .build_int_compare(
                                IntPredicate::SGT,
                                nv,
                                nv.get_type().const_zero(),
                                "",
                            )
                            .map_err(e)?;
                        self.abort_unless(pos, "windows: size must be positive")?;
                        let n64 = self
                            .builder
                            .build_int_cast_sign_flag(nv, self.llcx.i64_type(), true, "")
                            .map_err(e)?;
                        (3, (sp, n64))
                    }
                    _ => return Ok(None),
                };
                let op = self.llcx.i32_type().const_int(op, false);
                let d = self.place_ptr(dest)?;
                self.rt(
                    "str_split",
                    &[
                        d.into(),
                        op.into(),
                        sp.into(),
                        sn.into(),
                        pp.into(),
                        pn.into(),
                    ],
                )?;
                if let Some((tmp, string)) = sep_buf {
                    self.call_glue(tmp, string)?;
                }
                self.drop_moved(rest)?;
            }
            _ => return Ok(None),
        }
        Ok(Some(()))
    }

    /// The byte offset of the first `needle` (`nn` bytes at `np`) in the
    /// `n` bytes at `p`, or -1: a one-byte needle, a splitter's usual
    /// separator, is scanned for in line; any other is
    /// `karac_mir_str_find`'s. A one-byte needle is ASCII, so a byte
    /// equal to it is never inside a char.
    fn find_text(
        &mut self,
        p: PointerValue<'ctx>,
        n: IntValue<'ctx>,
        np: PointerValue<'ctx>,
        nn: IntValue<'ctx>,
    ) -> R<IntValue<'ctx>> {
        let (i8t, i64t) = (self.llcx.i8_type(), self.llcx.i64_type());
        let f = self.cur_fn()?;
        let block = |name| self.llcx.append_basic_block(f, name);
        let (byte, head, body, step, miss, call, done) = (
            block("find.byte"),
            block("find"),
            block("find.at"),
            block("find.next"),
            block("find.miss"),
            block("find.rt"),
            block("find.done"),
        );
        let one = self
            .builder
            .build_int_compare(IntPredicate::EQ, nn, self.i64(1), "")
            .map_err(e)?;
        self.builder
            .build_conditional_branch(one, byte, call)
            .map_err(e)?;
        self.builder.position_at_end(byte);
        let want = self
            .builder
            .build_load(i8t, np, "")
            .map_err(e)?
            .into_int_value();
        self.builder.build_unconditional_branch(head).map_err(e)?;
        self.builder.position_at_end(head);
        let i = self.builder.build_phi(i64t, "").map_err(e)?;
        let iv = i.as_basic_value().into_int_value();
        let more = self
            .builder
            .build_int_compare(IntPredicate::ULT, iv, n, "")
            .map_err(e)?;
        self.builder
            .build_conditional_branch(more, body, miss)
            .map_err(e)?;
        self.builder.position_at_end(body);
        // SAFETY of the read: i < n.
        let q = unsafe { self.builder.build_in_bounds_gep(i8t, p, &[iv], "") }.map_err(e)?;
        let b = self
            .builder
            .build_load(i8t, q, "")
            .map_err(e)?
            .into_int_value();
        let hit = self
            .builder
            .build_int_compare(IntPredicate::EQ, b, want, "")
            .map_err(e)?;
        self.builder
            .build_conditional_branch(hit, done, step)
            .map_err(e)?;
        self.builder.position_at_end(step);
        let next = self.builder.build_int_add(iv, self.i64(1), "").map_err(e)?;
        self.builder.build_unconditional_branch(head).map_err(e)?;
        i.add_incoming(&[(&self.i64(0), byte), (&next, step)]);
        self.builder.position_at_end(miss);
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(call);
        let r = self.rt_int(
            "str_find",
            &[
                p.into(),
                n.into(),
                np.into(),
                nn.into(),
                self.i64(u64::MAX).into(),
            ],
            64,
        )?;
        let called = self.builder.get_insert_block().ok_or("no block")?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(done);
        let phi = self.builder.build_phi(i64t, "").map_err(e)?;
        let minus = i64t.const_all_ones();
        phi.add_incoming(&[(&iv, body), (&minus, miss), (&r, called)]);
        Ok(phi.as_basic_value().into_int_value())
    }

    /// `s.substring(lo, hi)` (`mode` 0), `s[lo..hi]` (`mode` 1) or
    /// `s.slice(lo, hi)` (`mode` 2) as a view
    /// `{ptr, len}` at `d`. A range inside the text whose ends both fall on
    /// char boundaries is cut inline, the end of a `slice` first clamped
    /// as the runtime clamps it; any other range goes to
    /// `karac_mir_str_view`, which for `s[lo..hi]` sets the panic message
    /// and aborts (B-2026-10-18-34), for a `substring` saturates its ends
    /// or panics, and for a `slice` is empty or lossy.
    fn str_view_inline(
        &mut self,
        d: PointerValue<'ctx>,
        p: PointerValue<'ctx>,
        n: IntValue<'ctx>,
        lo: IntValue<'ctx>,
        hi: IntValue<'ctx>,
        mode: u64,
    ) -> R<()> {
        let asked = hi;
        let hi = if mode == 2 {
            // `hi.clamp(lo, n)`: a start outside the text fails the test
            // below and takes the runtime's path.
            let below = self
                .builder
                .build_int_compare(IntPredicate::SLT, hi, lo, "")
                .map_err(e)?;
            let hi = self
                .builder
                .build_select(below, lo, hi, "")
                .map_err(e)?
                .into_int_value();
            let above = self
                .builder
                .build_int_compare(IntPredicate::SGT, hi, n, "")
                .map_err(e)?;
            self.builder
                .build_select(above, n, hi, "")
                .map_err(e)?
                .into_int_value()
        } else {
            hi
        };
        let i8t = self.llcx.i8_type();
        let f = self.cur_fn()?;
        let lo_in = self.llcx.append_basic_block(f, "cut.lo");
        let lo_byte = self.llcx.append_basic_block(f, "cut.lo.byte");
        let hi_in = self.llcx.append_basic_block(f, "cut.hi");
        let hi_byte = self.llcx.append_basic_block(f, "cut.hi.byte");
        let fast = self.llcx.append_basic_block(f, "cut.view");
        let slow = self.llcx.append_basic_block(f, "cut.slow");
        let join = self.llcx.append_basic_block(f, "cut.done");
        // 0 <= lo <= hi <= n, as unsigned compares: a negative end is huge.
        let a = self
            .builder
            .build_int_compare(IntPredicate::ULE, lo, hi, "")
            .map_err(e)?;
        let b = self
            .builder
            .build_int_compare(IntPredicate::ULE, hi, n, "")
            .map_err(e)?;
        let inside = self.builder.build_and(a, b, "").map_err(e)?;
        self.builder
            .build_conditional_branch(inside, lo_in, slow)
            .map_err(e)?;
        // An end at n is a boundary; one before it is unless its byte
        // continues a char (0b10xx_xxxx).
        for (at, here, byte, next) in [(lo, lo_in, lo_byte, hi_in), (hi, hi_in, hi_byte, fast)] {
            self.builder.position_at_end(here);
            let before = self
                .builder
                .build_int_compare(IntPredicate::ULT, at, n, "")
                .map_err(e)?;
            self.builder
                .build_conditional_branch(before, byte, next)
                .map_err(e)?;
            self.builder.position_at_end(byte);
            // SAFETY of the read: at < n.
            let q = unsafe { self.builder.build_in_bounds_gep(i8t, p, &[at], "") }.map_err(e)?;
            let v = self
                .builder
                .build_load(i8t, q, "")
                .map_err(e)?
                .into_int_value();
            let top = self
                .builder
                .build_and(v, i8t.const_int(0xC0, false), "")
                .map_err(e)?;
            let starts = self
                .builder
                .build_int_compare(IntPredicate::NE, top, i8t.const_int(0x80, false), "")
                .map_err(e)?;
            self.builder
                .build_conditional_branch(starts, next, slow)
                .map_err(e)?;
        }
        self.builder.position_at_end(fast);
        // SAFETY of the pointer: lo <= n.
        let start = unsafe { self.builder.build_in_bounds_gep(i8t, p, &[lo], "") }.map_err(e)?;
        let len = self.builder.build_int_sub(hi, lo, "").map_err(e)?;
        self.builder.build_store(d, start).map_err(e)?;
        let dl = self.offset(d, 8)?;
        self.builder.build_store(dl, len).map_err(e)?;
        self.builder.build_unconditional_branch(join).map_err(e)?;
        self.builder.position_at_end(slow);
        let op = self.llcx.i32_type().const_int(mode, false);
        let r = self.rt_int(
            "str_view",
            &[
                d.into(),
                p.into(),
                n.into(),
                lo.into(),
                asked.into(),
                op.into(),
            ],
            8,
        )?;
        if mode == 0 {
            // A `substring`'s ends saturate, and one inside a char panics.
            self.abort_on(r, "index out of bounds")?;
            self.builder.build_unconditional_branch(join).map_err(e)?;
        } else if mode == 1 {
            // The tests above are the runtime's own for `s[lo..hi]`, so a
            // range they refuse is one it refuses too: the path ends in
            // the panic, and the view the loop after reads has only the
            // inline length, which a constant range makes a constant
            // (B-2026-11-14-43: `i64.parse(date[5..7])`'s digit loop then
            // unrolls).
            let _ = r;
            self.abort_with("index out of bounds")?;
        } else {
            self.builder.build_unconditional_branch(join).map_err(e)?;
        }
        self.builder.position_at_end(join);
        Ok(())
    }

    /// The runtime cut of a text whose result has type `dty`: a `str`
    /// result (a `StringSlice`) is a view into the text, which nothing
    /// drops; a `String` result is a copy of its own.
    fn str_cut(&self, dty: Ty) -> &'static str {
        if matches!(self.tys.kind(dty), TyKind::Str) {
            "str_view"
        } else {
            "str_slice"
        }
    }

    /// Whether an operand is a `char`.
    fn is_char(&self, a: &Operand) -> R<bool> {
        let t = self.operand_type(a)?;
        Ok(matches!(self.tys.kind(t), TyKind::Char))
    }

    /// Whether an operand is text (`str`, `String`, or a reference to one).
    fn is_text(&self, a: &Operand) -> R<bool> {
        let mut t = self.operand_type(a)?;
        while let TyKind::Ref(i) | TyKind::MutRef(i) = self.tys.kind(t) {
            t = i;
        }
        Ok(matches!(
            self.tys.kind(t),
            TyKind::Str | TyKind::Intrinsic(IntrinsicTy::String)
        ))
    }

    /// Writes the tag `k` (an `i32`) of the enum `ty` at `p`.
    pub(super) fn store_tag_dyn(
        &mut self,
        p: PointerValue<'ctx>,
        ty: Ty,
        k: IntValue<'ctx>,
    ) -> R<()> {
        let Some(tag) = crate::mir::layout::enum_tag(self.tys, ty) else {
            return Ok(());
        };
        if let Some((none, _)) = crate::mir::layout::null_niche(self.tys, ty) {
            // Null for `None`; the payload already written stays for `Some`.
            let is_none = self
                .builder
                .build_int_compare(
                    IntPredicate::EQ,
                    k,
                    k.get_type().const_int(u64::from(none), false),
                    "",
                )
                .map_err(e)?;
            let cur = self.load_ptr(p)?;
            let null = self.ptr_ty().const_null();
            let v = self
                .builder
                .build_select(is_none, null, cur, "")
                .map_err(e)?;
            return self.store(p, v);
        }
        let tt = self.int_ty(tag.size as u32 * 8);
        if let Some(c) = self.c_tag_values(ty) {
            // The declared discriminant of variant `k` (B-2026-11-16-233).
            let mut v = tt.const_zero();
            for (i, &val) in c.values.iter().enumerate().rev() {
                let hit = self
                    .builder
                    .build_int_compare(
                        IntPredicate::EQ,
                        k,
                        k.get_type().const_int(i as u64, false),
                        "",
                    )
                    .map_err(e)?;
                v = self
                    .builder
                    .build_select(hit, tt.const_int(val as u64, true), v, "")
                    .map_err(e)?
                    .into_int_value();
            }
            return self.store(p, v.into());
        }
        let k = self
            .builder
            .build_int_cast_sign_flag(k, tt, false, "")
            .map_err(e)?;
        self.store(p, k.into())
    }

    /// The `{ptr, len}` and element type of a view operand: a slice, an
    /// array place or a `Vec`, through references.
    pub(super) fn view_parts(
        &mut self,
        a: &Operand,
    ) -> R<(PointerValue<'ctx>, IntValue<'ctx>, Ty)> {
        let mut t = self.operand_type(a)?;
        while let TyKind::Ref(i) | TyKind::MutRef(i) = self.tys.kind(t) {
            t = i;
        }
        let el = match self.tys.kind(t) {
            TyKind::Slice(el) | TyKind::Array(el, _) | TyKind::Intrinsic(IntrinsicTy::Vec(el)) => {
                el
            }
            _ => return Err(format!("a view of a `{}`", self.tys.display(t))),
        };
        let (p, n) = self.view_of(a)?;
        Ok((p, n, el))
    }

    /// `p`, or the address `align` when `p` is null: the dangling, aligned
    /// pointer of an empty buffer.
    pub(super) fn non_null_or_dangling(
        &mut self,
        p: PointerValue<'ctx>,
        align: u64,
    ) -> R<PointerValue<'ctx>> {
        let null = self.builder.build_is_null(p, "").map_err(e)?;
        let dangling = self
            .builder
            .build_int_to_ptr(self.i64(align), self.ptr_ty(), "dangling")
            .map_err(e)?;
        Ok(self
            .builder
            .build_select(null, dangling, p, "")
            .map_err(e)?
            .into_pointer_value())
    }

    /// The pointer to element `i` of a view, aborting out of bounds.
    pub(super) fn checked_elem(
        &mut self,
        p: PointerValue<'ctx>,
        n: IntValue<'ctx>,
        i: IntValue<'ctx>,
        size: u64,
    ) -> R<PointerValue<'ctx>> {
        // A guard proved `i <s len` ([`crate::mir::guard_bounds`]).
        let ok = if self.upper_proven {
            self.builder
                .build_int_compare(IntPredicate::SGE, i, self.i64(0), "")
                .map_err(e)?
        } else {
            self.builder
                .build_int_compare(IntPredicate::ULT, i, n, "")
                .map_err(e)?
        };
        self.abort_unless(ok, "index out of bounds")?;
        self.elem_ptr_nuw(p, i, size)
    }

    /// Writes `Some(ref elem i)` or `None` at `dest` (an `Option[ref T]`).
    fn some_elem(
        &mut self,
        dest: &Place,
        p: PointerValue<'ctx>,
        n: IntValue<'ctx>,
        i: IntValue<'ctx>,
        size: u64,
        el: Ty,
    ) -> R<()> {
        let dty = self.place_type(dest)?;
        let ok = self
            .builder
            .build_int_compare(IntPredicate::ULT, i, n, "")
            .map_err(e)?;
        let d = self.place_ptr(dest)?;
        let (some, none) = self.option_variants(dty)?;
        self.store_tag(d, dty, none)?;
        self.if_then(ok, |cx| {
            let at = cx.elem_ptr_nuw(p, i, size)?;
            cx.store_tag(d, dty, some)?;
            cx.store_found(d, dty, some, at, el)
        })
    }

    /// The comparison a sort of `el` uses: the type's own `cmp` body when
    /// it has one, else the structural order.
    fn sort_cmp(&mut self, el: Ty) -> PointerValue<'ctx> {
        let op = if self.user_cmp_body(el).is_some() {
            KeyOp::User
        } else {
            KeyOp::Cmp
        };
        self.key_fn(op, el).as_global_value().as_pointer_value()
    }

    /// Reverses the `n` elements of `el` (`size` bytes each) at `p` in place.
    fn reverse_elems(
        &mut self,
        p: PointerValue<'ctx>,
        n: IntValue<'ctx>,
        el: Ty,
        size: u64,
    ) -> R<()> {
        let tmp = self.temp(el, "swap")?;
        let half = self
            .builder
            .build_int_unsigned_div(n, self.i64(2), "")
            .map_err(e)?;
        let last = self.builder.build_int_sub(n, self.i64(1), "").map_err(e)?;
        self.count_loop(half, |cx, i| {
            let j = cx.builder.build_int_sub(last, i, "").map_err(e)?;
            let x = cx.elem_ptr(p, i, size)?;
            let y = cx.elem_ptr(p, j, size)?;
            cx.copy(tmp, x, el)?;
            cx.copy(x, y, el)?;
            cx.copy(y, tmp, el)
        })
    }

    /// `Some(descending)` when `method` (`sort_by` or `sort_unstable_by`)
    /// sorts integers, `char`s or `bool`s with a comparator `f` that is
    /// their own order (`false`) or its reverse (`true`), which the
    /// runtime's integer sort can do with no comparator call
    /// (B-2026-11-06-34). `KARAC_MIR_SORT_BY_OWN=0` keeps the merge sort.
    fn own_order_of(&self, method: &str, f: &Operand, el: Ty, size: u64) -> R<Option<bool>> {
        if !matches!(method, "sort_by" | "sort_unstable_by")
            || std::env::var("KARAC_MIR_SORT_BY_OWN").as_deref() == Ok("0")
        {
            return Ok(None);
        }
        let scalar = match self.tys.kind(el) {
            TyKind::Int(IntTy::I128 | IntTy::U128) => false,
            TyKind::Int(_) | TyKind::Char | TyKind::Bool => true,
            _ => false,
        };
        if !scalar || self.user_cmp_body(el).is_some() || !matches!(size, 1 | 2 | 4 | 8) {
            return Ok(None);
        }
        let mut ty = self.operand_type(f)?;
        while let TyKind::Ref(i) | TyKind::MutRef(i) = self.tys.kind(ty) {
            ty = i;
        }
        if !matches!(self.tys.kind(ty), TyKind::Closure(..) | TyKind::FnDef(_)) {
            return Ok(None);
        }
        Ok(self.plain_order_comparator(ty))
    }

    /// Sorts the `n` elements of `el` (`size` bytes each) at `buf` in
    /// their own order: integers, `char`s and `bool`s straight through
    /// the runtime's slice sort, anything else by the emitted merge sort
    /// `sort_by` uses, with the element type standing for its own order,
    /// so the comparison is inlined rather than called per pair through
    /// the runtime's (kata 587's tuples, B-2026-11-08-85).
    /// `KARAC_MIR_SORT_SHIM=0` keeps the runtime's sort.
    fn sort_own_order(
        &mut self,
        buf: PointerValue<'ctx>,
        n: IntValue<'ctx>,
        el: Ty,
        size: u64,
    ) -> R<()> {
        let signed = match self.tys.kind(el) {
            TyKind::Int(IntTy::I128 | IntTy::U128) => None,
            TyKind::Int(i) => Some(i.signed()),
            TyKind::Char | TyKind::Bool => Some(false),
            _ => None,
        };
        match signed {
            Some(signed) if self.user_cmp_body(el).is_none() && matches!(size, 1 | 2 | 4 | 8) => {
                let kind = size * 8 + if signed { 256 } else { 0 };
                self.rt("sort_int", &[buf.into(), n.into(), self.i64(kind).into()])
            }
            _ if size > 0 && std::env::var("KARAC_MIR_SORT_SHIM").as_deref() != Ok("0") => {
                let sort = self.shim_fn(Shim::PartSort {
                    f: el,
                    by_key: false,
                    el,
                    size,
                });
                let ctx = self.ptr_ty().const_null();
                self.builder
                    .build_call(sort, &[buf.into(), n.into(), ctx.into()], "")
                    .map_err(e)?;
                Ok(())
            }
            _ => {
                let cmp = self.sort_cmp(el);
                self.rt(
                    "sort",
                    &[buf.into(), n.into(), self.i64(size).into(), cmp.into()],
                )
            }
        }
    }

    /// An auto-par push loop collecting in place (B-2026-11-02-8,
    /// `Bx::push_window` in `src/mir/lower.rs`):
    /// - `__par_window(acc, n)` reserves room for `n` more elements and
    ///   gives the address one past `acc`'s last, where the windows start;
    /// - `__par_put(w, k, x)` stores `x` at element `k` from `w`, inside
    ///   the window of the task that stores it, past `acc`'s length;
    /// - `__par_absorb(acc, k)` counts a joined task's `k` elements into
    ///   `acc`'s length. Joined in iteration order, `acc` then holds
    ///   exactly the windows absorbed, and never more than it reserved.
    pub(super) fn par_window_native(
        &mut self,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<()> {
        let elem_size = |cx: &mut Self, t: Ty| -> R<u64> {
            let mut t = t;
            while let TyKind::Ref(i) | TyKind::MutRef(i) = cx.tys.kind(t) {
                t = i;
            }
            match cx.tys.kind(t) {
                TyKind::Intrinsic(IntrinsicTy::Vec(el)) | TyKind::RawPtr { pointee: el, .. } => {
                    Ok(cx.layout(el)?.size)
                }
                _ => Err(format!("Vec.{method} on a `{}`", cx.tys.display(t))),
            }
        };
        match (method, args) {
            ("__par_window", [acc, n]) => {
                let size = elem_size(self, self.operand_type(acc)?)?;
                let n = self.int_arg(n)?;
                let v = self.ref_arg(acc)?;
                let pos = self
                    .builder
                    .build_int_compare(IntPredicate::SGT, n, self.i64(0), "")
                    .map_err(e)?;
                self.if_then(pos, |cx| cx.reserve_via_copy(v, n, cx.i64(size)))?;
                let buf = self.load_ptr(v)?;
                let len = self.load_i64(self.offset(v, 8)?)?;
                let end = self.elem_ptr(buf, len, size)?;
                let d = self.place_ptr(dest)?;
                self.store(d, end.into())
            }
            ("__par_put", [w, k, x]) => {
                let size = elem_size(self, self.operand_type(w)?)?;
                let w = self.operand_ptr(w)?;
                let w = self.load_ptr(w)?;
                let k = self.int_arg(k)?;
                let at = self.elem_ptr(w, k, size)?;
                self.store_operand(at, x)
            }
            ("__par_absorb", [acc, k]) => {
                let k = self.int_arg(k)?;
                let v = self.ref_arg(acc)?;
                let len = self.load_i64(self.offset(v, 8)?)?;
                let m = self.builder.build_int_add(len, k, "").map_err(e)?;
                self.store(self.offset(v, 8)?, m.into())
            }
            _ => Err(format!("Vec.{method}: not an in-place collect native")),
        }
    }

    /// The methods of a view or a `Vec`, or `None` for one not lowered here.
    pub(super) fn seq_native(
        &mut self,
        base: &str,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let Some(recv) = args.first() else {
            return Ok(None);
        };
        let rt = self.operand_type(recv)?;
        let mut inner = rt;
        while let TyKind::Ref(i) | TyKind::MutRef(i) = self.tys.kind(inner) {
            inner = i;
        }
        let is_vec = matches!(self.tys.kind(inner), TyKind::Intrinsic(IntrinsicTy::Vec(_)));
        if !(is_vec || matches!(self.tys.kind(inner), TyKind::Slice(_) | TyKind::Array(..))) {
            return Ok(None);
        }
        let (p, n, el) = self.view_parts(recv)?;
        let size = self.layout(el)?.size;
        let dty = self.place_type(dest)?;
        match (method, &args[1..]) {
            // `==` of two runs of bitwise elements: equal lengths, then one
            // `memcmp` of their bytes, as `Str` equality (B-2026-11-13-33).
            ("__bits_eq", [other]) => {
                let (q, m, _) = self.view_parts(other)?;
                let bytes = self.i64(size);
                let (nb, mb) = (
                    self.builder.build_int_mul(n, bytes, "").map_err(e)?,
                    self.builder.build_int_mul(m, bytes, "").map_err(e)?,
                );
                let d = self.place_ptr(dest)?;
                self.str_eq(d, (p, nb), (q, mb))?;
            }
            ("len", []) => {
                let d = self.place_ptr(dest)?;
                let it = self.llvm_ty(dty)?.into_int_type();
                let n = self
                    .builder
                    .build_int_truncate_or_bit_cast(n, it, "")
                    .map_err(e)?;
                self.store(d, n.into())?;
            }
            ("is_empty", []) => {
                let z = self.is_zero(n)?;
                self.store_bool(dest, z)?;
            }
            // `v.as_ptr()` / `v.as_mut_ptr()`: the data pointer, the address
            // of element 0 (design.md § 15; B-2026-11-14-36). No bounds
            // check: an empty sequence's pointer is valid to hold, not to
            // read through.
            // An empty one with no buffer gives a dangling pointer aligned
            // for `T`, never null, as Rust's does and as `--interp` already
            // did: C reads a null pointer as "no value" (SQLite binds a
            // zero-length blob from a null pointer as NULL, example:litesql).
            ("as_ptr" | "as_mut_ptr", []) => {
                let align = self.layout(el)?.align.max(1);
                let p = self.non_null_or_dangling(p, align)?;
                let d = self.place_ptr(dest)?;
                self.store(d, p.into())?;
            }
            ("index" | "index_mut", [i]) => {
                let i = self.int_arg(i)?;
                let at = self.checked_elem(p, n, i, size)?;
                let d = self.place_ptr(dest)?;
                self.store_ref_as(d, at, el, dty)?;
            }
            // The slot of a reference element (B-2026-11-20-40).
            ("index_slot", [i]) => {
                let i = self.int_arg(i)?;
                let at = self.checked_elem(p, n, i, size)?;
                let d = self.place_ptr(dest)?;
                self.store(d, at.into())?;
            }
            // `xs[i] = r` over a reference element: the old one moved out
            // to `dest`, the new one in (B-2026-11-20-40).
            ("__replace", [i, x]) => {
                let i = self.int_arg(i)?;
                let at = self.checked_elem(p, n, i, size)?;
                let d = self.place_ptr(dest)?;
                self.copy(d, at, el)?;
                self.store_operand(at, x)?;
            }
            ("get", [i]) => {
                let i = self.int_arg(i)?;
                self.some_elem(dest, p, n, i, size, el)?;
            }
            ("first", []) => self.some_elem(dest, p, n, self.i64(0), size, el)?,
            // `s.try_into_array()`: the elements copied into the result's
            // `Array[T, N]` (`T: Copy`, so a byte copy), `None` when the
            // length is not `N` (B-2026-11-15-77).
            ("try_into_array", []) => {
                let (some, none) = self.option_variants(dty)?;
                let arr = self
                    .tys
                    .field_ty(dty, Some(some), 0)
                    .ok_or("try_into_array: an option without a payload")?;
                let TyKind::Array(_, want) = self.tys.kind(arr) else {
                    return Err(format!("try_into_array into {}", self.tys.display(dty)));
                };
                let d = self.place_ptr(dest)?;
                self.store_tag(d, dty, none)?;
                let ok = self
                    .builder
                    .build_int_compare(IntPredicate::EQ, n, self.i64(want), "")
                    .map_err(e)?;
                let at = self.field_offset(dty, Some(some), 0)?;
                self.if_then(ok, |cx| {
                    cx.store_tag(d, dty, some)?;
                    let q = cx.offset(d, at)?;
                    cx.copy(q, p, arr)
                })?;
            }
            ("last", rest) => {
                let k = match rest {
                    [k] => self.int_arg(k)?,
                    _ => self.i64(0),
                };
                let last = self.builder.build_int_sub(n, self.i64(1), "").map_err(e)?;
                let i = self.builder.build_int_sub(last, k, "").map_err(e)?;
                self.some_elem(dest, p, n, i, size, el)?;
            }
            ("slice" | "slice_mut", [a, b]) => {
                let (a, b) = (self.int_arg(a)?, self.int_arg(b)?);
                let a_ok = self
                    .builder
                    .build_int_compare(IntPredicate::ULE, a, b, "")
                    .map_err(e)?;
                let b_ok = self
                    .builder
                    .build_int_compare(IntPredicate::ULE, b, n, "")
                    .map_err(e)?;
                let ok = self.builder.build_and(a_ok, b_ok, "").map_err(e)?;
                self.abort_unless(ok, "index out of bounds")?;
                let start = self.elem_ptr(p, a, size)?;
                let len = self.builder.build_int_sub(b, a, "").map_err(e)?;
                let d = self.place_ptr(dest)?;
                self.store(d, start.into())?;
                self.store(self.offset(d, 8)?, len.into())?;
            }
            ("split_at" | "split_at_mut", [m]) => {
                let m = self.int_arg(m)?;
                let ok = self
                    .builder
                    .build_int_compare(IntPredicate::ULE, m, n, "")
                    .map_err(e)?;
                self.abort_unless(ok, "index out of bounds")?;
                let d = self.place_ptr(dest)?;
                let rest = self.builder.build_int_sub(n, m, "").map_err(e)?;
                let mid = self.elem_ptr(p, m, size)?;
                for (f, (at, len)) in [(p, m), (mid, rest)].into_iter().enumerate() {
                    let q = self.offset(d, self.field_offset(dty, None, f as u32)?)?;
                    self.store(q, at.into())?;
                    self.store(self.offset(q, 8)?, len.into())?;
                }
            }
            ("fill", [v]) => {
                // Each element drops and becomes a clone of the value, which
                // drops once every slot holds its own.
                // Down to the element: a `Vec[ref String]`'s is the
                // reference itself (B-2026-11-02-38).
                let mut vt = self.operand_type(v)?;
                let mut vp = self.operand_ptr(v)?;
                while vt != el {
                    let (TyKind::Ref(i) | TyKind::MutRef(i)) = self.tys.kind(vt) else {
                        break;
                    };
                    vp = self.load_ptr(vp)?;
                    vt = i;
                }
                let drops = self.tys.needs_drop(el);
                // As the interpreter does: every old element drops first,
                // then each slot but the last takes a clone and the last
                // takes the value itself; with no slot the value drops.
                // A value reached through a reference is cloned into
                // every slot.
                let own = vt == el && matches!(v, Operand::Move(_) | Operand::Copy(_));
                if drops {
                    self.count_loop(n, |cx, i| {
                        let x = cx.elem_ptr(p, i, size)?;
                        cx.call_glue(x, el)
                    })?;
                }
                let clones = if own {
                    let some = self
                        .builder
                        .build_int_compare(IntPredicate::SGT, n, self.i64(0), "")
                        .map_err(e)?;
                    let less1 = self.builder.build_int_sub(n, self.i64(1), "").map_err(e)?;
                    self.builder
                        .build_select(some, less1, self.i64(0), "")
                        .map_err(e)?
                        .into_int_value()
                } else {
                    n
                };
                self.count_loop(clones, |cx, i| {
                    let x = cx.elem_ptr(p, i, size)?;
                    cx.clone_into(x, vp, el)
                })?;
                if own {
                    let none = self.is_zero(n)?;
                    let at = self.elem_ptr(p, clones, size)?;
                    let f = self.cur_fn()?;
                    let (bt, bf, done) = (
                        self.llcx.append_basic_block(f, "fill.drop"),
                        self.llcx.append_basic_block(f, "fill.take"),
                        self.llcx.append_basic_block(f, "fill.done"),
                    );
                    self.builder
                        .build_conditional_branch(none, bt, bf)
                        .map_err(e)?;
                    self.builder.position_at_end(bt);
                    if drops && matches!(v, Operand::Move(_)) {
                        self.call_glue(vp, el)?;
                    }
                    self.builder.build_unconditional_branch(done).map_err(e)?;
                    self.builder.position_at_end(bf);
                    self.copy(at, vp, el)?;
                    self.builder.build_unconditional_branch(done).map_err(e)?;
                    self.builder.position_at_end(done);
                } else {
                    self.drop_moved(&args[1..])?;
                }
            }
            ("swap", [i, j]) => {
                let (i, j) = (self.int_arg(i)?, self.int_arg(j)?);
                let x = self.checked_elem(p, n, i, size)?;
                let y = self.checked_elem(p, n, j, size)?;
                let tmp = self.temp(el, "swap")?;
                self.copy(tmp, x, el)?;
                self.copy(x, y, el)?;
                self.copy(y, tmp, el)?;
            }
            ("reverse", []) => self.reverse_elems(p, n, el, size)?,
            ("contains", [needle]) => {
                let np = self.key_arg_of(needle, el)?;
                let res = self.entry_slot(1, "found")?;
                self.store(res, self.llcx.i8_type().const_zero().into())?;
                let eq = self.key_fn(KeyOp::Eq, el);
                self.count_loop(n, |cx, i| {
                    let x = cx.elem_ptr(p, i, size)?;
                    let v = cx
                        .builder
                        .build_call(eq, &[x.into(), np.into()], "")
                        .map_err(e)?
                        .try_as_basic_value()
                        .unwrap_basic()
                        .into_int_value();
                    cx.if_then(v, |cx| {
                        cx.store(res, cx.llcx.i8_type().const_int(1, false).into())
                    })
                })?;
                let d = self.place_ptr(dest)?;
                let v = self
                    .builder
                    .build_load(self.llcx.i8_type(), res, "")
                    .map_err(e)?;
                self.store(d, v)?;
                self.drop_moved(&args[1..])?;
            }
            ("sort" | "sort_unstable", []) => self.sort_own_order(p, n, el, size)?,
            ("sort_desc", []) => {
                let signed = match self.tys.kind(el) {
                    TyKind::Int(IntTy::I128 | IntTy::U128) => None,
                    TyKind::Int(i) => Some(i.signed()),
                    TyKind::Char | TyKind::Bool => Some(false),
                    _ => None,
                };
                match signed {
                    Some(signed)
                        if self.user_cmp_body(el).is_none() && matches!(size, 1 | 2 | 4 | 8) =>
                    {
                        let kind = size * 8 + if signed { 256 } else { 0 };
                        self.rt(
                            "sort_int_desc",
                            &[p.into(), n.into(), self.i64(kind).into()],
                        )?
                    }
                    _ => {
                        let cmp = self.sort_cmp(el);
                        self.rt(
                            "sort_desc",
                            &[p.into(), n.into(), self.i64(size).into(), cmp.into()],
                        )?
                    }
                }
            }
            (
                "sort_by"
                | "sort_unstable_by"
                | "sort_by_key"
                | "sort_unstable_by_key"
                | "sort_by_cached_key",
                [f],
            ) => {
                let by_key = method.contains("key");
                match self.own_order_of(method, f, el, size)? {
                    // A comparator that is the elements' own order or its
                    // reverse (B-2026-11-06-34, `sort_order.rs`).
                    Some(descending) => {
                        self.sort_own_order(p, n, el, size)?;
                        if descending {
                            self.reverse_elems(p, n, el, size)?;
                        }
                    }
                    None => self.sort_with(p, n, size, f, by_key, el)?,
                }
                self.drop_moved(&args[1..])?;
            }
            ("to_vec", []) => self.vec_of_clones(dest, p, n, el)?,
            ("join", [sep]) if is_vec => {
                let (sp, sn) = self.str_parts(sep)?;
                let d = self.place_ptr(dest)?;
                self.rt(
                    "str_join",
                    &[
                        d.into(),
                        p.into(),
                        n.into(),
                        self.i64(size).into(),
                        sp.into(),
                        sn.into(),
                    ],
                )?;
                self.drop_moved(&args[1..])?;
            }
            ("remove", [i]) if is_vec => {
                let i = self.int_arg(i)?;
                let at = self.checked_elem(p, n, i, size)?;
                let d = self.place_ptr(dest)?;
                self.copy(d, at, el)?;
                let rest = self.builder.build_int_sub(n, i, "").map_err(e)?;
                let rest = self
                    .builder
                    .build_int_sub(rest, self.i64(1), "")
                    .map_err(e)?;
                let bytes = self
                    .builder
                    .build_int_mul(rest, self.i64(size), "")
                    .map_err(e)?;
                let next = self.offset(at, size)?;
                self.builder
                    .build_memmove(at, 1, next, 1, bytes)
                    .map_err(e)?;
                let v = self.ref_arg(recv)?;
                let m = self.builder.build_int_sub(n, self.i64(1), "").map_err(e)?;
                self.store(self.offset(v, 8)?, m.into())?;
            }
            ("insert", [i, x]) if is_vec => {
                let i = self.int_arg(i)?;
                let ok = self
                    .builder
                    .build_int_compare(IntPredicate::ULE, i, n, "")
                    .map_err(e)?;
                self.abort_unless(ok, "index out of bounds")?;
                let v = self.ref_arg(recv)?;
                self.reserve_via_copy(v, self.i64(1), self.i64(size))?;
                let buf = self.load_ptr(v)?;
                let at = self.elem_ptr(buf, i, size)?;
                let rest = self.builder.build_int_sub(n, i, "").map_err(e)?;
                let bytes = self
                    .builder
                    .build_int_mul(rest, self.i64(size), "")
                    .map_err(e)?;
                let next = self.offset(at, size)?;
                self.builder
                    .build_memmove(next, 1, at, 1, bytes)
                    .map_err(e)?;
                self.store_operand(at, x)?;
                let m = self.builder.build_int_add(n, self.i64(1), "").map_err(e)?;
                self.store(self.offset(v, 8)?, m.into())?;
            }
            ("clear", []) if is_vec => {
                if self.tys.needs_drop(el) {
                    self.count_loop(n, |cx, i| {
                        let x = cx.elem_ptr(p, i, size)?;
                        cx.call_glue(x, el)
                    })?;
                }
                let v = self.ref_arg(recv)?;
                self.store(self.offset(v, 8)?, self.i64(0).into())?;
            }
            ("extend_from_slice", [other]) if is_vec => {
                let (op, on, _) = self.view_parts(other)?;
                let v = self.ref_arg(recv)?;
                self.reserve_via_copy(v, on, self.i64(size))?;
                let buf = self.load_ptr(v)?;
                let end = self.elem_ptr(buf, n, size)?;
                self.clone_seq(end, op, on, el)?;
                let m = self.builder.build_int_add(n, on, "").map_err(e)?;
                self.store(self.offset(v, 8)?, m.into())?;
            }
            ("extend" | "append", [other]) if is_vec => {
                // The other `Vec`'s elements move over and it is left empty;
                // passed by value it is then dropped (freeing its buffer).
                let mut ot = self.operand_type(other)?;
                let mut q = self.operand_ptr(other)?;
                while let TyKind::Ref(i) | TyKind::MutRef(i) = self.tys.kind(ot) {
                    q = self.load_ptr(q)?;
                    ot = i;
                }
                if !matches!(self.tys.kind(ot), TyKind::Intrinsic(IntrinsicTy::Vec(_))) {
                    return Ok(None);
                }
                let op = self.load_ptr(q)?;
                let on = self.load_i64(self.offset(q, 8)?)?;
                let v = self.ref_arg(recv)?;
                self.reserve_via_copy(v, on, self.i64(size))?;
                let buf = self.load_ptr(v)?;
                let end = self.elem_ptr(buf, n, size)?;
                let bytes = self
                    .builder
                    .build_int_mul(on, self.i64(size), "")
                    .map_err(e)?;
                self.builder.build_memcpy(end, 1, op, 1, bytes).map_err(e)?;
                let m = self.builder.build_int_add(n, on, "").map_err(e)?;
                self.store(self.offset(v, 8)?, m.into())?;
                self.store(self.offset(q, 8)?, self.i64(0).into())?;
                self.drop_moved(&args[1..])?;
            }
            ("chunks" | "windows", [k]) => {
                // Views into the receiver: back to back with the last one
                // shorter, or every run of `k` in a row.
                let k = self.int_arg(k)?;
                let pos = self
                    .builder
                    .build_int_compare(IntPredicate::SGT, k, self.i64(0), "")
                    .map_err(e)?;
                let why = if method == "chunks" {
                    "chunks: size must be positive"
                } else {
                    "windows: size must be positive"
                };
                self.abort_unless(pos, why)?;
                let b = &self.builder;
                let count = if method == "chunks" {
                    let m = b.build_int_add(n, k, "").map_err(e)?;
                    let m = b.build_int_sub(m, self.i64(1), "").map_err(e)?;
                    b.build_int_unsigned_div(m, k, "").map_err(e)?
                } else {
                    let enough = b
                        .build_int_compare(IntPredicate::UGE, n, k, "")
                        .map_err(e)?;
                    let c = b.build_int_sub(n, k, "").map_err(e)?;
                    let c = b.build_int_add(c, self.i64(1), "").map_err(e)?;
                    b.build_select(enough, c, self.i64(0), "")
                        .map_err(e)?
                        .into_int_value()
                };
                let d = self.place_ptr(dest)?;
                self.vec_alloc(d, count, 16)?;
                let buf = self.load_ptr(d)?;
                let chunks = method == "chunks";
                self.count_loop(count, |cx, i| {
                    let b = &cx.builder;
                    let at = if chunks {
                        b.build_int_mul(i, k, "").map_err(e)?
                    } else {
                        i
                    };
                    let left = b.build_int_sub(n, at, "").map_err(e)?;
                    let short = b
                        .build_int_compare(IntPredicate::ULT, left, k, "")
                        .map_err(e)?;
                    let len = b
                        .build_select(short, left, k, "")
                        .map_err(e)?
                        .into_int_value();
                    let start = cx.elem_ptr(p, at, size)?;
                    let slot = cx.elem_ptr(buf, i, 16)?;
                    cx.store(slot, start.into())?;
                    cx.store(cx.offset(slot, 8)?, len.into())
                })?;
            }
            ("binary_search", [x]) => {
                let kp = self.key_arg_of(x, el)?;
                let cmp = self.key_fn(self.own_order(el), el);
                let i = self.rt_int(
                    "bsearch",
                    &[
                        p.into(),
                        n.into(),
                        self.i64(size).into(),
                        cmp.as_global_value().as_pointer_value().into(),
                        kp.into(),
                    ],
                    64,
                )?;
                self.store_opt_int(dest, i)?;
                self.drop_moved(&args[1..])?;
            }
            ("sorted" | "sorted_by" | "sorted_by_key", rest) if is_vec => {
                // A sorted copy: a receiver moved in is sorted where it
                // lands; a borrowed one is cloned first.
                let d = self.place_ptr(dest)?;
                if matches!(recv, Operand::Move(_))
                    && !matches!(self.tys.kind(rt), TyKind::Ref(_) | TyKind::MutRef(_))
                {
                    let q = self.operand_ptr(recv)?;
                    self.copy(d, q, rt)?;
                } else {
                    self.vec_of_clones(dest, p, n, el)?;
                }
                let buf = self.load_ptr(d)?;
                match rest {
                    [] => self.sort_own_order(buf, n, el, size)?,
                    [f] => {
                        self.sort_with(buf, n, size, f, method == "sorted_by_key", el)?;
                    }
                    _ => return Ok(None),
                }
                self.drop_moved(rest)?;
            }
            ("resize", [k, val]) if is_vec => {
                // Cut-off elements drop in order; each new slot holds a
                // clone of the value but the last, which takes it.
                let k = self.int_arg(k)?;
                let neg = self
                    .builder
                    .build_int_compare(IntPredicate::SLT, k, self.i64(0), "")
                    .map_err(e)?;
                let want = self
                    .builder
                    .build_select(neg, self.i64(0), k, "")
                    .map_err(e)?
                    .into_int_value();
                let less = self
                    .builder
                    .build_int_compare(IntPredicate::SLT, want, n, "")
                    .map_err(e)?;
                let from = self
                    .builder
                    .build_select(less, want, n, "")
                    .map_err(e)?
                    .into_int_value();
                if self.tys.needs_drop(el) {
                    let cut = self.builder.build_int_sub(n, from, "").map_err(e)?;
                    self.count_loop(cut, |cx, i| {
                        let j = cx.builder.build_int_add(from, i, "").map_err(e)?;
                        let x = cx.elem_ptr(p, j, size)?;
                        cx.call_glue(x, el)
                    })?;
                }
                let grow = self.builder.build_int_sub(want, from, "").map_err(e)?;
                let v = self.ref_arg(recv)?;
                self.reserve_via_copy(v, grow, self.i64(size))?;
                let buf = self.load_ptr(v)?;
                let vp = self.operand_ptr(val)?;
                // The last new slot takes the value itself, as the
                // interpreter's does, whether or not the element needs a
                // drop: a user `Clone` makes the copies observable
                // (collections.md § Vec `resize`).
                let moved = matches!(val, Operand::Move(_) | Operand::Copy(_));
                let drops_val = matches!(val, Operand::Move(_)) && self.tys.needs_drop(el);
                let clones = if moved {
                    let some = self
                        .builder
                        .build_int_compare(IntPredicate::SGT, grow, self.i64(0), "")
                        .map_err(e)?;
                    let less1 = self
                        .builder
                        .build_int_sub(grow, self.i64(1), "")
                        .map_err(e)?;
                    self.builder
                        .build_select(some, less1, self.i64(0), "")
                        .map_err(e)?
                        .into_int_value()
                } else {
                    grow
                };
                self.count_loop(clones, |cx, i| {
                    let j = cx.builder.build_int_add(from, i, "").map_err(e)?;
                    let x = cx.elem_ptr(buf, j, size)?;
                    cx.clone_into(x, vp, el)
                })?;
                if moved {
                    let none = self.is_zero(grow)?;
                    let last = self.builder.build_int_add(from, clones, "").map_err(e)?;
                    let at = self.elem_ptr(buf, last, size)?;
                    let f = self.cur_fn()?;
                    let (bt, bf, done) = (
                        self.llcx.append_basic_block(f, "resize.drop"),
                        self.llcx.append_basic_block(f, "resize.take"),
                        self.llcx.append_basic_block(f, "resize.done"),
                    );
                    self.builder
                        .build_conditional_branch(none, bt, bf)
                        .map_err(e)?;
                    self.builder.position_at_end(bt);
                    if drops_val {
                        self.call_glue(vp, el)?;
                    }
                    self.builder.build_unconditional_branch(done).map_err(e)?;
                    self.builder.position_at_end(bf);
                    self.copy(at, vp, el)?;
                    self.builder.build_unconditional_branch(done).map_err(e)?;
                    self.builder.position_at_end(done);
                }
                self.store(self.offset(v, 8)?, want.into())?;
            }
            ("split_off", [at]) if is_vec => {
                let at = self.int_arg(at)?;
                let ok = self
                    .builder
                    .build_int_compare(IntPredicate::ULE, at, n, "")
                    .map_err(e)?;
                self.abort_unless(ok, "index out of bounds")?;
                let tail = self.builder.build_int_sub(n, at, "").map_err(e)?;
                let d = self.place_ptr(dest)?;
                self.vec_alloc(d, tail, size)?;
                let nb = self.load_ptr(d)?;
                let from = self.elem_ptr(p, at, size)?;
                let bytes = self
                    .builder
                    .build_int_mul(tail, self.i64(size), "")
                    .map_err(e)?;
                self.builder
                    .build_memcpy(nb, 1, from, 1, bytes)
                    .map_err(e)?;
                let v = self.ref_arg(recv)?;
                self.store(self.offset(v, 8)?, at.into())?;
            }
            ("retain", [f]) if is_vec => {
                // Each rejected element drops right away, in order; the
                // kept ones close up behind them.
                let c = self.callee_by_ref(f)?;
                let w = self.entry_slot(8, "retain.w")?;
                self.store(w, self.i64(0).into())?;
                let keep = self.entry_slot(1, "retain.keep")?;
                self.count_loop(n, |cx, i| {
                    let x = cx.elem_ptr(p, i, size)?;
                    let (arg, el_ref) = cx.elem_ref_arg(x, el, "retain.arg")?;
                    cx.call_callee(&c, keep, &[(arg, el_ref)])?;
                    let k = cx
                        .builder
                        .build_load(cx.llcx.i8_type(), keep, "")
                        .map_err(e)?
                        .into_int_value();
                    let k = cx
                        .builder
                        .build_int_compare(IntPredicate::NE, k, k.get_type().const_zero(), "")
                        .map_err(e)?;
                    let f = cx.cur_fn()?;
                    let (kb, db, next) = (
                        cx.llcx.append_basic_block(f, "retain.keep"),
                        cx.llcx.append_basic_block(f, "retain.drop"),
                        cx.llcx.append_basic_block(f, "retain.next"),
                    );
                    cx.builder.build_conditional_branch(k, kb, db).map_err(e)?;
                    cx.builder.position_at_end(kb);
                    let wi = cx.load_i64(w)?;
                    let y = cx.elem_ptr(p, wi, size)?;
                    let bytes = cx.i64(size);
                    cx.builder.build_memmove(y, 1, x, 1, bytes).map_err(e)?;
                    let wn = cx.builder.build_int_add(wi, cx.i64(1), "").map_err(e)?;
                    cx.store(w, wn.into())?;
                    cx.builder.build_unconditional_branch(next).map_err(e)?;
                    cx.builder.position_at_end(db);
                    if cx.tys.needs_drop(el) {
                        cx.call_glue(x, el)?;
                    }
                    cx.builder.build_unconditional_branch(next).map_err(e)?;
                    cx.builder.position_at_end(next);
                    Ok(())
                })?;
                let v = self.ref_arg(recv)?;
                let wn = self.load_i64(w)?;
                self.store(self.offset(v, 8)?, wn.into())?;
                if !Self::consumes(&c) {
                    self.drop_moved(&args[1..])?;
                }
            }
            ("set_len", [k]) if is_vec => {
                // `unsafe fn set_len`: the length becomes `k` and nothing
                // drops; `VecIntoIter`'s drop forgets the slots it read out.
                let k = self.int_arg(k)?;
                let v = self.ref_arg(recv)?;
                self.store(self.offset(v, 8)?, k.into())?;
            }
            ("truncate", [k]) if is_vec => {
                // The tail drops first to last, as a dying Vec's does.
                let k = self.int_arg(k)?;
                let neg = self
                    .builder
                    .build_int_compare(IntPredicate::SLT, k, self.i64(0), "")
                    .map_err(e)?;
                let k = self
                    .builder
                    .build_select(neg, self.i64(0), k, "")
                    .map_err(e)?
                    .into_int_value();
                let over = self
                    .builder
                    .build_int_compare(IntPredicate::SGT, k, n, "")
                    .map_err(e)?;
                let keep = self
                    .builder
                    .build_select(over, n, k, "")
                    .map_err(e)?
                    .into_int_value();
                if self.tys.needs_drop(el) {
                    let cut = self.builder.build_int_sub(n, keep, "").map_err(e)?;
                    self.count_loop(cut, |cx, i| {
                        let j = cx.builder.build_int_add(keep, i, "").map_err(e)?;
                        let x = cx.elem_ptr(p, j, size)?;
                        cx.call_glue(x, el)
                    })?;
                }
                let v = self.ref_arg(recv)?;
                self.store(self.offset(v, 8)?, keep.into())?;
            }
            ("reserve" | "reserve_exact", [k]) if is_vec => {
                let k = self.int_arg(k)?;
                let pos = self
                    .builder
                    .build_int_compare(IntPredicate::SGT, k, self.i64(0), "")
                    .map_err(e)?;
                let v = self.ref_arg(recv)?;
                self.if_then(pos, |cx| cx.reserve_via_copy(v, k, cx.i64(size)))?;
            }
            ("try_reserve" | "try_reserve_exact", [k]) if is_vec => {
                // A capacity that cannot be represented, or one the
                // allocator refuses, is an `Err` and leaves the vector as
                // it was (B-2026-10-21-28).
                let k = self.int_arg(k)?;
                let pos = self
                    .builder
                    .build_int_compare(IntPredicate::SGT, k, self.i64(0), "")
                    .map_err(e)?;
                let v = self.ref_arg(recv)?;
                let code = self.entry_slot(8, "try.code")?;
                self.store(code, self.i64(u64::MAX).into())?;
                self.if_then(pos, |cx| {
                    let c = cx.try_reserve_header(v, k, cx.i64(size))?;
                    cx.store(code, c.into())
                })?;
                let code = self.load_i64(code)?;
                self.store_alloc_result(dest, code)?;
            }
            ("try_resize", [k, val]) if is_vec => {
                // Growing reserves the difference first: a capacity that
                // cannot be represented, or one the allocator refuses, is
                // an `Err`, the vector unchanged and the fill value
                // dropped (B-2026-10-21-35).
                let k = self.int_arg(k)?;
                let more = self.builder.build_int_sub(k, n, "").map_err(e)?;
                let grows = self
                    .builder
                    .build_int_compare(IntPredicate::SGT, more, self.i64(0), "")
                    .map_err(e)?;
                let v = self.ref_arg(recv)?;
                let code = self.entry_slot(8, "try.code")?;
                self.store(code, self.i64(u64::MAX).into())?;
                self.if_then(grows, |cx| {
                    let c = cx.try_reserve_header(v, more, cx.i64(size))?;
                    cx.store(code, c.into())
                })?;
                let code = self.load_i64(code)?;
                let failed = self
                    .builder
                    .build_int_compare(IntPredicate::NE, code, self.i64(u64::MAX), "")
                    .map_err(e)?;
                let f = self.cur_fn()?;
                let (fail, go, done) = (
                    self.llcx.append_basic_block(f, "resize.fail"),
                    self.llcx.append_basic_block(f, "resize.go"),
                    self.llcx.append_basic_block(f, "resize.done"),
                );
                self.builder
                    .build_conditional_branch(failed, fail, go)
                    .map_err(e)?;
                self.builder.position_at_end(fail);
                if matches!(val, Operand::Move(_)) && self.tys.needs_drop(el) {
                    let vp = self.operand_ptr(val)?;
                    self.call_glue(vp, el)?;
                }
                self.builder.build_unconditional_branch(done).map_err(e)?;
                self.builder.position_at_end(go);
                let ok = self.variant_of(dty, "Ok")?;
                let pt = self
                    .tys
                    .field_ty(dty, Some(ok), 0)
                    .ok_or("a try_resize result without an Ok payload")?;
                let payload = dest
                    .project(crate::mir::ProjElem::Downcast(crate::mir::VariantIdx(ok)))
                    .field(0, pt);
                self.seq_native(base, "resize", args, &payload)?;
                self.builder.build_unconditional_branch(done).map_err(e)?;
                self.builder.position_at_end(done);
                self.store_alloc_result(dest, code)?;
            }
            ("capacity", []) if is_vec => {
                // At least the length: a borrowed literal has capacity 0.
                let v = self.ref_arg(recv)?;
                let cap = self.load_i64(self.offset(v, 16)?)?;
                let more = self
                    .builder
                    .build_int_compare(IntPredicate::UGT, cap, n, "")
                    .map_err(e)?;
                let c = self
                    .builder
                    .build_select(more, cap, n, "")
                    .map_err(e)?
                    .into_int_value();
                self.store_int_as(dest, c, false)?;
            }
            ("shrink_to_fit", []) if is_vec => {}
            ("is_sorted", []) => {
                let cmp = self.key_fn(self.own_order(el), el);
                let res = self.entry_slot(1, "sorted")?;
                self.store(res, self.llcx.i8_type().const_int(1, false).into())?;
                let pairs = self.builder.build_int_sub(n, self.i64(1), "").map_err(e)?;
                let some = self
                    .builder
                    .build_int_compare(IntPredicate::SGT, pairs, self.i64(0), "")
                    .map_err(e)?;
                let pairs = self
                    .builder
                    .build_select(some, pairs, self.i64(0), "")
                    .map_err(e)?
                    .into_int_value();
                self.count_loop(pairs, |cx, i| {
                    let x = cx.elem_ptr(p, i, size)?;
                    let y = cx.offset(x, size)?;
                    let o = cx
                        .builder
                        .build_call(cmp, &[x.into(), y.into()], "")
                        .map_err(e)?
                        .try_as_basic_value()
                        .unwrap_basic()
                        .into_int_value();
                    let gt = cx
                        .builder
                        .build_int_compare(IntPredicate::SGT, o, o.get_type().const_zero(), "")
                        .map_err(e)?;
                    cx.if_then(gt, |cx| {
                        cx.store(res, cx.llcx.i8_type().const_zero().into())
                    })
                })?;
                let d = self.place_ptr(dest)?;
                let v = self
                    .builder
                    .build_load(self.llcx.i8_type(), res, "")
                    .map_err(e)?;
                self.store(d, v)?;
            }
            ("dedup", []) if is_vec => {
                // A run of equal elements keeps its first; the rest drop in
                // order.
                let eq = self.key_fn(KeyOp::Eq, el);
                let w = self.entry_slot(8, "kept")?;
                self.store(w, self.i64(0).into())?;
                self.count_loop(n, |cx, i| {
                    let k = cx.load_i64(w)?;
                    let x = cx.elem_ptr(p, i, size)?;
                    let first = cx.is_zero(k)?;
                    let dup = cx.entry_slot(1, "dup")?;
                    cx.store(dup, cx.llcx.i8_type().const_zero().into())?;
                    let not_first = cx.builder.build_not(first, "").map_err(e)?;
                    cx.if_then(not_first, |cx| {
                        let km = cx.builder.build_int_sub(k, cx.i64(1), "").map_err(e)?;
                        let last = cx.elem_ptr(p, km, size)?;
                        let same = cx
                            .builder
                            .build_call(eq, &[last.into(), x.into()], "")
                            .map_err(e)?
                            .try_as_basic_value()
                            .unwrap_basic()
                            .into_int_value();
                        let same = cx
                            .builder
                            .build_int_z_extend(same, cx.llcx.i8_type(), "")
                            .map_err(e)?;
                        cx.store(dup, same.into())
                    })?;
                    let d = cx
                        .builder
                        .build_load(cx.llcx.i8_type(), dup, "")
                        .map_err(e)?
                        .into_int_value();
                    let is_dup = cx
                        .builder
                        .build_int_compare(IntPredicate::NE, d, d.get_type().const_zero(), "")
                        .map_err(e)?;
                    let f = cx.cur_fn()?;
                    let drop_bb = cx.llcx.append_basic_block(f, "dedup.drop");
                    let keep_bb = cx.llcx.append_basic_block(f, "dedup.keep");
                    let next = cx.llcx.append_basic_block(f, "dedup.next");
                    cx.builder
                        .build_conditional_branch(is_dup, drop_bb, keep_bb)
                        .map_err(e)?;
                    cx.builder.position_at_end(drop_bb);
                    if cx.tys.needs_drop(el) {
                        cx.call_glue(x, el)?;
                    }
                    cx.builder.build_unconditional_branch(next).map_err(e)?;
                    cx.builder.position_at_end(keep_bb);
                    let at = cx.elem_ptr(p, k, size)?;
                    cx.copy(at, x, el)?;
                    let k1 = cx.builder.build_int_add(k, cx.i64(1), "").map_err(e)?;
                    cx.store(w, k1.into())?;
                    cx.builder.build_unconditional_branch(next).map_err(e)?;
                    cx.builder.position_at_end(next);
                    Ok(())
                })?;
                let v = self.ref_arg(recv)?;
                let k = self.load_i64(w)?;
                self.store(self.offset(v, 8)?, k.into())?;
            }
            // `unsafe { xs.get_unchecked(i) }`: the caller ensures
            // `i < len` (design.md § Bounds checks and get_unchecked), so
            // nothing is checked (B-2026-10-31-45).
            ("get_unchecked", [i]) => {
                let i = self.int_arg(i)?;
                let at = self.elem_ptr(p, i, size)?;
                let d = self.place_ptr(dest)?;
                if matches!(self.tys.kind(dty), TyKind::Ref(_) | TyKind::MutRef(_)) {
                    self.store_ref_as(d, at, el, dty)?;
                } else {
                    self.clone_into(d, at, dty)?;
                }
            }
            _ => return Ok(None),
        }
        let _ = base;
        Ok(Some(()))
    }

    /// `Vec.from_fn(n, f)`: a `Vec` of `f(0)`, ..., `f(n - 1)`.
    pub(super) fn vec_from_fn(&mut self, args: &[Operand], dest: &Place) -> R<()> {
        let dty = self.place_type(dest)?;
        let TyKind::Intrinsic(IntrinsicTy::Vec(el)) = self.tys.kind(dty) else {
            return Err("Vec.from_fn builds a non-Vec".into());
        };
        let size = self.layout(el)?.size;
        let k = self.int_arg(&args[0])?;
        let neg = self
            .builder
            .build_int_compare(IntPredicate::SLT, k, self.i64(0), "")
            .map_err(e)?;
        let n = self
            .builder
            .build_select(neg, self.i64(0), k, "")
            .map_err(e)?
            .into_int_value();
        let c = self.callee_by_ref(&args[1])?;
        let d = self.place_ptr(dest)?;
        self.vec_alloc(d, n, size)?;
        let buf = self.load_ptr(d)?;
        let i64t = self.tys.intern(TyKind::Int(crate::mir::IntTy::I64));
        let arg = self.entry_slot(8, "from_fn.i")?;
        // The closure's result as it returns it: an integer literal body
        // (`|i| 7`) returns an `i64` for a `Vec[i32]`, cast into the slot.
        let rt = self.callee_ret(&c)?;
        let cast = rt != el && self.widens(rt, el);
        let tmp = if cast {
            Some(self.temp(rt, "from_fn.x")?)
        } else {
            None
        };
        self.count_loop(n, |cx, i| {
            cx.store(arg, i.into())?;
            let x = cx.elem_ptr(buf, i, size)?;
            match tmp {
                Some(t) => {
                    cx.call_callee(&c, t, &[(arg, i64t)])?;
                    cx.widen_into(x, t, rt, el)
                }
                None => cx.call_callee(&c, x, &[(arg, i64t)]),
            }
        })?;
        if !Self::consumes(&c) {
            self.drop_moved(&args[1..])?;
        }
        Ok(())
    }

    /// `Array.from_fn(n, f)`: `f(i)` written into slot `i` of the array at
    /// `dest`, whose length `n` must be (B-2026-10-21-30).
    pub(super) fn array_from_fn(&mut self, args: &[Operand], dest: &Place) -> R<()> {
        let dty = self.place_type(dest)?;
        let TyKind::Array(el, len) = self.tys.kind(dty) else {
            return Err("Array.from_fn builds a non-Array".into());
        };
        let size = self.layout(el)?.size;
        let k = self.int_arg(&args[0])?;
        let n = self.i64(len);
        let ok = self
            .builder
            .build_int_compare(IntPredicate::EQ, k, n, "")
            .map_err(e)?;
        self.abort_unless(ok, "Array.from_fn: n is not the array's length")?;
        let c = self.callee_by_ref(&args[1])?;
        let d = self.place_ptr(dest)?;
        let i64t = self.tys.intern(TyKind::Int(crate::mir::IntTy::I64));
        let arg = self.entry_slot(8, "from_fn.i")?;
        let rt = self.callee_ret(&c)?;
        let cast = rt != el && self.widens(rt, el);
        let tmp = if cast {
            Some(self.temp(rt, "from_fn.x")?)
        } else {
            None
        };
        self.count_loop(n, |cx, i| {
            cx.store(arg, i.into())?;
            let x = cx.elem_ptr(d, i, size)?;
            match tmp {
                Some(t) => {
                    cx.call_callee(&c, t, &[(arg, i64t)])?;
                    cx.widen_into(x, t, rt, el)
                }
                None => cx.call_callee(&c, x, &[(arg, i64t)]),
            }
        })?;
        if !Self::consumes(&c) {
            self.drop_moved(&args[1..])?;
        }
        Ok(())
    }

    /// A new `Vec` at `dest` of clones of `n` elements of `el` from `p`.
    pub(super) fn vec_of_clones(
        &mut self,
        dest: &Place,
        p: PointerValue<'ctx>,
        n: IntValue<'ctx>,
        el: Ty,
    ) -> R<()> {
        let size = self.layout(el)?.size;
        let d = self.place_ptr(dest)?;
        self.vec_alloc(d, n, size)?;
        let buf = self.load_ptr(d)?;
        self.clone_seq(buf, p, n, el)
    }

    /// Clones `n` elements of `el` from `src` into `dst`.
    fn clone_seq(
        &mut self,
        dst: PointerValue<'ctx>,
        src: PointerValue<'ctx>,
        n: IntValue<'ctx>,
        el: Ty,
    ) -> R<()> {
        let size = self.layout(el)?.size;
        // A trivially copied element clones as one block
        // (B-2026-12-02-219).
        if !self.tys.needs_drop(el) {
            let bytes = self
                .builder
                .build_int_mul(n, self.i64(size), "")
                .map_err(e)?;
            return self
                .builder
                .build_memcpy(dst, 1, src, 1, bytes)
                .map(|_| ())
                .map_err(e);
        }
        self.count_loop(n, |cx, i| {
            let d = cx.elem_ptr(dst, i, size)?;
            let s = cx.elem_ptr(src, i, size)?;
            cx.clone_into(d, s, el)
        })
    }

    /// Where a needle's bytes are, in the layout of `el`.
    fn key_arg_of(&mut self, a: &Operand, el: Ty) -> R<PointerValue<'ctx>> {
        let mut t = self.operand_type(a)?;
        let mut p = self.operand_ptr(a)?;
        while t != el {
            match self.tys.kind(t) {
                TyKind::Ref(i) | TyKind::MutRef(i) => {
                    if matches!(self.tys.kind(t), TyKind::Ref(_))
                        && matches!(self.tys.kind(i), TyKind::Str | TyKind::Slice(_))
                    {
                        break;
                    }
                    p = self.load_ptr(p)?;
                    t = i;
                }
                _ => break,
            }
        }
        Ok(p)
    }
}

impl<'ctx> Cx<'ctx, '_> {
    /// `x.max(y)` or `x.min(y)` on floats (`method` names which): `y` when
    /// `x` is NaN or `y` is past `x`, else `x`, so a tie, `0.0` against
    /// `-0.0` included, keeps `x` and a NaN yields the other operand
    /// (library/core-types.md § min, max and clamp; B-2026-12-03-27).
    /// `llvm.maxnum` and `llvm.minnum` leave a zero's sign to the target
    /// and the folder, which answered differently by opt level.
    pub(super) fn float_min_max(
        &self,
        method: &str,
        x: inkwell::values::FloatValue<'ctx>,
        y: inkwell::values::FloatValue<'ctx>,
    ) -> R<inkwell::values::FloatValue<'ctx>> {
        use inkwell::FloatPredicate::{OGT, OLT, UNO};
        let b = &self.builder;
        let nan = b.build_float_compare(UNO, x, x, "").map_err(e)?;
        let past = b
            .build_float_compare(if method == "max" { OLT } else { OGT }, x, y, "")
            .map_err(e)?;
        let take = b.build_or(nan, past, "").map_err(e)?;
        Ok(b.build_select(take, y, x, "")
            .map_err(e)?
            .into_float_value())
    }

    /// `llvm.<name>` over the float type of `v`.
    pub(super) fn float_intrinsic(
        &self,
        name: &str,
        args: &[inkwell::values::FloatValue<'ctx>],
    ) -> R<inkwell::values::FloatValue<'ctx>> {
        let ft = args[0].get_type();
        let i = inkwell::intrinsics::Intrinsic::find(&format!("llvm.{name}"))
            .ok_or_else(|| format!("no intrinsic llvm.{name}"))?;
        let f = i
            .get_declaration(&self.module, &[ft.into()])
            .ok_or_else(|| format!("llvm.{name} has no declaration"))?;
        let vals: Vec<BasicMetadataValueEnum> = args.iter().map(|a| (*a).into()).collect();
        Ok(self
            .builder
            .build_call(f, &vals, "")
            .map_err(e)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_float_value())
    }

    /// Weights the conditional branch `br` toward its first target, as
    /// `len_utf8`'s ASCII test is: block placement then lays the second
    /// target out of line, so the likely path falls through rather than
    /// jumping over it (B-2026-11-15-2: a `chars()` walk's ASCII char took
    /// a jump over the runtime call on every char).
    pub(super) fn likely_first(&self, br: inkwell::values::InstructionValue<'ctx>) -> R<()> {
        let i32t = self.llcx.i32_type();
        let weights = self.llcx.metadata_node(&[
            self.llcx.metadata_string("branch_weights").into(),
            i32t.const_int(2000, false).into(),
            i32t.const_int(1, false).into(),
        ]);
        br.set_metadata(weights, self.llcx.get_kind_id("prof"))
            .map_err(|_| "branch weights".to_string())
    }

    /// The UTF-8 width of char `c`, as an `i64`. ASCII takes a branch of
    /// its own, weighted as the likely one, rather than joining the
    /// select chain: `StrChars.next` steps `pos` by this width, and as
    /// selects the chain runs on every char of a loop over `chars()` even
    /// when the char came from the in-line ASCII path. The weights keep
    /// SimplifyCFG from folding the branch back into selects.
    fn len_utf8(&mut self, c: IntValue<'ctx>) -> R<IntValue<'ctx>> {
        let f = self.cur_fn()?;
        let from = self
            .builder
            .get_insert_block()
            .ok_or("the builder is not in a block")?;
        let (wide, done) = (
            self.llcx.append_basic_block(f, "utf8.wide"),
            self.llcx.append_basic_block(f, "utf8.done"),
        );
        let ct = c.get_type();
        let ascii = self
            .builder
            .build_int_compare(IntPredicate::ULT, c, ct.const_int(0x80, false), "")
            .map_err(e)?;
        let br = self
            .builder
            .build_conditional_branch(ascii, done, wide)
            .map_err(e)?;
        let i32t = self.llcx.i32_type();
        let weights = self.llcx.metadata_node(&[
            self.llcx.metadata_string("branch_weights").into(),
            i32t.const_int(2000, false).into(),
            i32t.const_int(1, false).into(),
        ]);
        br.set_metadata(weights, self.llcx.get_kind_id("prof"))
            .map_err(|_| "branch weights".to_string())?;
        self.builder.position_at_end(wide);
        let mut n = self.i64(4);
        for (lim, k) in [(0x10000u64, 3u64), (0x800, 2)] {
            let lt = self
                .builder
                .build_int_compare(IntPredicate::ULT, c, ct.const_int(lim, false), "")
                .map_err(e)?;
            n = self
                .builder
                .build_select(lt, self.i64(k), n, "")
                .map_err(e)?
                .into_int_value();
        }
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(done);
        let phi = self
            .builder
            .build_phi(self.llcx.i64_type(), "utf8.len")
            .map_err(e)?;
        phi.add_incoming(&[(&self.i64(1), from), (&n, wide)]);
        Ok(phi.as_basic_value().into_int_value())
    }

    /// The methods of a number or a char by value (`abs`, `max`, `min`,
    /// `signum`, the wrapping operations, the float roundings, and
    /// `len_utf8`), or `None` for one not lowered here.
    pub(super) fn scalar_native(
        &mut self,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let Some(first) = args.first() else {
            return Ok(None);
        };
        let t = self.operand_type(first)?;
        if self.narrow_float(t).is_some() {
            return Ok(None);
        }
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            let at = self.operand_type(a)?;
            if at == t {
                vals.push(self.operand_scalar(a)?);
                continue;
            }
            // An unsuffixed literal argument typed `i64` or `f64`
            // (`x.wrapping_add(1)` on an `i32`) is the receiver's number,
            // and so is a narrower integer the typechecker widened
            // implicitly (`n.min(v[0])`, an `i64` and an `i32`), which MIR
            // hands over at its own width. B-2026-11-18-6.
            match (self.tys.kind(at), self.tys.kind(t), a) {
                (TyKind::Int(from), TyKind::Int(to), _)
                    if from.bits() < to.bits() && (to.signed() || !from.signed()) =>
                {
                    let v = self.operand_scalar(a)?.into_int_value();
                    let to = vals[0].into_int_value().get_type();
                    let v = self
                        .builder
                        .build_int_cast_sign_flag(v, to, from.signed(), "")
                        .map_err(e)?;
                    vals.push(v.into());
                }
                (TyKind::Int(from), TyKind::Int(_), Operand::Const(_)) => {
                    let v = self.operand_scalar(a)?.into_int_value();
                    let to = vals[0].into_int_value().get_type();
                    let v = self
                        .builder
                        .build_int_cast_sign_flag(v, to, from.signed(), "")
                        .map_err(e)?;
                    vals.push(v.into());
                }
                (TyKind::Float(_), TyKind::Float(_), Operand::Const(_)) => {
                    let v = self.operand_scalar(a)?.into_float_value();
                    let to = vals[0].into_float_value().get_type();
                    let v = self.builder.build_float_cast(v, to, "").map_err(e)?;
                    vals.push(v.into());
                }
                (TyKind::Int(from), TyKind::Float(_), Operand::Const(_)) => {
                    let v = self.operand_scalar(a)?.into_int_value();
                    let to = vals[0].into_float_value().get_type();
                    let v = if from.signed() {
                        self.builder.build_signed_int_to_float(v, to, "")
                    } else {
                        self.builder.build_unsigned_int_to_float(v, to, "")
                    }
                    .map_err(e)?;
                    vals.push(v.into());
                }
                _ => return Ok(None),
            }
        }
        let b = &self.builder;
        let v: inkwell::values::BasicValueEnum = match (self.tys.kind(t), method, vals.as_slice()) {
            (TyKind::Char, "len_utf8", [c]) => {
                let n = self.len_utf8(c.into_int_value())?;
                let it = self.llvm_ty(self.place_type(dest)?)?.into_int_type();
                self.builder
                    .build_int_cast_sign_flag(n, it, false, "")
                    .map_err(e)?
                    .into()
            }
            (TyKind::Int(it), "abs", [x]) => {
                let x = x.into_int_value();
                if it.signed() {
                    // `0 - x` overflows exactly at the type's minimum, the
                    // one value with no absolute value: one negation and
                    // its flag (`neg; jo`), not a compare to the minimum
                    // and a negation.
                    let z = x.get_type().const_zero();
                    let (nx, o) = self.with_overflow("sub", true, z, x)?;
                    let ok = self.builder.build_not(o, "").map_err(e)?;
                    self.abort_unless(ok, "integer overflow")?;
                    let b = &self.builder;
                    let neg = b
                        .build_int_compare(IntPredicate::SLT, x, z, "")
                        .map_err(e)?;
                    b.build_select(neg, nx, x, "").map_err(e)?
                } else {
                    x.into()
                }
            }
            (TyKind::Int(it), "signum", [x]) => {
                let x = x.into_int_value();
                let z = x.get_type().const_zero();
                let (lp, gp) = if it.signed() {
                    (IntPredicate::SLT, IntPredicate::SGT)
                } else {
                    (IntPredicate::ULT, IntPredicate::UGT)
                };
                let lt = b.build_int_compare(lp, x, z, "").map_err(e)?;
                let gt = b.build_int_compare(gp, x, z, "").map_err(e)?;
                let g = b.build_int_z_extend(gt, x.get_type(), "").map_err(e)?;
                let l = b.build_int_z_extend(lt, x.get_type(), "").map_err(e)?;
                b.build_int_sub(g, l, "").map_err(e)?.into()
            }
            (TyKind::Int(it), "max" | "min", [x, y]) => {
                let (x, y) = (x.into_int_value(), y.into_int_value());
                let p = match (method, it.signed()) {
                    ("max", true) => IntPredicate::SGT,
                    ("max", false) => IntPredicate::UGT,
                    (_, true) => IntPredicate::SLT,
                    _ => IntPredicate::ULT,
                };
                let c = b.build_int_compare(p, x, y, "").map_err(e)?;
                b.build_select(c, x, y, "").map_err(e)?
            }
            (TyKind::Int(_), "wrapping_add" | "wrapping_sub" | "wrapping_mul", [x, y]) => {
                let (x, y) = (x.into_int_value(), y.into_int_value());
                match method {
                    "wrapping_add" => b.build_int_add(x, y, ""),
                    "wrapping_sub" => b.build_int_sub(x, y, ""),
                    _ => b.build_int_mul(x, y, ""),
                }
                .map_err(e)?
                .into()
            }
            (TyKind::Float(_), "abs" | "sqrt" | "floor" | "ceil" | "round", [x]) => {
                let name = if method == "abs" { "fabs" } else { method };
                self.float_intrinsic(name, &[x.into_float_value()])?.into()
            }
            (TyKind::Float(_), "max" | "min", [x, y]) => self
                .float_min_max(method, x.into_float_value(), y.into_float_value())?
                .into(),
            _ => return Ok(None),
        };
        let d = self.place_ptr(dest)?;
        self.store(d, v)?;
        Ok(Some(()))
    }
}

/// runtime/src/mir.rs's `min_first_cap`: the elements of `size` bytes a
/// Vec's first block holds.
fn min_first_cap(size: u64) -> u64 {
    match size {
        0..=1 => 8,
        2..=1024 => 4,
        _ => 1,
    }
}
