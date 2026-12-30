//! Number and char methods beyond [`Cx::scalar_native`], as the
//! interpreter answers them (`src/mir/interp.rs`): char classes and case
//! mappings through Rust's own (`karac_mir_char`), bit counts, `pow`,
//! `parse`, float bit patterns and the libm functions; and the in-place
//! moves `Option.take` / `Option.replace` and `mem.replace`.

use inkwell::values::{BasicMetadataValueEnum, BasicValueEnum, FloatValue, IntValue};
use inkwell::IntPredicate;

use super::{Cx, R};
use crate::mir::ty::{FloatTy, IntTy};
use crate::mir::{Operand, Place, Ty, TyKind};

/// The char methods `karac_mir_char` answers, in its order
/// (`runtime/src/mir.rs`, `CHAR_OPS`, which must match).
const CHAR_OPS: &[&str] = &[
    "is_alphabetic",
    "is_numeric",
    "is_alphanumeric",
    "is_uppercase",
    "is_lowercase",
    "is_whitespace",
    "is_ascii",
    "is_ascii_digit",
    "is_ascii_alphabetic",
    "is_ascii_alphanumeric",
    "is_ascii_uppercase",
    "is_ascii_lowercase",
    "is_ascii_punctuation",
    "is_ascii_whitespace",
    "is_ascii_hexdigit",
    "to_lowercase",
    "to_uppercase",
    "to_ascii_lowercase",
    "to_ascii_uppercase",
    "is_digit",
    "to_digit",
    "from_digit",
];

fn e<T: ToString>(x: T) -> String {
    x.to_string()
}

impl<'ctx> Cx<'ctx, '_> {
    /// `f16` / `bf16`, which are held as their bits and computed through
    /// `f32`.
    pub(super) fn narrow_float(&self, ty: Ty) -> Option<FloatTy> {
        match self.tys.kind(ty) {
            TyKind::Float(f @ (FloatTy::F16 | FloatTy::BF16)) => Some(f),
            _ => None,
        }
    }

    /// The `f32` the narrow float bits `v` stand for.
    pub(super) fn widen_bits(&self, v: IntValue<'ctx>, ft: FloatTy) -> R<FloatValue<'ctx>> {
        let f32t = self.llcx.f32_type();
        if ft == FloatTy::BF16 {
            let b = &self.builder;
            let w = b
                .build_int_z_extend(v, self.llcx.i32_type(), "")
                .map_err(e)?;
            let w = b
                .build_left_shift(w, self.llcx.i32_type().const_int(16, false), "")
                .map_err(e)?;
            return Ok(b.build_bit_cast(w, f32t, "").map_err(e)?.into_float_value());
        }
        let f = self.extern_fn(
            "karac_mir_f16_to",
            f32t.fn_type(&[self.llcx.i16_type().into()], false),
        );
        Ok(self
            .builder
            .build_call(f, &[v.into()], "")
            .map_err(e)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_float_value())
    }

    /// The `f32` `x` rounded to the narrow float `ft`, as its bits.
    pub(super) fn narrow_bits(&self, x: FloatValue<'ctx>, ft: FloatTy) -> R<IntValue<'ctx>> {
        let f32t = self.llcx.f32_type();
        let x = self.builder.build_float_cast(x, f32t, "").map_err(e)?;
        let name = if ft == FloatTy::BF16 {
            "karac_mir_bf16_from"
        } else {
            "karac_mir_f16_from"
        };
        let f = self.extern_fn(name, self.llcx.i16_type().fn_type(&[f32t.into()], false));
        Ok(self
            .builder
            .build_call(f, &[x.into()], "")
            .map_err(e)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_int_value())
    }

    /// The float value `v` of type `ty`, a narrow one widened to `f32`.
    pub(super) fn float_of(&self, v: BasicValueEnum<'ctx>, ty: Ty) -> R<FloatValue<'ctx>> {
        match self.narrow_float(ty) {
            Some(ft) => self.widen_bits(v.into_int_value(), ft),
            None => Ok(v.into_float_value()),
        }
    }

    /// Writes `Some(v)` at `dest` (an `Option` of an integer or `char`)
    /// when the `i64` `v` is non-negative, else `None`.
    pub(super) fn store_opt_int(&mut self, dest: &Place, v: IntValue<'ctx>) -> R<()> {
        let dty = self.place_type(dest)?;
        let d = self.place_ptr(dest)?;
        let (some, none) = self.option_variants(dty)?;
        self.store_tag(d, dty, none)?;
        let ok = self
            .builder
            .build_int_compare(IntPredicate::SGE, v, self.i64(0), "")
            .map_err(e)?;
        let pt = self
            .tys
            .field_ty(dty, Some(some), 0)
            .ok_or("an option without a payload")?;
        let q = self.offset(d, self.field_offset(dty, Some(some), 0)?)?;
        let it = self.llvm_ty(pt)?.into_int_type();
        self.if_then(ok, |cx| {
            cx.store_tag(d, dty, some)?;
            let n = cx
                .builder
                .build_int_truncate_or_bit_cast(v, it, "")
                .map_err(e)?;
            cx.store(q, n.into())
        })
    }

    /// The methods of this file, or `None` for one not lowered here.
    pub(super) fn num_native(
        &mut self,
        base: &str,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        match (base, method) {
            ("mem", "replace") => return self.mem_replace(args, dest),
            ("Option", "take" | "replace") => return self.option_take(method, args, dest),
            ("char", "try_from") => return self.char_try_from(args, dest),
            ("char", "from_digit") => return self.char_from_digit(args, dest),
            ("mem", "swap") => return self.mem_swap(args),
            (t, "try_from") if crate::numeric_conv::is_int_target(t) => {
                return self.int_try_from(t, args, dest)
            }
            (t, "from") if crate::numeric_conv::is_int_target(t) && args.len() == 1 => {
                // A widening conversion (`i64.from(x)`), as the source's sign
                // extends it.
                let at = self.operand_type(&args[0])?;
                let signed = matches!(self.tys.kind(at), TyKind::Int(it) if it.signed());
                if !matches!(
                    self.tys.kind(at),
                    TyKind::Int(_) | TyKind::Bool | TyKind::Char
                ) {
                    return Ok(None);
                }
                let v = self.operand_scalar(&args[0])?.into_int_value();
                self.store_int_as(dest, v, signed)?;
                return Ok(Some(()));
            }
            (_, "parse" | "from_str_radix") => return self.parse_num(base, method, args, dest),
            (t, "checked_from") if crate::numeric_conv::is_int_target(t) => {
                return self.checked_from(t, args, dest)
            }
            (t, "from_ne_bytes" | "from_le_bytes" | "from_be_bytes")
                if crate::numeric_conv::is_int_target(t) =>
            {
                return self.int_from_bytes(method, args, dest)
            }
            _ => {}
        }
        if method == "eq_ignore_ascii_case" {
            return self.eq_ignore_ascii_case(args, dest);
        }
        let Some(first) = args.first() else {
            return Ok(None);
        };
        let t = self.operand_type(first)?;
        match self.tys.kind(t) {
            TyKind::Char => self.char_op(method, args, dest, false),
            TyKind::Int(it)
                if matches!(
                    method,
                    "is_ascii_digit"
                        | "is_ascii_alphabetic"
                        | "is_ascii_alphanumeric"
                        | "is_ascii_uppercase"
                        | "is_ascii_lowercase"
                        | "is_ascii_punctuation"
                        | "is_ascii_whitespace"
                        | "is_ascii_hexdigit"
                        | "to_ascii_lowercase"
                        | "to_ascii_uppercase"
                ) =>
            {
                let _ = it;
                self.char_op(method, args, dest, true)
            }
            TyKind::Int(it) => self.int_op(it, method, args, dest),
            TyKind::Float(ft) => self.float_op(ft, method, args, dest),
            _ => Ok(None),
        }
    }

    /// `a.eq_ignore_ascii_case(b)` of two chars or two bytes, in line: each
    /// side is mapped to lower case when it is `A`..`Z` (`| 32`), then the
    /// two are compared (B-2026-11-14-9).
    fn eq_ignore_ascii_case(&mut self, args: &[Operand], dest: &Place) -> R<Option<()>> {
        let [x, y] = args else {
            return Ok(None);
        };
        let t = self.operand_type(x)?;
        if !matches!(self.tys.kind(t), TyKind::Char | TyKind::Int(_)) {
            return Ok(None);
        }
        let mut lowered = Vec::with_capacity(2);
        for op in [x, y] {
            let v = self.operand_scalar(op)?.into_int_value();
            let b = &self.builder;
            let v = b
                .build_int_cast_sign_flag(v, self.llcx.i64_type(), false, "")
                .map_err(e)?;
            let off = b.build_int_sub(v, self.i64(65), "").map_err(e)?;
            let upper = b
                .build_int_compare(IntPredicate::ULT, off, self.i64(26), "")
                .map_err(e)?;
            let down = b.build_or(v, self.i64(32), "").map_err(e)?;
            lowered.push(
                b.build_select(upper, down, v, "")
                    .map_err(e)?
                    .into_int_value(),
            );
        }
        let same = self
            .builder
            .build_int_compare(IntPredicate::EQ, lowered[0], lowered[1], "")
            .map_err(e)?;
        self.store_bool(dest, same)?;
        Ok(Some(()))
    }

    /// A char method through `karac_mir_char`; `byte` reads an integer
    /// receiver as a byte.
    fn char_op(
        &mut self,
        method: &str,
        args: &[Operand],
        dest: &Place,
        byte: bool,
    ) -> R<Option<()>> {
        let Some(k) = CHAR_OPS.iter().position(|m| *m == method) else {
            return Ok(None);
        };
        let radix = matches!(method, "is_digit" | "to_digit");
        if args.len() != 1 + usize::from(radix) {
            return Ok(None);
        }
        let ct = self.operand_type(&args[0])?;
        let c = self.operand_scalar(&args[0])?.into_int_value();
        let signed = matches!(self.tys.kind(ct), TyKind::Int(it) if it.signed());
        let c = self
            .builder
            .build_int_cast_sign_flag(c, self.llcx.i64_type(), signed, "")
            .map_err(e)?;
        let r = if radix {
            self.int_arg(&args[1])?
        } else {
            self.i64(0)
        };
        let op = self
            .llcx
            .i32_type()
            .const_int(k as u64 | if byte { 0x100 } else { 0 }, false);
        // The ASCII classes and case maps are range tests, computed in line
        // (B-2026-10-13-31); the Unicode ones are in line below 128 only.
        // `to_digit` and `is_digit` of a char are in line for a radix in
        // 2..=36 (kata 1058, B-2026-11-06-33).
        let v = if radix && !byte {
            self.digit_in_line(method, c, r, op)?
        } else {
            match self.ascii_char(method, c, byte)? {
                Some((a, true)) => a,
                Some((a, false)) => {
                    let here = self.builder.get_insert_block().ok_or("no block")?;
                    let f = self.cur_fn()?;
                    let wide = self.llcx.append_basic_block(f, "char.wide");
                    let done = self.llcx.append_basic_block(f, "char.done");
                    let ascii = self
                        .builder
                        .build_int_compare(IntPredicate::ULT, c, self.i64(128), "")
                        .map_err(e)?;
                    self.builder
                        .build_conditional_branch(ascii, done, wide)
                        .map_err(e)?;
                    self.builder.position_at_end(wide);
                    let w = self.rt_int("char", &[op.into(), c.into(), r.into()], 64)?;
                    let wide_end = self.builder.get_insert_block().ok_or("no block")?;
                    self.builder.build_unconditional_branch(done).map_err(e)?;
                    self.builder.position_at_end(done);
                    let phi = self
                        .builder
                        .build_phi(self.llcx.i64_type(), "")
                        .map_err(e)?;
                    phi.add_incoming(&[(&a, here), (&w, wide_end)]);
                    phi.as_basic_value().into_int_value()
                }
                None => self.rt_int("char", &[op.into(), c.into(), r.into()], 64)?,
            }
        };
        if radix {
            // The runtime set the panic's message for a radix outside 2..=36.
            let min = self.i64(i64::MIN as u64);
            let ok = self
                .builder
                .build_int_compare(IntPredicate::NE, v, min, "")
                .map_err(e)?;
            self.abort_unless(ok, "explicit panic")?;
        }
        let dty = self.place_type(dest)?;
        match method {
            "to_digit" => self.store_opt_int(dest, v)?,
            m if m.starts_with("to_") => {
                let it = self.llvm_ty(dty)?.into_int_type();
                let c = self
                    .builder
                    .build_int_truncate_or_bit_cast(v, it, "")
                    .map_err(e)?;
                let d = self.place_ptr(dest)?;
                self.store(d, c.into())?;
            }
            _ => {
                let b = self
                    .builder
                    .build_int_compare(IntPredicate::NE, v, self.i64(0), "")
                    .map_err(e)?;
                self.store_bool(dest, b)?;
            }
        }
        Ok(Some(()))
    }

    /// `c.to_digit(radix)` (the digit, or -1 for none) or `c.is_digit(radix)`
    /// (0 or 1) of a char `c`, as `karac_mir_char` answers them: `0`..`9`
    /// are 0 to 9 and a letter of either case is 10 to 35, kept when below
    /// the radix. A radix outside 2..=36 goes to the runtime, which words
    /// the panic.
    fn digit_in_line(
        &mut self,
        method: &str,
        c: IntValue<'ctx>,
        radix: IntValue<'ctx>,
        op: IntValue<'ctx>,
    ) -> R<IntValue<'ctx>> {
        let f = self.cur_fn()?;
        let fast = self.llcx.append_basic_block(f, "digit.fast");
        let slow = self.llcx.append_basic_block(f, "digit.slow");
        let done = self.llcx.append_basic_block(f, "digit.done");
        let b = &self.builder;
        let below = |x: IntValue<'ctx>, lo: u64, n: IntValue<'ctx>| -> R<IntValue<'ctx>> {
            let d = b.build_int_sub(x, self.i64(lo), "").map_err(e)?;
            b.build_int_compare(IntPredicate::ULT, d, n, "").map_err(e)
        };
        let in_range = below(radix, 2, self.i64(35))?;
        b.build_conditional_branch(in_range, fast, slow)
            .map_err(e)?;
        b.position_at_end(fast);
        let decimal = b.build_int_sub(c, self.i64(48), "").map_err(e)?;
        let is_decimal = below(c, 48, self.i64(10))?;
        let folded = b.build_or(c, self.i64(32), "").map_err(e)?;
        let is_letter = below(folded, 97, self.i64(26))?;
        let letter = b.build_int_sub(folded, self.i64(87), "").map_err(e)?;
        let value = b
            .build_select(is_letter, letter, self.i64(36), "")
            .map_err(e)?
            .into_int_value();
        let value = b
            .build_select(is_decimal, decimal, value, "")
            .map_err(e)?
            .into_int_value();
        let kept = b
            .build_int_compare(IntPredicate::ULT, value, radix, "")
            .map_err(e)?;
        let quick = if method == "to_digit" {
            b.build_select(kept, value, self.i64(u64::MAX), "")
                .map_err(e)?
                .into_int_value()
        } else {
            b.build_int_z_extend(kept, self.llcx.i64_type(), "")
                .map_err(e)?
        };
        b.build_unconditional_branch(done).map_err(e)?;
        b.position_at_end(slow);
        let wide = self.rt_int("char", &[op.into(), c.into(), radix.into()], 64)?;
        let slow_end = self.builder.get_insert_block().ok_or("no block")?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(done);
        let phi = self
            .builder
            .build_phi(self.llcx.i64_type(), "")
            .map_err(e)?;
        phi.add_incoming(&[(&quick, fast), (&wide, slow_end)]);
        Ok(phi.as_basic_value().into_int_value())
    }

    /// The char method `method` of `c` (an `i64`) as range tests, as
    /// `karac_mir_char` answers it: a predicate is 0 or 1, a case map the
    /// mapped char. The flag says whether that holds for every `c`; when it
    /// does not (the Unicode classes and maps) it holds below 128. A `byte`
    /// receiver above 255 maps to 0, as the runtime's does.
    fn ascii_char(
        &self,
        method: &str,
        c: IntValue<'ctx>,
        byte: bool,
    ) -> R<Option<(IntValue<'ctx>, bool)>> {
        let b = &self.builder;
        let range = |x: IntValue<'ctx>, lo: u64, n: u64| -> R<IntValue<'ctx>> {
            let d = b.build_int_sub(x, self.i64(lo), "").map_err(e)?;
            b.build_int_compare(IntPredicate::ULT, d, self.i64(n), "")
                .map_err(e)
        };
        let eq = |k: u64| -> R<IntValue<'ctx>> {
            b.build_int_compare(IntPredicate::EQ, c, self.i64(k), "")
                .map_err(e)
        };
        let or = |x: IntValue<'ctx>, y: IntValue<'ctx>| b.build_or(x, y, "").map_err(e);
        let folded = b.build_or(c, self.i64(32), "").map_err(e)?;
        let upper = || range(c, 65, 26);
        let lower = || range(c, 97, 26);
        let digit = || range(c, 48, 10);
        let alpha = || range(folded, 97, 26);
        // '\t' '\n' '\x0B' '\x0C' '\r', or ' '.
        let space = || or(range(c, 9, 5)?, eq(32)?);
        let (flag, exact) = match method {
            "is_ascii" => (range(c, 0, 128)?, true),
            "is_ascii_digit" => (digit()?, true),
            "is_ascii_alphabetic" => (alpha()?, true),
            "is_ascii_alphanumeric" => (or(alpha()?, digit()?)?, true),
            "is_ascii_uppercase" => (upper()?, true),
            "is_ascii_lowercase" => (lower()?, true),
            "is_ascii_hexdigit" => (or(digit()?, range(folded, 97, 6)?)?, true),
            "is_ascii_punctuation" => {
                let a = or(range(c, 33, 15)?, range(c, 58, 7)?)?;
                let z = or(range(c, 91, 6)?, range(c, 123, 4)?)?;
                (or(a, z)?, true)
            }
            // Rust's ASCII whitespace leaves out '\x0B'.
            "is_ascii_whitespace" => {
                let vt = eq(11)?;
                let s = space()?;
                (
                    b.build_and(s, b.build_not(vt, "").map_err(e)?, "")
                        .map_err(e)?,
                    true,
                )
            }
            "is_alphabetic" => (alpha()?, false),
            "is_numeric" => (digit()?, false),
            "is_alphanumeric" => (or(alpha()?, digit()?)?, false),
            "is_uppercase" => (upper()?, false),
            "is_lowercase" => (lower()?, false),
            "is_whitespace" => (space()?, false),
            "to_ascii_lowercase" | "to_ascii_uppercase" | "to_lowercase" | "to_uppercase" => {
                let down = method.contains("lower");
                let hit = if down { upper()? } else { lower()? };
                let flipped = b.build_xor(c, self.i64(32), "").map_err(e)?;
                let mut m = b
                    .build_select(hit, flipped, c, "")
                    .map_err(e)?
                    .into_int_value();
                if byte {
                    let fits = range(c, 0, 256)?;
                    m = b
                        .build_select(fits, m, self.i64(0), "")
                        .map_err(e)?
                        .into_int_value();
                }
                return Ok(Some((m, method.starts_with("to_ascii"))));
            }
            _ => return Ok(None),
        };
        let v = b
            .build_int_z_extend(flag, self.llcx.i64_type(), "")
            .map_err(e)?;
        Ok(Some((v, exact)))
    }

    /// `char.from_digit(num, radix)`: `Some` of `0`..`9` or `a`..`z` for
    /// a digit below the radix, else `None`; a radix outside 2..=36 panics
    /// as the MIR interpreter does (kata 2081).
    fn char_from_digit(&mut self, args: &[Operand], dest: &Place) -> R<Option<()>> {
        let [n, r] = args else {
            return Ok(None);
        };
        let n = self.int_arg(n)?;
        let r = self.int_arg(r)?;
        let b = &self.builder;
        let off = b.build_int_sub(r, self.i64(2), "").map_err(e)?;
        let ok = b
            .build_int_compare(IntPredicate::ULT, off, self.i64(35), "")
            .map_err(e)?;
        // The runtime words the panic, with the radix, as the MIR
        // interpreter does (B-2026-11-16-44).
        let f = self.cur_fn()?;
        let bad = self.llcx.append_basic_block(f, "from_digit.radix");
        let good = self.llcx.append_basic_block(f, "from_digit.ok");
        self.builder
            .build_conditional_branch(ok, good, bad)
            .map_err(e)?;
        self.builder.position_at_end(bad);
        let k = CHAR_OPS
            .iter()
            .position(|m| *m == "from_digit")
            .ok_or("no from_digit char op")?;
        let op = self.llcx.i32_type().const_int(k as u64, false);
        self.rt_int("char", &[op.into(), self.i64(0).into(), r.into()], 64)?;
        self.abort_with("explicit panic")?;
        self.builder.position_at_end(good);
        let b = &self.builder;
        let kept = b
            .build_int_compare(IntPredicate::ULT, n, r, "")
            .map_err(e)?;
        let decimal = b
            .build_int_compare(IntPredicate::ULT, n, self.i64(10), "")
            .map_err(e)?;
        let digit = b.build_int_add(n, self.i64(48), "").map_err(e)?;
        let letter = b.build_int_add(n, self.i64(87), "").map_err(e)?;
        let c = b
            .build_select(decimal, digit, letter, "")
            .map_err(e)?
            .into_int_value();
        let v = b
            .build_select(kept, c, self.i64(u64::MAX), "")
            .map_err(e)?
            .into_int_value();
        self.store_opt_int(dest, v)?;
        Ok(Some(()))
    }

    /// `char.try_from(n)`: `Ok(c)` for a Unicode scalar, else `Err(n)`.
    fn char_try_from(&mut self, args: &[Operand], dest: &Place) -> R<Option<()>> {
        let [n] = args else {
            return Ok(None);
        };
        let nt = self.operand_type(n)?;
        let TyKind::Int(it) = self.tys.kind(nt) else {
            return Ok(None);
        };
        if it.bits() > 64 {
            return Ok(None);
        }
        let dty = self.place_type(dest)?;
        let ok_v = self.variant_of(dty, "Ok")?;
        let err_v = self.variant_of(dty, "Err")?;
        let v = self.operand_scalar(n)?.into_int_value();
        let w = self
            .builder
            .build_int_cast_sign_flag(v, self.llcx.i64_type(), it.signed(), "")
            .map_err(e)?;
        let b = &self.builder;
        let in_range = b
            .build_int_compare(IntPredicate::ULE, w, self.i64(0x10FFFF), "")
            .map_err(e)?;
        let lo = b
            .build_int_compare(IntPredicate::ULT, w, self.i64(0xD800), "")
            .map_err(e)?;
        let hi = b
            .build_int_compare(IntPredicate::UGT, w, self.i64(0xDFFF), "")
            .map_err(e)?;
        let not_sur = b.build_or(lo, hi, "").map_err(e)?;
        let ok = b.build_and(in_range, not_sur, "").map_err(e)?;
        let d = self.place_ptr(dest)?;
        let oq = self.offset(d, self.field_offset(dty, Some(ok_v), 0)?)?;
        let eq = self.offset(d, self.field_offset(dty, Some(err_v), 0)?)?;
        let et = self
            .tys
            .field_ty(dty, Some(err_v), 0)
            .ok_or("an Err without a payload")?;
        let eit = self.llvm_ty(et)?.into_int_type();
        self.store_tag(d, dty, err_v)?;
        let ev = self
            .builder
            .build_int_cast_sign_flag(v, eit, it.signed(), "")
            .map_err(e)?;
        self.store(eq, ev.into())?;
        self.if_then(ok, |cx| {
            cx.store_tag(d, dty, ok_v)?;
            let c = cx
                .builder
                .build_int_truncate(w, cx.llcx.i32_type(), "")
                .map_err(e)?;
            cx.store(oq, c.into())
        })?;
        Ok(Some(()))
    }

    /// `mem.swap(a, b)`: the two places trade values.
    fn mem_swap(&mut self, args: &[Operand]) -> R<Option<()>> {
        let [a, b] = args else {
            return Ok(None);
        };
        let at = self.operand_type(a)?;
        let (TyKind::Ref(t) | TyKind::MutRef(t)) = self.tys.kind(at) else {
            return Ok(None);
        };
        let pa = self.operand_ptr(a)?;
        let pa = self.load_ptr(pa)?;
        let pb = self.operand_ptr(b)?;
        let pb = self.load_ptr(pb)?;
        let tmp = self.temp(t, "swap")?;
        self.copy(tmp, pa, t)?;
        self.copy(pa, pb, t)?;
        self.copy(pb, tmp, t)?;
        Ok(Some(()))
    }

    /// `T.try_from(n)` for an integer target `t`: `Ok(n)` when `n` fits,
    /// else `Err("out of range for {t}")`.
    fn int_try_from(&mut self, t: &str, args: &[Operand], dest: &Place) -> R<Option<()>> {
        let [n] = args else {
            return Ok(None);
        };
        let nt = self.operand_type(n)?;
        let src_signed = match self.tys.kind(nt) {
            TyKind::Int(it) if it.bits() <= 64 => it.signed(),
            TyKind::Bool => false,
            _ => return Ok(None),
        };
        let Some((bits, signed)) = crate::numeric_conv::int_target_width(t) else {
            return Ok(None);
        };
        if bits > 64 {
            return Ok(None);
        }
        let dty = self.place_type(dest)?;
        let ok_v = self.variant_of(dty, "Ok")?;
        let err_v = self.variant_of(dty, "Err")?;
        let v = self.operand_scalar(n)?.into_int_value();
        let i64t = self.llcx.i64_type();
        let w = self
            .builder
            .build_int_cast_sign_flag(v, i64t, src_signed, "")
            .map_err(e)?;
        // The source as a 65-bit quantity: its i64 bits and whether it is
        // negative (a signed source below zero).
        let b = &self.builder;
        let neg = if src_signed {
            b.build_int_compare(IntPredicate::SLT, w, self.i64(0), "")
                .map_err(e)?
        } else {
            self.llcx.bool_type().const_zero()
        };
        let fits = match (signed, bits) {
            (true, 64) => {
                // Fits unless an unsigned source is above i64::MAX.
                if src_signed {
                    self.llcx.bool_type().const_int(1, false)
                } else {
                    b.build_int_compare(IntPredicate::SGE, w, self.i64(0), "")
                        .map_err(e)?
                }
            }
            (false, 64) => b.build_not(neg, "").map_err(e)?,
            (true, k) => {
                let lo = -(1i64 << (k - 1));
                let hi = (1i64 << (k - 1)) - 1;
                let ge = b
                    .build_int_compare(IntPredicate::SGE, w, i64t.const_int(lo as u64, true), "")
                    .map_err(e)?;
                let le = b
                    .build_int_compare(IntPredicate::SLE, w, self.i64(hi as u64), "")
                    .map_err(e)?;
                let both = b.build_and(ge, le, "").map_err(e)?;
                if src_signed {
                    both
                } else {
                    // An unsigned source above i64::MAX reads as negative.
                    let le_u = b
                        .build_int_compare(IntPredicate::ULE, w, self.i64(hi as u64), "")
                        .map_err(e)?;
                    le_u
                }
            }
            (false, k) => {
                let hi = (1u64 << k) - 1;
                let le = b
                    .build_int_compare(IntPredicate::ULE, w, self.i64(hi), "")
                    .map_err(e)?;
                let nn = b.build_not(neg, "").map_err(e)?;
                b.build_and(le, nn, "").map_err(e)?
            }
        };
        let d = self.place_ptr(dest)?;
        let oq = self.offset(d, self.field_offset(dty, Some(ok_v), 0)?)?;
        let eq = self.offset(d, self.field_offset(dty, Some(err_v), 0)?)?;
        let ot = self
            .tys
            .field_ty(dty, Some(ok_v), 0)
            .ok_or("an Ok without a payload")?;
        let oit = self.llvm_ty(ot)?.into_int_type();
        let msg = format!("out of range for {t}");
        let f = self.cur_fn()?;
        let (yes, no, done) = (
            self.llcx.append_basic_block(f, "try_from.ok"),
            self.llcx.append_basic_block(f, "try_from.err"),
            self.llcx.append_basic_block(f, "try_from.done"),
        );
        self.builder
            .build_conditional_branch(fits, yes, no)
            .map_err(e)?;
        self.builder.position_at_end(yes);
        self.store_tag(d, dty, ok_v)?;
        let c = self
            .builder
            .build_int_truncate_or_bit_cast(w, oit, "")
            .map_err(e)?;
        // `fits` held, so the truncation drops only copies of the sign bit
        // (a signed target: `nsw`) or only zeros (an unsigned target, or a
        // signed one from an unsigned source, which `fits` bounds to
        // `0..=hi`: `nuw`). At 64 bits it is a no-op with no instruction.
        if bits < 64 {
            use inkwell::values::{AsValueRef, BasicValue};
            if c.as_instruction_value().is_some() {
                unsafe {
                    if signed {
                        llvm_sys::core::LLVMSetNSW(c.as_value_ref(), 1);
                    }
                    if !signed || !src_signed {
                        llvm_sys::core::LLVMSetNUW(c.as_value_ref(), 1);
                    }
                }
            }
        }
        self.store(oq, c.into())?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(no);
        self.store_tag(d, dty, err_v)?;
        let (mp, mn) = self.str_const(&msg)?;
        self.rt("string_from", &[eq.into(), mp.into(), mn.into()])?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(done);
        Ok(Some(()))
    }

    /// `x.trunc_to_i32()` and its `saturating_` / `wrapping_` / `checked_`
    /// siblings, as the interpreter's `numeric_conv` has them.
    fn float_to_int(&mut self, method: &str, x: FloatValue<'ctx>, dest: &Place) -> R<Option<()>> {
        let Some((family, _, bits, signed)) = crate::numeric_conv::parse_float_to_int(method)
        else {
            return Ok(None);
        };
        if bits > 64 {
            return Ok(None);
        }
        use crate::numeric_conv::FloatToIntFamily as F;
        let fam = match family {
            F::Saturating => 0,
            F::Wrapping => 1,
            F::Checked => 2,
            F::Trunc => 3,
        };
        let f64t = self.llcx.f64_type();
        let x = if x.get_type() == f64t {
            x
        } else {
            self.builder.build_float_ext(x, f64t, "").map_err(e)?
        };
        let slot = self.entry_slot(8, "f2i")?;
        let i32t = self.llcx.i32_type();
        let r = self.rt_u8(
            "f2i",
            &[
                x.into(),
                i32t.const_int(fam, false).into(),
                i32t.const_int(u64::from(bits), false).into(),
                self.llcx
                    .i8_type()
                    .const_int(u64::from(signed), false)
                    .into(),
                slot.into(),
            ],
        )?;
        let v = self.load_i64(slot)?;
        match family {
            F::Checked => {
                let dty = self.place_type(dest)?;
                let d = self.place_ptr(dest)?;
                let (some, none) = self.option_variants(dty)?;
                self.store_tag(d, dty, none)?;
                let pt = self
                    .tys
                    .field_ty(dty, Some(some), 0)
                    .ok_or("an option without a payload")?;
                let q = self.offset(d, self.field_offset(dty, Some(some), 0)?)?;
                let it = self.llvm_ty(pt)?.into_int_type();
                let ok = self.is_zero(r)?;
                self.if_then(ok, |cx| {
                    cx.store_tag(d, dty, some)?;
                    let n = cx
                        .builder
                        .build_int_truncate_or_bit_cast(v, it, "")
                        .map_err(e)?;
                    cx.store(q, n.into())
                })?;
            }
            _ => {
                let ok = self.is_zero(r)?;
                self.abort_unless(ok, "explicit panic")?;
                self.store_int_as(dest, v, signed)?;
            }
        }
        Ok(Some(()))
    }

    /// `T.parse(s)` / `T.from_str_radix(s, r)` into an `Option[T]`, for an
    /// integer of at most 64 bits or an `f64`.
    /// `T.parse(s)` for an integer `T` of at most 64 bits: 1 with the
    /// number at `slot`, else 0. One to 18 ASCII digits are read inline,
    /// since they cannot overflow an i64 and need only `T`'s range check,
    /// and for a signed `T` a `-` before them too (kata 682's negative
    /// scores each paid a runtime call, B-2026-11-09-7); any other text
    /// (a `+`, whitespace, junk, more digits) goes to
    /// `karac_mir_parse_int`, which gives the same verdict on these
    /// (B-2026-10-18-34).
    fn parse_decimal(
        &mut self,
        s: inkwell::values::PointerValue<'ctx>,
        n: IntValue<'ctx>,
        it: IntTy,
        slot: inkwell::values::PointerValue<'ctx>,
    ) -> R<IntValue<'ctx>> {
        let i8t = self.llcx.i8_type();
        let i64t = self.llcx.i64_type();
        let f = self.cur_fn()?;
        let sign = self.llcx.append_basic_block(f, "dec.sign");
        let fast = self.llcx.append_basic_block(f, "dec.done");
        let slow = self.llcx.append_basic_block(f, "dec.slow");
        let join = self.llcx.append_basic_block(f, "dec.join");
        // 1 <= n <= 18 (19 with a sign), as one unsigned compare of n - 1.
        let longest = if it.signed() { 19 } else { 18 };
        let n1 = self.builder.build_int_sub(n, self.i64(1), "").map_err(e)?;
        let short = self
            .builder
            .build_int_compare(IntPredicate::ULT, n1, self.i64(longest), "")
            .map_err(e)?;
        self.builder
            .build_conditional_branch(short, sign, slow)
            .map_err(e)?;
        // A leading `-` of a signed type, then 1 to 18 digits after it.
        // Each sign has its own copy of the digit loop, starting at a
        // constant, so a length the slice makes constant (`date[5..7]`)
        // unrolls whole (B-2026-11-14-43).
        self.builder.position_at_end(sign);
        let entries = if it.signed() {
            let b0 = self
                .builder
                .build_load(i8t, s, "")
                .map_err(e)?
                .into_int_value();
            let neg = self
                .builder
                .build_int_compare(
                    IntPredicate::EQ,
                    b0,
                    i8t.const_int(u64::from(b'-'), false),
                    "neg",
                )
                .map_err(e)?;
            let pos = self.llcx.append_basic_block(f, "dec.pos");
            let minus = self.llcx.append_basic_block(f, "dec.neg");
            self.builder
                .build_conditional_branch(neg, minus, pos)
                .map_err(e)?;
            vec![(0, pos), (1, minus)]
        } else {
            vec![(0, sign)]
        };
        let mut done = Vec::new();
        for (k, entry) in entries {
            self.builder.position_at_end(entry);
            let start = self.i64(k);
            let head = self.llcx.append_basic_block(f, "dec");
            let body = self.llcx.append_basic_block(f, "dec.digit");
            let digits = self.builder.build_int_sub(n1, start, "").map_err(e)?;
            let some = self
                .builder
                .build_int_compare(IntPredicate::ULT, digits, self.i64(18), "")
                .map_err(e)?;
            self.builder
                .build_conditional_branch(some, head, slow)
                .map_err(e)?;
            self.builder.position_at_end(head);
            let i = self.builder.build_phi(i64t, "i").map_err(e)?;
            let acc = self.builder.build_phi(i64t, "acc").map_err(e)?;
            i.add_incoming(&[(&start, entry)]);
            acc.add_incoming(&[(&self.i64(0), entry)]);
            let iv = i.as_basic_value().into_int_value();
            let av = acc.as_basic_value().into_int_value();
            let more = self
                .builder
                .build_int_compare(IntPredicate::ULT, iv, n, "")
                .map_err(e)?;
            self.builder
                .build_conditional_branch(more, body, fast)
                .map_err(e)?;
            self.builder.position_at_end(body);
            // SAFETY of the read: i < n, the slice's length.
            let at = unsafe { self.builder.build_in_bounds_gep(i8t, s, &[iv], "") }.map_err(e)?;
            let b = self
                .builder
                .build_load(i8t, at, "")
                .map_err(e)?
                .into_int_value();
            let b = self.builder.build_int_z_extend(b, i64t, "").map_err(e)?;
            let d = self.builder.build_int_sub(b, self.i64(48), "").map_err(e)?;
            let digit = self
                .builder
                .build_int_compare(IntPredicate::ULT, d, self.i64(10), "")
                .map_err(e)?;
            let ten = self
                .builder
                .build_int_mul(av, self.i64(10), "")
                .map_err(e)?;
            let next_acc = self.builder.build_int_add(ten, d, "").map_err(e)?;
            let next_i = self.builder.build_int_add(iv, self.i64(1), "").map_err(e)?;
            i.add_incoming(&[(&next_i, body)]);
            acc.add_incoming(&[(&next_acc, body)]);
            self.builder
                .build_conditional_branch(digit, head, slow)
                .map_err(e)?;
            done.push((start, av, head));
        }
        // All digits: the magnitude is below 10^18, negated after a `-`,
        // which reaches one further (`-128` for an `i8`).
        self.builder.position_at_end(fast);
        let start = self.builder.build_phi(i64t, "start").map_err(e)?;
        let acc = self.builder.build_phi(i64t, "acc").map_err(e)?;
        for (k, av, head) in &done {
            start.add_incoming(&[(k, *head)]);
            acc.add_incoming(&[(av, *head)]);
        }
        let start = start.as_basic_value().into_int_value();
        let av = acc.as_basic_value().into_int_value();
        let neg = self
            .builder
            .build_int_compare(IntPredicate::NE, start, self.i64(0), "neg")
            .map_err(e)?;
        let fits = match (it.bits(), it.signed()) {
            (64, _) => i8t.const_int(1, false),
            (bits, signed) => {
                let max = if signed {
                    (1u64 << (bits - 1)) - 1
                } else {
                    (1u64 << bits) - 1
                };
                let max = self
                    .builder
                    .build_int_add(self.i64(max), start, "")
                    .map_err(e)?;
                let ok = self
                    .builder
                    .build_int_compare(IntPredicate::ULE, av, max, "")
                    .map_err(e)?;
                self.builder.build_int_z_extend(ok, i8t, "").map_err(e)?
            }
        };
        let negated = self.builder.build_int_neg(av, "").map_err(e)?;
        let v = self
            .builder
            .build_select(neg, negated, av, "")
            .map_err(e)?
            .into_int_value();
        self.builder.build_store(slot, v).map_err(e)?;
        let fast_end = self.builder.get_insert_block().ok_or("no insert block")?;
        self.builder.build_unconditional_branch(join).map_err(e)?;
        // Text that starts with an ASCII byte no number or the whitespace
        // `parse` trims can start with (a word, as kata 2042 parses every
        // token of a sentence) is none without the runtime's call, which
        // it paid on every word (B-2026-11-16-10). Any other byte, a
        // non-ASCII one included (Unicode whitespace), still asks it.
        self.builder.position_at_end(slow);
        let call = self.llcx.append_basic_block(f, "dec.call");
        let first = self.llcx.append_basic_block(f, "dec.first");
        let empty = self.is_zero(n)?;
        self.builder
            .build_conditional_branch(empty, call, first)
            .map_err(e)?;
        self.builder.position_at_end(first);
        let b0 = self
            .builder
            .build_load(i8t, s, "")
            .map_err(e)?
            .into_int_value();
        let b0 = self.builder.build_int_z_extend(b0, i64t, "").map_err(e)?;
        let in_range = |cx: &mut Self, lo: u8, width: u64| -> R<IntValue<'ctx>> {
            let d = cx
                .builder
                .build_int_sub(b0, cx.i64(u64::from(lo)), "")
                .map_err(e)?;
            cx.builder
                .build_int_compare(IntPredicate::ULT, d, cx.i64(width), "")
                .map_err(e)
        };
        let mut may = Vec::new();
        may.push(in_range(self, b'0', 10)?);
        may.push(in_range(self, b'\t', 5)?);
        may.push(in_range(self, 0x80, 0x80)?);
        for c in *b"+- " {
            may.push(
                self.builder
                    .build_int_compare(IntPredicate::EQ, b0, self.i64(u64::from(c)), "")
                    .map_err(e)?,
            );
        }
        let mut can = may[0];
        for m in &may[1..] {
            can = self.builder.build_or(can, *m, "").map_err(e)?;
        }
        let first_end = self.builder.get_insert_block().ok_or("no insert block")?;
        self.builder
            .build_conditional_branch(can, call, join)
            .map_err(e)?;
        self.builder.position_at_end(call);
        let bits = self.llcx.i32_type().const_int(u64::from(it.bits()), false);
        let sg = i8t.const_int(u64::from(it.signed()), false);
        let ten = self.i64(10);
        let got = self.rt_u8(
            "parse_int",
            &[
                s.into(),
                n.into(),
                ten.into(),
                bits.into(),
                sg.into(),
                slot.into(),
            ],
        )?;
        let slow_end = self.builder.get_insert_block().ok_or("no insert block")?;
        self.builder.build_unconditional_branch(join).map_err(e)?;
        self.builder.position_at_end(join);
        let r = self.builder.build_phi(i8t, "parsed.ok").map_err(e)?;
        r.add_incoming(&[
            (&fits, fast_end),
            (&got, slow_end),
            (&i8t.const_zero(), first_end),
        ]);
        Ok(r.as_basic_value().into_int_value())
    }

    /// `i32.checked_from(f)` into `dest`, an `Option` of the integer:
    /// `None` for NaN or a value whose truncation toward zero is out of the
    /// type's range, else `Some` of the truncation (B-2026-10-21-65).
    fn checked_from(&mut self, t: &str, args: &[Operand], dest: &Place) -> R<Option<()>> {
        let [x] = args else {
            return Ok(None);
        };
        let xt = self.operand_type(x)?;
        if !matches!(
            self.tys.kind(xt),
            TyKind::Float(FloatTy::F32 | FloatTy::F64)
        ) {
            return Ok(None);
        }
        let Some((bits, signed)) = crate::numeric_conv::int_target_width(t) else {
            return Ok(None);
        };
        let dty = self.place_type(dest)?;
        let Ok((some, none)) = self.option_variants(dty) else {
            return Ok(None);
        };
        let pt = self
            .tys
            .field_ty(dty, Some(some), 0)
            .ok_or("an option without a payload")?;
        let f64t = self.llcx.f64_type();
        let v = self.operand_scalar(x)?;
        let v = self.float_of(v, xt)?;
        let v = if v.get_type() == f64t {
            v
        } else {
            self.builder.build_float_ext(v, f64t, "").map_err(e)?
        };
        let tr = self.libm("trunc", v, None)?;
        // The range's ends are powers of two, so exact as `f64`; NaN fails
        // both ordered compares.
        let (lo, hi) = if signed {
            (-(2f64.powi(bits as i32 - 1)), 2f64.powi(bits as i32 - 1))
        } else {
            (0.0, 2f64.powi(bits as i32))
        };
        let b = &self.builder;
        let ge = b
            .build_float_compare(inkwell::FloatPredicate::OGE, tr, f64t.const_float(lo), "")
            .map_err(e)?;
        let lt = b
            .build_float_compare(inkwell::FloatPredicate::OLT, tr, f64t.const_float(hi), "")
            .map_err(e)?;
        let fits = b.build_and(ge, lt, "").map_err(e)?;
        let d = self.place_ptr(dest)?;
        let q = self.offset(d, self.field_offset(dty, Some(some), 0)?)?;
        let it = self.llvm_ty(pt)?.into_int_type();
        self.store_tag(d, dty, none)?;
        self.if_then(fits, |cx| {
            cx.store_tag(d, dty, some)?;
            let n = if signed {
                cx.builder.build_float_to_signed_int(tr, it, "")
            } else {
                cx.builder.build_float_to_unsigned_int(tr, it, "")
            }
            .map_err(e)?;
            cx.store(q, n.into())
        })?;
        Ok(Some(()))
    }

    fn parse_num(
        &mut self,
        base: &str,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let dty = self.place_type(dest)?;
        let Ok((some, none)) = self.option_variants(dty) else {
            return Ok(None);
        };
        let pt = self
            .tys
            .field_ty(dty, Some(some), 0)
            .ok_or("an option without a payload")?;
        let (s, n) = match (method, args) {
            ("parse", [s]) | ("from_str_radix", [s, _]) => self.str_parts(s)?,
            _ => return Ok(None),
        };
        let d = self.place_ptr(dest)?;
        let q = self.offset(d, self.field_offset(dty, Some(some), 0)?)?;
        let slot = self.entry_slot(16, "parsed")?;
        let got = match self.tys.kind(pt) {
            TyKind::Float(FloatTy::F64) if base == "f64" && method == "parse" => {
                self.rt_u8("parse_f64", &[s.into(), n.into(), slot.into()])?
            }
            TyKind::Float(FloatTy::F32) if base == "f32" && method == "parse" => {
                self.rt_u8("parse_f32", &[s.into(), n.into(), slot.into()])?
            }
            TyKind::Int(it) if it.bits() <= 64 && method == "parse" => {
                self.parse_decimal(s, n, it, slot)?
            }
            TyKind::Int(it) if it.bits() <= 64 => {
                let radix = match args {
                    [_, r] => self.int_arg(r)?,
                    _ => self.i64(10),
                };
                let bits = self.llcx.i32_type().const_int(u64::from(it.bits()), false);
                let sg = self.llcx.i8_type().const_int(u64::from(it.signed()), false);
                self.rt_u8(
                    "parse_int",
                    &[
                        s.into(),
                        n.into(),
                        radix.into(),
                        bits.into(),
                        sg.into(),
                        slot.into(),
                    ],
                )?
            }
            TyKind::Int(it) => {
                let radix = match args {
                    [_, r] => self.int_arg(r)?,
                    _ => self.i64(10),
                };
                let sg = self.llcx.i8_type().const_int(u64::from(it.signed()), false);
                self.rt_u8(
                    "parse_int128",
                    &[s.into(), n.into(), radix.into(), sg.into(), slot.into()],
                )?
            }
            _ => return Ok(None),
        };
        self.drop_moved(args)?;
        self.store_tag(d, dty, none)?;
        let ok = self
            .builder
            .build_int_compare(IntPredicate::NE, got, got.get_type().const_zero(), "")
            .map_err(e)?;
        self.if_then(ok, |cx| {
            cx.store_tag(d, dty, some)?;
            let v: BasicValueEnum = match cx.tys.kind(pt) {
                TyKind::Float(FloatTy::F32) => {
                    // The runtime widened the `f32` it parsed, so this is exact.
                    let w = cx
                        .builder
                        .build_load(cx.llcx.f64_type(), slot, "")
                        .map_err(e)?
                        .into_float_value();
                    cx.builder
                        .build_float_trunc(w, cx.llcx.f32_type(), "")
                        .map_err(e)?
                        .into()
                }
                TyKind::Float(_) => cx
                    .builder
                    .build_load(cx.llcx.f64_type(), slot, "")
                    .map_err(e)?,
                TyKind::Int(it) if it.bits() > 64 => cx.load(slot, pt)?,
                _ => {
                    let w = cx.load_i64(slot)?;
                    let it = cx.llvm_ty(pt)?.into_int_type();
                    cx.builder
                        .build_int_truncate_or_bit_cast(w, it, "")
                        .map_err(e)?
                        .into()
                }
            };
            cx.store(q, v)
        })?;
        Ok(Some(()))
    }

    /// `<int>.from_ne_bytes(b)` and its `le` / `be` forms: the array's
    /// bytes read as the integer, little-endian in memory, so `from_be`
    /// swaps them after (B-2026-11-10-45).
    fn int_from_bytes(&mut self, method: &str, args: &[Operand], dest: &Place) -> R<Option<()>> {
        let [a] = args else {
            return Ok(None);
        };
        let at = self.operand_type(a)?;
        let mut p = self.operand_ptr(a)?;
        if let TyKind::Ref(inner) | TyKind::MutRef(inner) = self.tys.kind(at) {
            if !matches!(self.tys.kind(inner), TyKind::Array(..)) {
                return Ok(None);
            }
            p = self.load(p, at)?.into_pointer_value();
        } else if !matches!(self.tys.kind(at), TyKind::Array(..)) {
            return Ok(None);
        }
        let dty = self.place_type(dest)?;
        let xt = self.llvm_ty(dty)?.into_int_type();
        let x = self.load(p, dty)?.into_int_value();
        let v = if method == "from_be_bytes" && xt.get_bit_width() > 8 {
            self.int_intrinsic("bswap", &[x.into()], xt)?
        } else {
            x
        };
        let d = self.place_ptr(dest)?;
        self.store(d, v.into())?;
        Ok(Some(()))
    }

    /// Stores the integer `v` at `dest`, cast to its integer type.
    pub(super) fn store_int_as(&mut self, dest: &Place, v: IntValue<'ctx>, signed: bool) -> R<()> {
        let dty = self.place_type(dest)?;
        let it = self.llvm_ty(dty)?.into_int_type();
        let v = self
            .builder
            .build_int_cast_sign_flag(v, it, signed, "")
            .map_err(e)?;
        let d = self.place_ptr(dest)?;
        self.store(d, v.into())
    }

    /// Stores the float `v` at `dest`, converted to its float type.
    fn store_float_as(&mut self, dest: &Place, v: FloatValue<'ctx>) -> R<()> {
        let dty = self.place_type(dest)?;
        if let Some(ft) = self.narrow_float(dty) {
            let h = self.narrow_bits(v, ft)?;
            let d = self.place_ptr(dest)?;
            return self.store(d, h.into());
        }
        let ft = self.llvm_ty(dty)?.into_float_type();
        let v = self.builder.build_float_cast(v, ft, "").map_err(e)?;
        let d = self.place_ptr(dest)?;
        self.store(d, v.into())
    }

    fn int_intrinsic(
        &self,
        name: &str,
        args: &[BasicMetadataValueEnum<'ctx>],
        ty: inkwell::types::IntType<'ctx>,
    ) -> R<IntValue<'ctx>> {
        let i = inkwell::intrinsics::Intrinsic::find(&format!("llvm.{name}"))
            .ok_or_else(|| format!("no intrinsic llvm.{name}"))?;
        let f = i
            .get_declaration(&self.module, &[ty.into()])
            .ok_or_else(|| format!("llvm.{name} has no declaration"))?;
        Ok(self
            .builder
            .build_call(f, args, "")
            .map_err(e)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_int_value())
    }

    /// The integer argument `y` as a peer of the receiver `x`: the same
    /// type, an integer literal cast to it, or a lossless widening of a
    /// non-literal integer operand.
    fn int_peer(&mut self, x: IntValue<'ctx>, xty: Ty, y: &Operand) -> R<Option<IntValue<'ctx>>> {
        let yt = self.operand_type(y)?;
        let v = self.operand_scalar(y)?.into_int_value();
        if yt == xty {
            return Ok(Some(v));
        }
        let lossless = match (self.tys.kind(xty), self.tys.kind(yt), y) {
            (_, _, Operand::Const(_)) => true,
            (TyKind::Int(to), TyKind::Int(from), _) => {
                (to.signed() == from.signed() && to.bits() >= from.bits())
                    || (to.signed() && !from.signed() && to.bits() > from.bits())
            }
            _ => false,
        };
        match (self.tys.kind(yt), y) {
            (TyKind::Int(from), _) if lossless => Ok(Some(
                self.builder
                    .build_int_cast_sign_flag(v, x.get_type(), from.signed(), "")
                    .map_err(e)?,
            )),
            _ => Ok(None),
        }
    }

    /// `x op y` and whether it overflowed, through
    /// `llvm.{s,u}{add,sub,mul}.with.overflow`.
    pub(super) fn with_overflow(
        &mut self,
        op: &str,
        signed: bool,
        x: IntValue<'ctx>,
        y: IntValue<'ctx>,
    ) -> R<(IntValue<'ctx>, IntValue<'ctx>)> {
        let name = format!("llvm.{}{op}.with.overflow", if signed { "s" } else { "u" });
        let i = inkwell::intrinsics::Intrinsic::find(&name)
            .ok_or_else(|| format!("no intrinsic {name}"))?;
        let f = i
            .get_declaration(&self.module, &[x.get_type().into()])
            .ok_or_else(|| format!("{name} has no declaration"))?;
        let r = self
            .builder
            .build_call(f, &[x.into(), y.into()], "")
            .map_err(e)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_struct_value();
        let v = self
            .builder
            .build_extract_value(r, 0, "")
            .map_err(e)?
            .into_int_value();
        let o = self
            .builder
            .build_extract_value(r, 1, "")
            .map_err(e)?
            .into_int_value();
        Ok((v, o))
    }

    /// `checked_`, `saturating_` and `overflowing_` `add` / `sub` / `mul`,
    /// at any width; `None` for another method.
    fn int_overflow_op(
        &mut self,
        it: IntTy,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let Some((family, op)) = method.split_once('_') else {
            return Ok(None);
        };
        let ([a, y], "checked" | "saturating" | "overflowing", "add" | "sub" | "mul") =
            (args, family, op)
        else {
            return Ok(None);
        };
        let xty = self.operand_type(a)?;
        let x = self.operand_scalar(a)?.into_int_value();
        let Some(y) = self.int_peer(x, xty, y)? else {
            return Ok(None);
        };
        let signed = it.signed();
        let (v, o) = self.with_overflow(op, signed, x, y)?;
        let dty = self.place_type(dest)?;
        let d = self.place_ptr(dest)?;
        match family {
            "checked" => {
                let (some, none) = self.option_variants(dty)?;
                let q = self.offset(d, self.field_offset(dty, Some(some), 0)?)?;
                self.store(q, v.into())?;
                let i32t = self.llcx.i32_type();
                let k = self
                    .builder
                    .build_select(
                        o,
                        i32t.const_int(u64::from(none), false),
                        i32t.const_int(u64::from(some), false),
                        "",
                    )
                    .map_err(e)?
                    .into_int_value();
                self.store_tag_dyn(d, dty, k)?;
            }
            "overflowing" => {
                self.store(d, v.into())?;
                let q = self.offset(d, self.field_offset(dty, None, 1)?)?;
                let b = self
                    .builder
                    .build_int_z_extend(o, self.llcx.i8_type(), "")
                    .map_err(e)?;
                self.store(q, b.into())?;
            }
            _ => {
                // The bound the true result passed: below zero for an
                // unsigned `sub`, else by the signs for a signed one.
                let xt = x.get_type();
                let (min, max) = if signed {
                    let min = super::signed_min(xt);
                    (min, min.const_not())
                } else {
                    (xt.const_zero(), xt.const_all_ones())
                };
                let b = &self.builder;
                let high = if !signed {
                    xt.get_context()
                        .bool_type()
                        .const_int(u64::from(op != "sub"), false)
                } else {
                    let z = xt.const_zero();
                    let xn = b
                        .build_int_compare(IntPredicate::SLT, x, z, "")
                        .map_err(e)?;
                    let yn = b
                        .build_int_compare(IntPredicate::SLT, y, z, "")
                        .map_err(e)?;
                    match op {
                        // Overflow past MAX when both are non-negative.
                        "add" => b.build_not(xn, "").map_err(e)?,
                        // `x - y` passes MAX when x >= 0 (and y < 0).
                        "sub" => b.build_not(xn, "").map_err(e)?,
                        // A product passes MAX when the signs agree.
                        _ => {
                            let differ = b.build_xor(xn, yn, "").map_err(e)?;
                            b.build_not(differ, "").map_err(e)?
                        }
                    }
                };
                let bound = b
                    .build_select(high, max, min, "")
                    .map_err(e)?
                    .into_int_value();
                let r = b.build_select(o, bound, v, "").map_err(e)?.into_int_value();
                self.store(d, r.into())?;
            }
        }
        Ok(Some(()))
    }

    /// `checked_` / `wrapping_` / `saturating_` / `overflowing_` `div`,
    /// `rem`, `neg`, `shl`, `shr` and `pow` (B-2026-10-19-11), at any width:
    /// the wrapped value and whether the exact one left the range, stored as
    /// the family asks. A zero divisor aborts outside `checked_`; a shift
    /// amount is masked to the width and overflows at or past it; `pow`
    /// squares and multiplies as Rust's `overflowing_pow`, so the flag
    /// agrees with the interpreter's `checked_pow`.
    fn int_family_op(
        &mut self,
        it: IntTy,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let Some((family, op)) = method.split_once('_') else {
            return Ok(None);
        };
        if !matches!(
            family,
            "checked" | "wrapping" | "saturating" | "overflowing"
        ) || !matches!(op, "div" | "rem" | "neg" | "shl" | "shr" | "pow" | "abs")
        {
            return Ok(None);
        }
        let Some(a) = args.first() else {
            return Ok(None);
        };
        let x = self.operand_scalar(a)?.into_int_value();
        let xt = x.get_type();
        let signed = it.signed();
        let bits = it.bits();
        let one = xt.const_int(1, false);
        let z = xt.const_zero();
        let min = if signed { super::signed_min(xt) } else { z };
        let max = if signed {
            min.const_not()
        } else {
            xt.const_all_ones()
        };
        let no = self.llcx.bool_type().const_zero();
        // The wrapped value, the overflow flag, and what `saturating_`
        // stores on overflow.
        let (v, o, sat) = match (op, &args[1..]) {
            ("neg", []) => {
                let b = &self.builder;
                let v = b.build_int_sub(z, x, "").map_err(e)?;
                let o = if signed {
                    b.build_int_compare(IntPredicate::EQ, x, min, "")
                } else {
                    b.build_int_compare(IntPredicate::NE, x, z, "")
                }
                .map_err(e)?;
                (v, o, max)
            }
            // Signed only (the checker's rule): `MIN.abs()` wraps to MIN
            // and is the one overflow (B-2026-11-25-47).
            ("abs", []) if signed => {
                let b = &self.builder;
                let n = b.build_int_sub(z, x, "").map_err(e)?;
                let lt = b
                    .build_int_compare(IntPredicate::SLT, x, z, "")
                    .map_err(e)?;
                let v = b.build_select(lt, n, x, "").map_err(e)?.into_int_value();
                let o = b
                    .build_int_compare(IntPredicate::EQ, x, min, "")
                    .map_err(e)?;
                (v, o, max)
            }
            ("div" | "rem", [y]) => {
                let xty = self.operand_type(a)?;
                let Some(y) = self.int_peer(x, xty, y)? else {
                    return Ok(None);
                };
                let nz = self
                    .builder
                    .build_int_compare(IntPredicate::NE, y, z, "")
                    .map_err(e)?;
                if family != "checked" {
                    self.abort_unless(nz, "division by zero")?;
                }
                let b = &self.builder;
                let ov = if signed {
                    let at_min = b
                        .build_int_compare(IntPredicate::EQ, x, min, "")
                        .map_err(e)?;
                    let m1 = b
                        .build_int_compare(IntPredicate::EQ, y, xt.const_all_ones(), "")
                        .map_err(e)?;
                    b.build_and(at_min, m1, "").map_err(e)?
                } else {
                    no
                };
                // Divide by 1 where the instruction would trap: `MIN / 1`
                // is the wrapped quotient and `MIN % 1` the wrapped rest.
                let zero = b.build_not(nz, "").map_err(e)?;
                let bad = b.build_or(ov, zero, "").map_err(e)?;
                let safe = b.build_select(bad, one, y, "").map_err(e)?.into_int_value();
                let v = match (op, signed) {
                    ("div", true) => b.build_int_signed_div(x, safe, ""),
                    ("div", false) => b.build_int_unsigned_div(x, safe, ""),
                    (_, true) => b.build_int_signed_rem(x, safe, ""),
                    _ => b.build_int_unsigned_rem(x, safe, ""),
                }
                .map_err(e)?;
                let v = if op == "rem" {
                    b.build_select(ov, z, v, "").map_err(e)?.into_int_value()
                } else {
                    v
                };
                (v, bad, max)
            }
            ("shl" | "shr", [n]) => {
                let n = self.operand_scalar(n)?.into_int_value();
                let nt = n.get_type();
                let b = &self.builder;
                let o = b
                    .build_int_compare(
                        IntPredicate::UGE,
                        n,
                        nt.const_int(u64::from(bits), false),
                        "",
                    )
                    .map_err(e)?;
                let k = b
                    .build_and(n, nt.const_int(u64::from(bits - 1), false), "")
                    .map_err(e)?;
                let k = b.build_int_cast_sign_flag(k, xt, false, "").map_err(e)?;
                let v = if op == "shl" {
                    b.build_left_shift(x, k, "")
                } else {
                    b.build_right_shift(x, k, signed, "")
                }
                .map_err(e)?;
                (v, o, max)
            }
            ("pow", [n]) => {
                let n = self.operand_scalar(n)?.into_int_value();
                let (v, o) = self.int_pow_overflowing(x, n, signed)?;
                // A negative base to an odd power saturates low.
                let b = &self.builder;
                let nt = n.get_type();
                let odd = b.build_and(n, nt.const_int(1, false), "").map_err(e)?;
                let odd = b
                    .build_int_compare(IntPredicate::NE, odd, nt.const_zero(), "")
                    .map_err(e)?;
                let sat = if signed {
                    let neg = b
                        .build_int_compare(IntPredicate::SLT, x, z, "")
                        .map_err(e)?;
                    let low = b.build_and(neg, odd, "").map_err(e)?;
                    b.build_select(low, min, max, "")
                        .map_err(e)?
                        .into_int_value()
                } else {
                    max
                };
                (v, o, sat)
            }
            _ => return Ok(None),
        };
        let dty = self.place_type(dest)?;
        let d = self.place_ptr(dest)?;
        match family {
            "checked" => {
                let (some, none) = self.option_variants(dty)?;
                let q = self.offset(d, self.field_offset(dty, Some(some), 0)?)?;
                self.store(q, v.into())?;
                let i32t = self.llcx.i32_type();
                let k = self
                    .builder
                    .build_select(
                        o,
                        i32t.const_int(u64::from(none), false),
                        i32t.const_int(u64::from(some), false),
                        "",
                    )
                    .map_err(e)?
                    .into_int_value();
                self.store_tag_dyn(d, dty, k)?;
            }
            "overflowing" => {
                self.store(d, v.into())?;
                let q = self.offset(d, self.field_offset(dty, None, 1)?)?;
                let b = self
                    .builder
                    .build_int_z_extend(o, self.llcx.i8_type(), "")
                    .map_err(e)?;
                self.store(q, b.into())?;
            }
            "saturating" => {
                let r = self
                    .builder
                    .build_select(o, sat, v, "")
                    .map_err(e)?
                    .into_int_value();
                self.store(d, r.into())?;
            }
            _ => self.store(d, v.into())?,
        }
        Ok(Some(()))
    }

    /// `x ** n` wrapped to `x`'s width and whether a multiplication
    /// overflowed, in Rust's `overflowing_pow` order: the base is squared
    /// only while exponent bits remain, so the last square never counts.
    fn int_pow_overflowing(
        &mut self,
        x: IntValue<'ctx>,
        n: IntValue<'ctx>,
        signed: bool,
    ) -> R<(IntValue<'ctx>, IntValue<'ctx>)> {
        let xt = x.get_type();
        let nt = n.get_type();
        let bt = self.llcx.bool_type();
        let nz = nt.const_zero();
        let f = self.cur_fn()?;
        let pre = self.builder.get_insert_block().ok_or("no insert block")?;
        let head = self.llcx.append_basic_block(f, "ipow");
        let step = self.llcx.append_basic_block(f, "ipow.step");
        let done = self.llcx.append_basic_block(f, "ipow.done");
        let b = &self.builder;
        b.build_unconditional_branch(head).map_err(e)?;
        b.position_at_end(head);
        let acc = b.build_phi(xt, "acc").map_err(e)?;
        let base = b.build_phi(xt, "base").map_err(e)?;
        let left = b.build_phi(nt, "e").map_err(e)?;
        let over = b.build_phi(bt, "o").map_err(e)?;
        acc.add_incoming(&[(&xt.const_int(1, false), pre)]);
        base.add_incoming(&[(&x, pre)]);
        left.add_incoming(&[(&n, pre)]);
        over.add_incoming(&[(&bt.const_zero(), pre)]);
        let (av, bv, ev, ov) = (
            acc.as_basic_value().into_int_value(),
            base.as_basic_value().into_int_value(),
            left.as_basic_value().into_int_value(),
            over.as_basic_value().into_int_value(),
        );
        let more = b
            .build_int_compare(IntPredicate::NE, ev, nz, "")
            .map_err(e)?;
        b.build_conditional_branch(more, step, done).map_err(e)?;
        b.position_at_end(step);
        let low = b.build_and(ev, nt.const_int(1, false), "").map_err(e)?;
        let odd = b
            .build_int_compare(IntPredicate::NE, low, nz, "")
            .map_err(e)?;
        let (times, o1) = self.with_overflow("mul", signed, av, bv)?;
        let (sq, o2) = self.with_overflow("mul", signed, bv, bv)?;
        let b = &self.builder;
        let a2 = b
            .build_select(odd, times, av, "")
            .map_err(e)?
            .into_int_value();
        let o1 = b.build_and(odd, o1, "").map_err(e)?;
        let e2 = b
            .build_right_shift(ev, nt.const_int(1, false), false, "")
            .map_err(e)?;
        let still = b
            .build_int_compare(IntPredicate::NE, e2, nz, "")
            .map_err(e)?;
        let o2 = b.build_and(still, o2, "").map_err(e)?;
        let o3 = b.build_or(ov, o1, "").map_err(e)?;
        let o3 = b.build_or(o3, o2, "").map_err(e)?;
        acc.add_incoming(&[(&a2, step)]);
        base.add_incoming(&[(&sq, step)]);
        left.add_incoming(&[(&e2, step)]);
        over.add_incoming(&[(&o3, step)]);
        b.build_unconditional_branch(head).map_err(e)?;
        b.position_at_end(done);
        Ok((av, ov))
    }

    /// Multiply two residues less than a non-zero modulus. Up to 64 bits,
    /// a double-width product is exact. At 128 bits do binary multiplication
    /// with modular addition, avoiding both overflow and an i256 remainder.
    fn int_mul_mod(
        &mut self,
        x: IntValue<'ctx>,
        y: IntValue<'ctx>,
        modulus: IntValue<'ctx>,
    ) -> R<IntValue<'ctx>> {
        let xt = x.get_type();
        let b = &self.builder;
        let wide = match xt.get_bit_width() {
            8 => Some(self.llcx.i16_type()),
            16 => Some(self.llcx.i32_type()),
            32 => Some(self.llcx.i64_type()),
            64 => Some(self.llcx.i128_type()),
            _ => None,
        };
        if let Some(wide) = wide {
            let x = b.build_int_z_extend(x, wide, "").map_err(e)?;
            let y = b.build_int_z_extend(y, wide, "").map_err(e)?;
            let m = b.build_int_z_extend(modulus, wide, "").map_err(e)?;
            let product = b.build_int_mul(x, y, "").map_err(e)?;
            let result = b.build_int_unsigned_rem(product, m, "").map_err(e)?;
            return b.build_int_truncate(result, xt, "").map_err(e);
        }
        // a+b mod m without overflow: when a >= m-b, subtract the gap;
        // otherwise a+b is below m. The unselected add/sub may wrap, but
        // these LLVM operations have no no-wrap flags.
        let add_mod = |a, v| -> R<IntValue<'ctx>> {
            let gap = b.build_int_sub(modulus, v, "").map_err(e)?;
            let reduce = b
                .build_int_compare(IntPredicate::UGE, a, gap, "")
                .map_err(e)?;
            let down = b.build_int_sub(a, gap, "").map_err(e)?;
            let up = b.build_int_add(a, v, "").map_err(e)?;
            Ok(b.build_select(reduce, down, up, "")
                .map_err(e)?
                .into_int_value())
        };
        let z = xt.const_zero();
        let one = xt.const_int(1, false);
        let pre = b.get_insert_block().ok_or("no block")?;
        let f = self.cur_fn()?;
        let head = self.llcx.append_basic_block(f, "mulmod.head");
        let step = self.llcx.append_basic_block(f, "mulmod.step");
        let done = self.llcx.append_basic_block(f, "mulmod.done");
        b.build_unconditional_branch(head).map_err(e)?;
        b.position_at_end(head);
        let acc = b.build_phi(xt, "mulmod.acc").map_err(e)?;
        let base = b.build_phi(xt, "mulmod.base").map_err(e)?;
        let left = b.build_phi(xt, "mulmod.left").map_err(e)?;
        let (av, bv, lv) = (
            acc.as_basic_value().into_int_value(),
            base.as_basic_value().into_int_value(),
            left.as_basic_value().into_int_value(),
        );
        let more = b
            .build_int_compare(IntPredicate::NE, lv, z, "")
            .map_err(e)?;
        b.build_conditional_branch(more, step, done).map_err(e)?;
        b.position_at_end(step);
        let low = b.build_and(lv, one, "").map_err(e)?;
        let odd = b
            .build_int_compare(IntPredicate::NE, low, z, "")
            .map_err(e)?;
        let sum = add_mod(av, bv)?;
        let a2 = b
            .build_select(odd, sum, av, "")
            .map_err(e)?
            .into_int_value();
        let b2 = add_mod(bv, bv)?;
        let l2 = b.build_right_shift(lv, one, false, "").map_err(e)?;
        acc.add_incoming(&[(&z, pre), (&a2, step)]);
        base.add_incoming(&[(&x, pre), (&b2, step)]);
        left.add_incoming(&[(&y, pre), (&l2, step)]);
        b.build_unconditional_branch(head).map_err(e)?;
        b.position_at_end(done);
        Ok(av)
    }

    /// Modular square-and-multiply. All intermediate values are residues,
    /// so even a signed MIN base is valid with a positive modulus. The u64
    /// exponent has its own width independently of Self (B-2026-12-24-11).
    fn int_pow_mod(&mut self, it: IntTy, args: &[Operand], dest: &Place) -> R<Option<()>> {
        let [a, exponent, m] = args else {
            return Ok(None);
        };
        let x = self.operand_scalar(a)?.into_int_value();
        // The checker permits lossless numeric widening for the modulus.
        // A narrower value reaches the native at its own width (including
        // a scalar read from a reference), so extend with its own sign.
        let mt = self.operand_type(m)?;
        let TyKind::Int(mi) = self.tys.kind(mt) else {
            return Ok(None);
        };
        let modulus = self.operand_scalar(m)?.into_int_value();
        let n = self.operand_scalar(exponent)?.into_int_value();
        let xt = x.get_type();
        let modulus = self
            .builder
            .build_int_cast_sign_flag(modulus, xt, mi.signed(), "")
            .map_err(e)?;
        let nt = self.llcx.i64_type();
        let z = xt.const_zero();
        let nz = nt.const_zero();
        let one = nt.const_int(1, false);
        let b = &self.builder;
        let n = b.build_int_cast_sign_flag(n, nt, false, "").map_err(e)?;
        let pred = if it.signed() {
            IntPredicate::SGT
        } else {
            IntPredicate::NE
        };
        let valid = b.build_int_compare(pred, modulus, z, "").map_err(e)?;
        self.abort_unless(valid, "modulus of modular exponentiation must be positive")?;
        let b = &self.builder;
        let x = if it.signed() {
            let rem = b.build_int_signed_rem(x, modulus, "").map_err(e)?;
            let neg = b
                .build_int_compare(IntPredicate::SLT, rem, z, "")
                .map_err(e)?;
            let adjusted = b.build_int_add(rem, modulus, "").map_err(e)?;
            b.build_select(neg, adjusted, rem, "")
                .map_err(e)?
                .into_int_value()
        } else {
            b.build_int_unsigned_rem(x, modulus, "").map_err(e)?
        };
        let init = b
            .build_int_unsigned_rem(xt.const_int(1, false), modulus, "")
            .map_err(e)?;
        let pre = b.get_insert_block().ok_or("no block")?;
        let f = self.cur_fn()?;
        let head = self.llcx.append_basic_block(f, "powmod.head");
        let step = self.llcx.append_basic_block(f, "powmod.step");
        let multiply = self.llcx.append_basic_block(f, "powmod.multiply");
        let next = self.llcx.append_basic_block(f, "powmod.next");
        let square = self.llcx.append_basic_block(f, "powmod.square");
        let done = self.llcx.append_basic_block(f, "powmod.done");
        b.build_unconditional_branch(head).map_err(e)?;
        b.position_at_end(head);
        let acc = b.build_phi(xt, "powmod.acc").map_err(e)?;
        let base = b.build_phi(xt, "powmod.base").map_err(e)?;
        let left = b.build_phi(nt, "powmod.left").map_err(e)?;
        let (av, bv, lv) = (
            acc.as_basic_value().into_int_value(),
            base.as_basic_value().into_int_value(),
            left.as_basic_value().into_int_value(),
        );
        let more = b
            .build_int_compare(IntPredicate::NE, lv, nz, "")
            .map_err(e)?;
        b.build_conditional_branch(more, step, done).map_err(e)?;
        b.position_at_end(step);
        let low = b.build_and(lv, one, "").map_err(e)?;
        let odd = b
            .build_int_compare(IntPredicate::NE, low, nz, "")
            .map_err(e)?;
        b.build_conditional_branch(odd, multiply, next).map_err(e)?;
        b.position_at_end(multiply);
        let product = self.int_mul_mod(av, bv, modulus)?;
        let b = &self.builder;
        let mul_end = b.get_insert_block().ok_or("no block")?;
        b.build_unconditional_branch(next).map_err(e)?;
        b.position_at_end(next);
        let a2 = b.build_phi(xt, "powmod.result").map_err(e)?;
        a2.add_incoming(&[(&av, step), (&product, mul_end)]);
        let a2 = a2.as_basic_value().into_int_value();
        let l2 = b.build_right_shift(lv, one, false, "").map_err(e)?;
        let more = b
            .build_int_compare(IntPredicate::NE, l2, nz, "")
            .map_err(e)?;
        b.build_conditional_branch(more, square, done).map_err(e)?;
        b.position_at_end(square);
        let b2 = self.int_mul_mod(bv, bv, modulus)?;
        let b = &self.builder;
        let square_end = b.get_insert_block().ok_or("no block")?;
        acc.add_incoming(&[(&init, pre), (&a2, square_end)]);
        base.add_incoming(&[(&x, pre), (&b2, square_end)]);
        left.add_incoming(&[(&n, pre), (&l2, square_end)]);
        b.build_unconditional_branch(head).map_err(e)?;
        b.position_at_end(done);
        let result = b.build_phi(xt, "powmod.done.result").map_err(e)?;
        result.add_incoming(&[(&av, head), (&a2, next)]);
        self.store_int_as(dest, result.as_basic_value().into_int_value(), it.signed())?;
        Ok(Some(()))
    }

    /// The floor of the logarithm of `args[0]` to base 2, 10 or `args[1]`,
    /// at every width, stored as an `i64`, or as an `Option[i64]` for the
    /// `checked_` forms. A base below 2, then a value not positive, aborts
    /// as Rust's panics do, or gives `None`. `ilog2` is the width less one
    /// less the leading zeros; the others divide by the base until the
    /// quotient is below it. Both are then known positive, so unsigned
    /// division serves either sign; where they are not, the loop runs on
    /// 1 and 2, so it ends, and its count is thrown away (B-2026-11-21-58).
    fn int_ilog(
        &mut self,
        it: IntTy,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let Some(a) = args.first() else {
            return Ok(None);
        };
        let x = self.operand_scalar(a)?.into_int_value();
        let xt = x.get_type();
        let base = match (method, &args[1..]) {
            ("ilog" | "checked_ilog", [y]) => {
                let xty = self.operand_type(a)?;
                let Some(y) = self.int_peer(x, xty, y)? else {
                    return Ok(None);
                };
                Some(y)
            }
            ("ilog2" | "ilog10" | "checked_ilog2" | "checked_ilog10" | "bit_length", []) => None,
            _ => return Ok(None),
        };
        let checked = method.starts_with("checked_");
        let bit_length = method == "bit_length";
        let (gt, ne) = if it.signed() {
            (IntPredicate::SGT, IntPredicate::SGT)
        } else {
            (IntPredicate::UGT, IntPredicate::NE)
        };
        let one = xt.const_int(1, false);
        let positive = self
            .builder
            .build_int_compare(ne, x, xt.const_zero(), "")
            .map_err(e)?;
        let base_ok = match base {
            Some(y) => Some(self.builder.build_int_compare(gt, y, one, "").map_err(e)?),
            None => None,
        };
        if !checked && !bit_length {
            if let Some(ok) = base_ok {
                self.abort_unless(ok, "base of integer logarithm must be at least 2")?;
            }
            self.abort_unless(positive, "argument of integer logarithm must be positive")?;
        }
        let valid = match base_ok {
            Some(ok) => self.builder.build_and(positive, ok, "").map_err(e)?,
            None => positive,
        };
        let i64t = self.llcx.i64_type();
        let b = &self.builder;
        let xs = if bit_length && it.signed() {
            let z = xt.const_zero();
            let neg = b.build_int_sub(z, x, "").map_err(e)?;
            let lt = b
                .build_int_compare(IntPredicate::SLT, x, z, "")
                .map_err(e)?;
            b.build_select(lt, neg, x, "").map_err(e)?.into_int_value()
        } else if bit_length {
            x
        } else {
            b.build_select(valid, x, one, "")
                .map_err(e)?
                .into_int_value()
        };
        let n = if bit_length {
            let f = self.llcx.bool_type().const_zero();
            let lz = self.int_intrinsic("ctlz", &[xs.into(), f.into()], xt)?;
            let b = &self.builder;
            let lz = b.build_int_cast_sign_flag(lz, i64t, false, "").map_err(e)?;
            b.build_int_sub(i64t.const_int(u64::from(it.bits()), false), lz, "")
                .map_err(e)?
        } else if matches!(method, "ilog2" | "checked_ilog2") {
            let f = self.llcx.bool_type().const_zero();
            let lz = self.int_intrinsic("ctlz", &[xs.into(), f.into()], xt)?;
            let b = &self.builder;
            let lz = b.build_int_cast_sign_flag(lz, i64t, false, "").map_err(e)?;
            let top = i64t.const_int(u64::from(it.bits() - 1), false);
            b.build_int_sub(top, lz, "").map_err(e)?
        } else {
            let by = base.unwrap_or_else(|| xt.const_int(10, false));
            let by = b
                .build_select(valid, by, xt.const_int(2, false), "")
                .map_err(e)?
                .into_int_value();
            let pre = self.builder.get_insert_block().ok_or("no block")?;
            let f = self.cur_fn()?;
            let head = self.llcx.append_basic_block(f, "ilog.head");
            let body = self.llcx.append_basic_block(f, "ilog.body");
            let done = self.llcx.append_basic_block(f, "ilog.done");
            let b = &self.builder;
            b.build_unconditional_branch(head).map_err(e)?;
            b.position_at_end(head);
            let q = b.build_phi(xt, "ilog.q").map_err(e)?;
            let n = b.build_phi(i64t, "ilog.n").map_err(e)?;
            let qv = q.as_basic_value().into_int_value();
            let nv = n.as_basic_value().into_int_value();
            let more = b
                .build_int_compare(IntPredicate::UGE, qv, by, "")
                .map_err(e)?;
            b.build_conditional_branch(more, body, done).map_err(e)?;
            b.position_at_end(body);
            let q2 = b.build_int_unsigned_div(qv, by, "").map_err(e)?;
            let n2 = b
                .build_int_add(nv, i64t.const_int(1, false), "")
                .map_err(e)?;
            b.build_unconditional_branch(head).map_err(e)?;
            q.add_incoming(&[(&xs, pre), (&q2, body)]);
            n.add_incoming(&[(&i64t.const_zero(), pre), (&n2, body)]);
            b.position_at_end(done);
            nv
        };
        if checked {
            let b = &self.builder;
            let v = b
                .build_select(valid, n, i64t.const_all_ones(), "")
                .map_err(e)?
                .into_int_value();
            self.store_opt_int(dest, v)?;
        } else {
            self.store_int_as(dest, n, false)?;
        }
        Ok(Some(()))
    }

    fn int_op(&mut self, it: IntTy, method: &str, args: &[Operand], dest: &Place) -> R<Option<()>> {
        if method == "pow_mod" {
            return self.int_pow_mod(it, args, dest);
        }
        if self.int_overflow_op(it, method, args, dest)?.is_some() {
            return Ok(Some(()));
        }
        if self.int_family_op(it, method, args, dest)?.is_some() {
            return Ok(Some(()));
        }
        // The magnitude, in the unsigned sibling: `0 - x` wraps `MIN` to
        // its own bits, which read unsigned are `|MIN|` (B-2026-11-25-47).
        if method == "unsigned_abs" && args.len() == 1 && it.signed() {
            let x = self.operand_scalar(&args[0])?.into_int_value();
            let b = &self.builder;
            let z = x.get_type().const_zero();
            let n = b.build_int_sub(z, x, "").map_err(e)?;
            let lt = b
                .build_int_compare(IntPredicate::SLT, x, z, "")
                .map_err(e)?;
            let v = b.build_select(lt, n, x, "").map_err(e)?.into_int_value();
            self.store_int_as(dest, v, false)?;
            return Ok(Some(()));
        }
        if method == "abs_diff" && args.len() == 2 {
            let xty = self.operand_type(&args[0])?;
            let x = self.operand_scalar(&args[0])?.into_int_value();
            let Some(y) = self.int_peer(x, xty, &args[1])? else {
                return Ok(None);
            };
            let b = &self.builder;
            let p = if it.signed() {
                IntPredicate::SGT
            } else {
                IntPredicate::UGT
            };
            let gt = b.build_int_compare(p, x, y, "").map_err(e)?;
            let d1 = b.build_int_sub(x, y, "").map_err(e)?;
            let d2 = b.build_int_sub(y, x, "").map_err(e)?;
            let v = b.build_select(gt, d1, d2, "").map_err(e)?.into_int_value();
            self.store_int_as(dest, v, false)?;
            return Ok(Some(()));
        }
        if method == "comb" && args.len() == 2 {
            let xty = self.operand_type(&args[0])?;
            let x = self.operand_scalar(&args[0])?.into_int_value();
            let Some(y) = self.int_peer(x, xty, &args[1])? else {
                return Ok(None);
            };
            let i128t = self
                .llcx
                .custom_width_int_type(std::num::NonZeroU32::new(128).unwrap())
                .map_err(e)?;
            let b = &self.builder;
            let x128 = b
                .build_int_cast_sign_flag(x, i128t, it.signed(), "")
                .map_err(e)?;
            let y128 = b
                .build_int_cast_sign_flag(y, i128t, it.signed(), "")
                .map_err(e)?;
            let i64t = self.llcx.i64_type();
            let limb = |v, hi: bool| {
                let s = if hi {
                    b.build_right_shift(v, i128t.const_int(64, false), false, "")
                        .map_err(e)?
                } else {
                    v
                };
                b.build_int_truncate(s, i64t, "").map_err(e)
            };
            let slot = self.entry_slot_aligned(16, 16, "comb")?;
            let ok = self.rt_u8(
                "comb",
                &[
                    limb(x128, false)?.into(),
                    limb(x128, true)?.into(),
                    limb(y128, false)?.into(),
                    limb(y128, true)?.into(),
                    self.llcx
                        .i8_type()
                        .const_int(u64::from(it.signed()), false)
                        .into(),
                    slot.into(),
                ],
            )?;
            let ok = self
                .builder
                .build_int_compare(IntPredicate::NE, ok, self.llcx.i8_type().const_zero(), "")
                .map_err(e)?;
            self.abort_unless(ok, "integer overflow")?;
            let v = self
                .builder
                .build_load(i128t, slot, "")
                .map_err(e)?
                .into_int_value();
            let limit: u128 = if it.signed() {
                (1u128 << (it.bits() - 1)) - 1
            } else if it.bits() == 128 {
                u128::MAX
            } else {
                (1u128 << it.bits()) - 1
            };
            let fits = self
                .builder
                .build_int_compare(
                    IntPredicate::ULE,
                    v,
                    i128t.const_int(limit as u64, false),
                    "",
                )
                .map_err(e)?;
            // limit > u64 only for 128-bit, where any u128 fits unsigned
            // and signed check is sign bit.
            let fits = if it.bits() == 128 && it.signed() {
                self.builder
                    .build_int_compare(IntPredicate::SGE, v, i128t.const_zero(), "")
                    .map_err(e)?
            } else if it.bits() == 128 {
                self.llcx.bool_type().const_int(1, false)
            } else {
                fits
            };
            self.abort_unless(fits, "integer overflow")?;
            self.store_int_as(dest, v, it.signed())?;
            return Ok(Some(()));
        }
        if method == "mod_inverse" && args.len() == 2 {
            let xty = self.operand_type(&args[0])?;
            let x = self.operand_scalar(&args[0])?.into_int_value();
            let Some(y) = self.int_peer(x, xty, &args[1])? else {
                return Ok(None);
            };
            let i128t = self
                .llcx
                .custom_width_int_type(std::num::NonZeroU32::new(128).unwrap())
                .map_err(e)?;
            let b = &self.builder;
            let x128 = b
                .build_int_cast_sign_flag(x, i128t, it.signed(), "")
                .map_err(e)?;
            let y128 = b
                .build_int_cast_sign_flag(y, i128t, it.signed(), "")
                .map_err(e)?;
            let i64t = self.llcx.i64_type();
            let limb = |v, hi: bool| {
                let s = if hi {
                    b.build_right_shift(v, i128t.const_int(64, false), false, "")
                        .map_err(e)?
                } else {
                    v
                };
                b.build_int_truncate(s, i64t, "").map_err(e)
            };
            let slot = self.entry_slot_aligned(16, 16, "mod_inverse")?;
            let ok = self.rt_u8(
                "mod_inverse",
                &[
                    limb(x128, false)?.into(),
                    limb(x128, true)?.into(),
                    limb(y128, false)?.into(),
                    limb(y128, true)?.into(),
                    self.llcx
                        .i8_type()
                        .const_int(u64::from(it.signed()), false)
                        .into(),
                    slot.into(),
                ],
            )?;
            let ok = self
                .builder
                .build_int_compare(IntPredicate::NE, ok, self.llcx.i8_type().const_zero(), "")
                .map_err(e)?;
            self.abort_unless(ok, "integer overflow")?;
            let v = self
                .builder
                .build_load(i128t, slot, "")
                .map_err(e)?
                .into_int_value();
            if it.signed() {
                let fits = self
                    .builder
                    .build_int_compare(IntPredicate::SGE, v, i128t.const_zero(), "")
                    .map_err(e)?;
                self.abort_unless(fits, "integer overflow")?;
            }
            self.store_int_as(dest, v, it.signed())?;
            return Ok(Some(()));
        }
        if matches!(method, "gcd" | "lcm" | "is_coprime") && args.len() == 2 {
            let xty = self.operand_type(&args[0])?;
            let x = self.operand_scalar(&args[0])?.into_int_value();
            let Some(y) = self.int_peer(x, xty, &args[1])? else {
                return Ok(None);
            };
            let xt = x.get_type();
            let z = xt.const_zero();
            let b = &self.builder;
            // A signed MIN's wrapping negation has the right unsigned
            // magnitude, although its signed absolute value cannot fit.
            let magnitude = |v| -> R<IntValue<'ctx>> {
                if it.signed() {
                    let neg = b
                        .build_int_compare(IntPredicate::SLT, v, z, "")
                        .map_err(e)?;
                    let mag = b.build_int_sub(z, v, "").map_err(e)?;
                    Ok(b.build_select(neg, mag, v, "").map_err(e)?.into_int_value())
                } else {
                    Ok(v)
                }
            };
            let (x, y) = (magnitude(x)?, magnitude(y)?);
            let (ox, oy) = (x, y);
            let pre = b.get_insert_block().ok_or("no block")?;
            let f = self.cur_fn()?;
            let head = self.llcx.append_basic_block(f, "gcd.head");
            let body = self.llcx.append_basic_block(f, "gcd.body");
            let done = self.llcx.append_basic_block(f, "gcd.done");
            b.build_unconditional_branch(head).map_err(e)?;
            b.position_at_end(head);
            let a = b.build_phi(xt, "gcd.a").map_err(e)?;
            let r = b.build_phi(xt, "gcd.b").map_err(e)?;
            let av = a.as_basic_value().into_int_value();
            let rv = r.as_basic_value().into_int_value();
            let more = b
                .build_int_compare(IntPredicate::NE, rv, z, "")
                .map_err(e)?;
            b.build_conditional_branch(more, body, done).map_err(e)?;
            b.position_at_end(body);
            let next = b.build_int_unsigned_rem(av, rv, "").map_err(e)?;
            b.build_unconditional_branch(head).map_err(e)?;
            a.add_incoming(&[(&x, pre), (&rv, body)]);
            r.add_incoming(&[(&y, pre), (&next, body)]);
            b.position_at_end(done);
            if method == "is_coprime" {
                let one = xt.const_int(1, false);
                let eq = b
                    .build_int_compare(IntPredicate::EQ, av, one, "")
                    .map_err(e)?;
                self.store_bool(dest, eq)?;
                return Ok(Some(()));
            }
            let result = if method == "lcm" {
                // lcm(0, b) = 0; else |a|/gcd * |b| with overflow trap.
                let zero_gcd = b
                    .build_int_compare(IntPredicate::EQ, av, z, "")
                    .map_err(e)?;
                let safe_gcd = b
                    .build_select(zero_gcd, xt.const_int(1, false), av, "")
                    .map_err(e)?
                    .into_int_value();
                let q = b.build_int_unsigned_div(ox, safe_gcd, "").map_err(e)?;
                let prod = self.builder.build_int_mul(q, oy, "").map_err(e)?;
                let oy_zero_pre = b
                    .build_int_compare(IntPredicate::EQ, oy, z, "")
                    .map_err(e)?;
                let safe_oy = b
                    .build_select(oy_zero_pre, xt.const_int(1, false), oy, "")
                    .map_err(e)?
                    .into_int_value();
                let back = b.build_int_unsigned_div(prod, safe_oy, "").map_err(e)?;
                let ok = b
                    .build_int_compare(IntPredicate::EQ, back, q, "")
                    .map_err(e)?;
                let oy_zero = b
                    .build_int_compare(IntPredicate::EQ, oy, z, "")
                    .map_err(e)?;
                let ok = b.build_or(ok, oy_zero, "").map_err(e)?;
                let selected = b.build_select(zero_gcd, z, prod, "");
                self.abort_unless(ok, "integer overflow")?;
                selected.map_err(e)?.into_int_value()
            } else {
                av
            };
            if it.signed() {
                let fits = self
                    .builder
                    .build_int_compare(IntPredicate::SGE, result, z, "")
                    .map_err(e)?;
                self.abort_unless(fits, "integer overflow")?;
            }
            self.store_int_as(dest, result, it.signed())?;
            return Ok(Some(()));
        }
        if matches!(
            method,
            "ilog2"
                | "ilog10"
                | "ilog"
                | "checked_ilog2"
                | "checked_ilog10"
                | "checked_ilog"
                | "bit_length"
        ) {
            return self.int_ilog(it, method, args, dest);
        }
        // At every width, 128 bits included (B-2026-10-15-74).
        if let ("rotate_left" | "rotate_right" | "partial_cmp", [_, y]) = (method, args) {
            let x = self.operand_scalar(&args[0])?.into_int_value();
            let xt = x.get_type();
            if method == "partial_cmp" {
                let xty = self.operand_type(&args[0])?;
                let Some(y) = self.int_peer(x, xty, y)? else {
                    return Ok(None);
                };
                self.int_partial_cmp(x, y, it.signed(), dest)?;
                return Ok(Some(()));
            }
            // A funnel shift of `x` with itself: the amount is taken modulo
            // the width, as Rust's `rotate_left` (B-2026-10-15-67).
            let n = self.operand_scalar(y)?.into_int_value();
            let n = self
                .builder
                .build_int_cast_sign_flag(n, xt, false, "")
                .map_err(e)?;
            let fsh = if method == "rotate_left" {
                "fshl"
            } else {
                "fshr"
            };
            let v = self.int_intrinsic(fsh, &[x.into(), x.into(), n.into()], xt)?;
            self.store_int_as(dest, v, false)?;
            return Ok(Some(()));
        }
        // The rest run at 128 bits too, but for these two, whose lowering
        // is 64-bit (B-2026-10-19-27). The Euclidean pair runs at every
        // width (B-2026-11-13-5).
        if it.bits() > 64 && matches!(method, "bits_as_f64" | "bits_as_f32") {
            return Ok(None);
        }
        let x = self.operand_scalar(&args[0])?.into_int_value();
        let xt = x.get_type();
        let f = self.llcx.bool_type().const_zero();
        match (method, &args[1..]) {
            // The width's bytes or bits reversed (B-2026-10-19-27).
            ("swap_bytes" | "reverse_bits", []) => {
                let v = if method == "reverse_bits" {
                    self.int_intrinsic("bitreverse", &[x.into()], xt)?
                } else if it.bits() > 8 {
                    self.int_intrinsic("bswap", &[x.into()], xt)?
                } else {
                    x
                };
                self.store_int_as(dest, v, it.signed())?;
            }
            // Unsigned only (the checker's rule): `1` for `0` and `1`, else
            // `1 << (bits - ctlz(x - 1))`, an overflow when that is the width.
            ("next_power_of_two", []) => {
                let one = xt.const_int(1, false);
                let b = &self.builder;
                let small = b
                    .build_int_compare(IntPredicate::ULE, x, one, "")
                    .map_err(e)?;
                let xm1 = b.build_int_sub(x, one, "").map_err(e)?;
                let lz = self.int_intrinsic("ctlz", &[xm1.into(), f.into()], xt)?;
                let b = &self.builder;
                let top = b
                    .build_int_compare(IntPredicate::EQ, lz, xt.const_zero(), "")
                    .map_err(e)?;
                let not_small = b.build_not(small, "").map_err(e)?;
                let over = b.build_and(top, not_small, "").map_err(e)?;
                let fine = b.build_not(over, "").map_err(e)?;
                self.abort_unless(fine, "integer overflow")?;
                let b = &self.builder;
                let w = xt.const_int(u64::from(it.bits()), false);
                let sh = b.build_int_sub(w, lz, "").map_err(e)?;
                // A shift by the width is poison; that lane is either
                // `small` or has aborted, so any in-range amount does.
                let sh = b
                    .build_select(top, xt.const_zero(), sh, "")
                    .map_err(e)?
                    .into_int_value();
                let p = b.build_left_shift(one, sh, "").map_err(e)?;
                let v = b
                    .build_select(small, one, p, "")
                    .map_err(e)?
                    .into_int_value();
                self.store_int_as(dest, v, false)?;
            }
            // The floor of the square root, at most 64 bits (the checker's
            // rule), a negative signed value an abort as Rust's panic. The
            // f64 root of such a value is within one of the true one, so
            // it is stepped down while its square passes the value and up
            // while the next square does not, the squares at 128 bits so
            // none overflows (B-2026-11-20-44).
            ("isqrt", []) if it.bits() <= 64 => {
                if it.signed() {
                    let nonneg = self
                        .builder
                        .build_int_compare(IntPredicate::SGE, x, xt.const_zero(), "")
                        .map_err(e)?;
                    self.abort_unless(
                        nonneg,
                        "argument of integer square root cannot be negative",
                    )?;
                }
                let i64t = self.llcx.i64_type();
                let i128t = self.llcx.i128_type();
                let f64t = self.llcx.f64_type();
                let b = &self.builder;
                let w = b.build_int_cast_sign_flag(x, i64t, false, "").map_err(e)?;
                let fx = b.build_unsigned_int_to_float(w, f64t, "").map_err(e)?;
                let s = self.float_intrinsic("sqrt", &[fx])?;
                let b = &self.builder;
                let r = b.build_float_to_unsigned_int(s, i64t, "").map_err(e)?;
                let r0 = b.build_int_z_extend(r, i128t, "").map_err(e)?;
                let v = b.build_int_z_extend(w, i128t, "").map_err(e)?;
                let one = i128t.const_int(1, false);
                // The root is almost always right already: `r*r <= v <
                // (r+1)*(r+1)`, two squares independent of each other and
                // used only by a branch, so the common path does not wait
                // on them. The steps below run only on a miss, out of line
                // (B-2026-12-02-217: as a select chain on every call, three
                // dependent 128-bit squares made `isqrt` 2.3x the
                // hand-corrected root). Below `u64` the root is at most
                // 3037000499, so both squares fit 64 bits unsigned; only a
                // `u64` root can reach 2^32 and takes them at 128.
                let (fr, fv, fone) = if !it.signed() && it.bits() == 64 {
                    (r0, v, one)
                } else {
                    (r, w, i64t.const_int(1, false))
                };
                let r0p = b.build_int_add(fr, fone, "").map_err(e)?;
                let sq0 = b.build_int_mul(fr, fr, "").map_err(e)?;
                let sq1 = b.build_int_mul(r0p, r0p, "").map_err(e)?;
                let lo = b
                    .build_int_compare(IntPredicate::ULE, sq0, fv, "")
                    .map_err(e)?;
                let hi = b
                    .build_int_compare(IntPredicate::UGT, sq1, fv, "")
                    .map_err(e)?;
                let exact = b.build_and(lo, hi, "").map_err(e)?;
                let f = self.cur_fn()?;
                let from = self.builder.get_insert_block().ok_or("no block")?;
                let (fix, done) = (
                    self.llcx.append_basic_block(f, "isqrt.fix"),
                    self.llcx.append_basic_block(f, "isqrt.done"),
                );
                let br = self
                    .builder
                    .build_conditional_branch(exact, done, fix)
                    .map_err(e)?;
                self.likely_first(br)?;
                self.builder.position_at_end(fix);
                let b = &self.builder;
                let mut r = r0;
                for _ in 0..2 {
                    let sq = b.build_int_mul(r, r, "").map_err(e)?;
                    let over = b
                        .build_int_compare(IntPredicate::UGT, sq, v, "")
                        .map_err(e)?;
                    let step = b.build_int_z_extend(over, i128t, "").map_err(e)?;
                    r = b.build_int_sub(r, step, "").map_err(e)?;
                }
                let r1 = b.build_int_add(r, one, "").map_err(e)?;
                let sq = b.build_int_mul(r1, r1, "").map_err(e)?;
                let under = b
                    .build_int_compare(IntPredicate::ULE, sq, v, "")
                    .map_err(e)?;
                let step = b.build_int_z_extend(under, i128t, "").map_err(e)?;
                let r = b.build_int_add(r, step, "").map_err(e)?;
                b.build_unconditional_branch(done).map_err(e)?;
                let fixed = b.get_insert_block().ok_or("no block")?;
                b.position_at_end(done);
                let phi = b.build_phi(i128t, "").map_err(e)?;
                phi.add_incoming(&[(&r0, from), (&r, fixed)]);
                let r = phi.as_basic_value().into_int_value();
                let r = self.builder.build_int_truncate(r, xt, "").map_err(e)?;
                self.store_int_as(dest, r, it.signed())?;
            }
            ("pow", [y]) if it.bits() > 64 => {
                let n = self.operand_scalar(y)?.into_int_value();
                let (v, o) = self.int_pow_overflowing(x, n, it.signed())?;
                let fine = self.builder.build_not(o, "").map_err(e)?;
                self.abort_unless(fine, "integer overflow")?;
                self.store_int_as(dest, v, it.signed())?;
            }
            ("to_f64" | "to_f32", []) => {
                let dty = self.place_type(dest)?;
                let ft = self.llvm_ty(dty)?.into_float_type();
                let v = if it.signed() {
                    self.builder.build_signed_int_to_float(x, ft, "")
                } else {
                    self.builder.build_unsigned_int_to_float(x, ft, "")
                }
                .map_err(e)?;
                let d = self.place_ptr(dest)?;
                self.store(d, v.into())?;
            }
            (
                "trailing_zeros" | "leading_zeros" | "trailing_ones" | "leading_ones"
                | "count_ones" | "count_zeros",
                [],
            ) => {
                let v = match method {
                    // A ones count is the zeros count of the complement.
                    "trailing_ones" | "leading_ones" => {
                        let nx = self.builder.build_not(x, "").map_err(e)?;
                        let op = if method == "trailing_ones" {
                            "cttz"
                        } else {
                            "ctlz"
                        };
                        self.int_intrinsic(op, &[nx.into(), f.into()], xt)?
                    }
                    "trailing_zeros" => self.int_intrinsic("cttz", &[x.into(), f.into()], xt)?,
                    "leading_zeros" => self.int_intrinsic("ctlz", &[x.into(), f.into()], xt)?,
                    "count_ones" => self.int_intrinsic("ctpop", &[x.into()], xt)?,
                    _ => {
                        let n = self.int_intrinsic("ctpop", &[x.into()], xt)?;
                        let w = xt.const_int(u64::from(it.bits()), false);
                        self.builder.build_int_sub(w, n, "").map_err(e)?
                    }
                };
                self.store_int_as(dest, v, false)?;
            }
            ("is_power_of_two", []) => {
                let b = &self.builder;
                let z = xt.const_zero();
                let pos = b
                    .build_int_compare(
                        if it.signed() {
                            IntPredicate::SGT
                        } else {
                            IntPredicate::NE
                        },
                        x,
                        z,
                        "",
                    )
                    .map_err(e)?;
                let m = b.build_int_sub(x, xt.const_int(1, false), "").map_err(e)?;
                let a = b.build_and(x, m, "").map_err(e)?;
                let single = b.build_int_compare(IntPredicate::EQ, a, z, "").map_err(e)?;
                let v = b.build_and(pos, single, "").map_err(e)?;
                self.store_bool(dest, v)?;
            }
            ("pow", [y]) => {
                let a = self
                    .builder
                    .build_int_cast_sign_flag(x, self.llcx.i64_type(), it.signed(), "")
                    .map_err(e)?;
                let yt = self.operand_type(y)?;
                let ys = matches!(self.tys.kind(yt), TyKind::Int(t) if t.signed());
                let ev = self.operand_scalar(y)?.into_int_value();
                let ev = self
                    .builder
                    .build_int_cast_sign_flag(ev, self.llcx.i64_type(), ys, "")
                    .map_err(e)?;
                let slot = self.entry_slot(8, "pow")?;
                let bits = self.llcx.i32_type().const_int(u64::from(it.bits()), false);
                let sg = self.llcx.i8_type().const_int(u64::from(it.signed()), false);
                let r = self.rt_u8(
                    "ipow",
                    &[a.into(), ev.into(), bits.into(), sg.into(), slot.into()],
                )?;
                let ok = self.is_zero(r)?;
                self.abort_unless(ok, "integer overflow")?;
                let v = self.load_i64(slot)?;
                self.store_int_as(dest, v, it.signed())?;
            }
            ("clamp", [l, h]) => {
                let t = self.operand_type(&args[0])?;
                let (Some(l), Some(h)) = (self.int_peer(x, t, l)?, self.int_peer(x, t, h)?) else {
                    return Ok(None);
                };
                let (lp, gp) = if it.signed() {
                    (IntPredicate::SLT, IntPredicate::SGT)
                } else {
                    (IntPredicate::ULT, IntPredicate::UGT)
                };
                let b = &self.builder;
                let lt = b.build_int_compare(lp, x, l, "").map_err(e)?;
                let gt = b.build_int_compare(gp, x, h, "").map_err(e)?;
                let v = b.build_select(gt, h, x, "").map_err(e)?.into_int_value();
                let v = b.build_select(lt, l, v, "").map_err(e)?.into_int_value();
                self.store_int_as(dest, v, it.signed())?;
            }
            ("to_ne_bytes" | "to_le_bytes" | "to_be_bytes", []) => {
                // The integer's bytes, little-endian in memory; `to_be`
                // swaps them first.
                let v = if method == "to_be_bytes" && it.bits() > 8 {
                    self.int_intrinsic("bswap", &[x.into()], xt)?
                } else {
                    x
                };
                let d = self.place_ptr(dest)?;
                self.store(d, v.into())?;
            }
            ("rem_euclid" | "div_euclid", [y]) => {
                let t = self.operand_type(&args[0])?;
                let Some(y) = self.int_peer(x, t, y)? else {
                    return Ok(None);
                };
                let z = xt.const_zero();
                let nz = self
                    .builder
                    .build_int_compare(IntPredicate::NE, y, z, "")
                    .map_err(e)?;
                self.abort_unless(nz, "division by zero")?;
                let b = &self.builder;
                let v = if it.signed() {
                    // `MIN % -1` is undefined in LLVM and 0 by the rule; a
                    // divisor of 1 gives that remainder.
                    let m1 = b
                        .build_int_compare(IntPredicate::EQ, y, xt.const_all_ones(), "")
                        .map_err(e)?;
                    let safe = b
                        .build_select(m1, xt.const_int(1, false), y, "")
                        .map_err(e)?
                        .into_int_value();
                    let r = b.build_int_signed_rem(x, safe, "").map_err(e)?;
                    let neg = b
                        .build_int_compare(IntPredicate::SLT, r, z, "")
                        .map_err(e)?;
                    let ypos = b
                        .build_int_compare(IntPredicate::SGT, y, z, "")
                        .map_err(e)?;
                    if method == "rem_euclid" {
                        let up = b.build_int_add(r, y, "").map_err(e)?;
                        let dn = b.build_int_sub(r, y, "").map_err(e)?;
                        let fixed = b.build_select(ypos, up, dn, "").map_err(e)?;
                        b.build_select(neg, fixed, r.into(), "")
                            .map_err(e)?
                            .into_int_value()
                    } else {
                        // `MIN` of the width, built at the width so a
                        // 128-bit one does not overflow a `u64` shift.
                        let min = b
                            .build_left_shift(
                                xt.const_int(1, false),
                                xt.const_int(u64::from(it.bits() - 1), false),
                                "",
                            )
                            .map_err(e)?;
                        let at_min = b
                            .build_int_compare(IntPredicate::EQ, x, min, "")
                            .map_err(e)?;
                        let over = b.build_and(at_min, m1, "").map_err(e)?;
                        let fine = b.build_not(over, "").map_err(e)?;
                        self.abort_unless(fine, "integer overflow")?;
                        let b = &self.builder;
                        let safe2 = b
                            .build_select(over, xt.const_int(1, false), y, "")
                            .map_err(e)?
                            .into_int_value();
                        let q = b.build_int_signed_div(x, safe2, "").map_err(e)?;
                        let one = xt.const_int(1, false);
                        let qm = b.build_int_sub(q, one, "").map_err(e)?;
                        let qp = b.build_int_add(q, one, "").map_err(e)?;
                        let fixed = b.build_select(ypos, qm, qp, "").map_err(e)?;
                        b.build_select(neg, fixed, q.into(), "")
                            .map_err(e)?
                            .into_int_value()
                    }
                } else if method == "rem_euclid" {
                    b.build_int_unsigned_rem(x, y, "").map_err(e)?
                } else {
                    b.build_int_unsigned_div(x, y, "").map_err(e)?
                };
                self.store_int_as(dest, v, it.signed())?;
            }
            // The quotient rounded up: the truncated one, one more when a
            // remainder is left with the divisor's sign. It traps as `/`
            // does, on a zero divisor and on the signed `MIN.div_ceil(-1)`
            // (B-2026-11-21-56).
            ("div_ceil", [y]) => {
                let t = self.operand_type(&args[0])?;
                let Some(y) = self.int_peer(x, t, y)? else {
                    return Ok(None);
                };
                let z = xt.const_zero();
                let one = xt.const_int(1, false);
                let nz = self
                    .builder
                    .build_int_compare(IntPredicate::NE, y, z, "")
                    .map_err(e)?;
                self.abort_unless(nz, "division by zero")?;
                let v = if it.signed() {
                    let b = &self.builder;
                    let m1 = b
                        .build_int_compare(IntPredicate::EQ, y, xt.const_all_ones(), "")
                        .map_err(e)?;
                    let min = b
                        .build_left_shift(one, xt.const_int(u64::from(it.bits() - 1), false), "")
                        .map_err(e)?;
                    let at_min = b
                        .build_int_compare(IntPredicate::EQ, x, min, "")
                        .map_err(e)?;
                    let over = b.build_and(at_min, m1, "").map_err(e)?;
                    let fine = b.build_not(over, "").map_err(e)?;
                    self.abort_unless(fine, "integer overflow")?;
                    let b = &self.builder;
                    // A divisor of 1 where the trap fired keeps the
                    // division defined on that path.
                    let safe = b
                        .build_select(over, one, y, "")
                        .map_err(e)?
                        .into_int_value();
                    let q = b.build_int_signed_div(x, safe, "").map_err(e)?;
                    let r = b.build_int_signed_rem(x, safe, "").map_err(e)?;
                    let left = b.build_int_compare(IntPredicate::NE, r, z, "").map_err(e)?;
                    // Same sign: `r ^ y` is not negative.
                    let xor = b.build_xor(r, safe, "").map_err(e)?;
                    let same = b
                        .build_int_compare(IntPredicate::SGE, xor, z, "")
                        .map_err(e)?;
                    let up = b.build_and(left, same, "").map_err(e)?;
                    let up = b.build_int_z_extend(up, xt, "").map_err(e)?;
                    b.build_int_add(q, up, "").map_err(e)?
                } else {
                    let b = &self.builder;
                    let q = b.build_int_unsigned_div(x, y, "").map_err(e)?;
                    let r = b.build_int_unsigned_rem(x, y, "").map_err(e)?;
                    let left = b.build_int_compare(IntPredicate::NE, r, z, "").map_err(e)?;
                    let up = b.build_int_z_extend(left, xt, "").map_err(e)?;
                    b.build_int_add(q, up, "").map_err(e)?
                };
                self.store_int_as(dest, v, it.signed())?;
            }
            ("bits_as_f64", []) => {
                let w = self
                    .builder
                    .build_int_cast_sign_flag(x, self.llcx.i64_type(), it.signed(), "")
                    .map_err(e)?;
                let v = self
                    .builder
                    .build_bit_cast(w, self.llcx.f64_type(), "")
                    .map_err(e)?
                    .into_float_value();
                self.store_float_as(dest, v)?;
            }
            ("bits_as_f32", []) => {
                let w = self
                    .builder
                    .build_int_cast_sign_flag(x, self.llcx.i32_type(), it.signed(), "")
                    .map_err(e)?;
                let v = self
                    .builder
                    .build_bit_cast(w, self.llcx.f32_type(), "")
                    .map_err(e)?
                    .into_float_value();
                self.store_float_as(dest, v)?;
            }
            _ => return Ok(None),
        }
        Ok(Some(()))
    }

    /// A libm function of one float, at the float's width.
    fn libm(
        &self,
        name: &str,
        x: FloatValue<'ctx>,
        y: Option<FloatValue<'ctx>>,
    ) -> R<FloatValue<'ctx>> {
        let ft = x.get_type();
        let narrow = ft == self.llcx.f32_type();
        let name = if narrow {
            format!("{name}f")
        } else {
            name.to_string()
        };
        let params: Vec<_> = std::iter::repeat_n(ft.into(), 1 + usize::from(y.is_some())).collect();
        let f = self.extern_fn(&name, ft.fn_type(&params, false));
        let mut vals: Vec<BasicMetadataValueEnum> = vec![x.into()];
        if let Some(y) = y {
            vals.push(y.into());
        }
        let call = self.builder.build_call(f, &vals, "").map_err(e)?;
        // Not a builtin: LLVM would fold a constant argument with its own
        // correctly rounded math, where libm (and the interpreter, which
        // calls it) can differ by an ulp.
        let nobuiltin = self.llcx.create_enum_attribute(
            inkwell::attributes::Attribute::get_named_enum_kind_id("nobuiltin"),
            0,
        );
        call.add_attribute(inkwell::attributes::AttributeLoc::Function, nobuiltin);
        Ok(call.try_as_basic_value().unwrap_basic().into_float_value())
    }

    /// The float argument `y` as a peer of the receiver `x` (of type
    /// `xt`): the same type, or a literal (`f64` or an unsuffixed integer)
    /// converted to `x`'s width.
    fn float_peer(
        &mut self,
        x: FloatValue<'ctx>,
        xt: Ty,
        y: &Operand,
    ) -> R<Option<FloatValue<'ctx>>> {
        let yt = self.operand_type(y)?;
        let v = self.operand_scalar(y)?;
        if yt == xt {
            return Ok(Some(self.float_of(v, xt)?));
        }
        let to = x.get_type();
        Ok(match (self.tys.kind(yt), y) {
            (TyKind::Float(_), Operand::Const(_)) => {
                let v = self.float_of(v, yt)?;
                Some(self.builder.build_float_cast(v, to, "").map_err(e)?)
            }
            (TyKind::Int(it), Operand::Const(_)) => Some(
                if it.signed() {
                    self.builder
                        .build_signed_int_to_float(v.into_int_value(), to, "")
                } else {
                    self.builder
                        .build_unsigned_int_to_float(v.into_int_value(), to, "")
                }
                .map_err(e)?,
            ),
            _ => None,
        })
    }

    /// An integer's `partial_cmp`: always `Some` of the `Ordering`.
    fn int_partial_cmp(
        &mut self,
        x: IntValue<'ctx>,
        y: IntValue<'ctx>,
        signed: bool,
        dest: &Place,
    ) -> R<()> {
        let dty = self.place_type(dest)?;
        let d = self.place_ptr(dest)?;
        let (some, _) = self.option_variants(dty)?;
        let ot = self
            .tys
            .field_ty(dty, Some(some), 0)
            .ok_or("an option without a payload")?;
        let (lt, gt) = if signed {
            (IntPredicate::SLT, IntPredicate::SGT)
        } else {
            (IntPredicate::ULT, IntPredicate::UGT)
        };
        let b = &self.builder;
        let i32t = self.llcx.i32_type();
        let l = b.build_int_compare(lt, x, y, "").map_err(e)?;
        let g = b.build_int_compare(gt, x, y, "").map_err(e)?;
        let l = b.build_int_z_extend(l, i32t, "").map_err(e)?;
        let g = b.build_int_z_extend(g, i32t, "").map_err(e)?;
        let o = b.build_int_sub(g, l, "").map_err(e)?;
        self.store_tag(d, dty, some)?;
        let q = self.offset(d, self.field_offset(dty, Some(some), 0)?)?;
        self.store_ordering(q, ot, o)
    }

    /// `x.partial_cmp(y)`: `Some` of the `Ordering`, or `None` when either
    /// side is NaN (B-2026-10-15-68).
    fn float_partial_cmp(
        &mut self,
        x: FloatValue<'ctx>,
        y: FloatValue<'ctx>,
        dest: &Place,
    ) -> R<()> {
        use inkwell::FloatPredicate as P;
        let dty = self.place_type(dest)?;
        let d = self.place_ptr(dest)?;
        let (some, none) = self.option_variants(dty)?;
        let ot = self
            .tys
            .field_ty(dty, Some(some), 0)
            .ok_or("an option without a payload")?;
        let b = &self.builder;
        let i32t = self.llcx.i32_type();
        let lt = b.build_float_compare(P::OLT, x, y, "").map_err(e)?;
        let gt = b.build_float_compare(P::OGT, x, y, "").map_err(e)?;
        let lt = b.build_int_z_extend(lt, i32t, "").map_err(e)?;
        let gt = b.build_int_z_extend(gt, i32t, "").map_err(e)?;
        let o = b.build_int_sub(gt, lt, "").map_err(e)?;
        let ordered = b.build_float_compare(P::ORD, x, y, "").map_err(e)?;
        self.store_tag(d, dty, none)?;
        self.if_then(ordered, |cx| {
            cx.store_tag(d, dty, some)?;
            let q = cx.offset(d, cx.field_offset(dty, Some(some), 0)?)?;
            cx.store_ordering(q, ot, o)
        })
    }

    /// IEEE-754 classification (B-2026-10-20-20), as Rust's: NaN is the
    /// unordered self-compare, infinity compares `|x|` with `inf`, and the
    /// sign is the sign bit, so a NaN or a zero has one too.
    fn float_class(&mut self, method: &str, x: FloatValue<'ctx>, dest: &Place) -> R<()> {
        use inkwell::{FloatPredicate as F, IntPredicate as I};
        let ft = x.get_type();
        let inf = ft.const_float(f64::INFINITY);
        let bit = match method {
            "is_nan" => self
                .builder
                .build_float_compare(F::UNO, x, x, "")
                .map_err(e)?,
            "is_infinite" | "is_finite" => {
                let a = self.float_intrinsic("fabs", &[x])?;
                let p = if method == "is_infinite" {
                    F::OEQ
                } else {
                    F::ONE
                };
                self.builder.build_float_compare(p, a, inf, "").map_err(e)?
            }
            _ => {
                let it = if ft == self.llcx.f32_type() {
                    self.llcx.i32_type()
                } else {
                    self.llcx.i64_type()
                };
                let n = self
                    .builder
                    .build_bit_cast(x, it, "")
                    .map_err(e)?
                    .into_int_value();
                let p = if method == "is_sign_negative" {
                    I::SLT
                } else {
                    I::SGE
                };
                self.builder
                    .build_int_compare(p, n, it.const_zero(), "")
                    .map_err(e)?
            }
        };
        self.store_bool(dest, bit)
    }

    fn float_op(
        &mut self,
        ft: FloatTy,
        method: &str,
        args: &[Operand],
        dest: &Place,
    ) -> R<Option<()>> {
        let _ = ft;
        let xt = self.operand_type(&args[0])?;
        let x = self.operand_scalar(&args[0])?;
        let x = self.float_of(x, xt)?;
        if args.len() == 1 {
            if let Some(()) = self.float_to_int(method, x, dest)? {
                return Ok(Some(()));
            }
        }
        if let ("partial_cmp", [y]) = (method, &args[1..]) {
            let Some(y) = self.float_peer(x, xt, y)? else {
                return Ok(None);
            };
            return self.float_partial_cmp(x, y, dest).map(Some);
        }
        if args.len() == 1
            && matches!(
                method,
                "is_nan" | "is_infinite" | "is_finite" | "is_sign_negative" | "is_sign_positive"
            )
        {
            return self.float_class(method, x, dest).map(Some);
        }
        let f64t = self.llcx.f64_type();
        let f32t = self.llcx.f32_type();
        let b = &self.builder;
        let v: FloatValue = match (method, &args[1..]) {
            ("to_bits", []) => {
                let w = if x.get_type() == f64t {
                    x
                } else {
                    b.build_float_ext(x, f64t, "").map_err(e)?
                };
                let bits = b
                    .build_bit_cast(w, self.llcx.i64_type(), "")
                    .map_err(e)?
                    .into_int_value();
                self.store_int_as(dest, bits, false)?;
                return Ok(Some(()));
            }
            ("to_bits32", []) => {
                let w = if x.get_type() == f32t {
                    x
                } else {
                    b.build_float_trunc(x, f32t, "").map_err(e)?
                };
                let bits = b
                    .build_bit_cast(w, self.llcx.i32_type(), "")
                    .map_err(e)?
                    .into_int_value();
                self.store_int_as(dest, bits, false)?;
                return Ok(Some(()));
            }
            (
                "sin" | "cos" | "tan" | "exp" | "ln" | "log2" | "log10" | "asin" | "acos" | "atan"
                | "sinh" | "cosh" | "tanh" | "asinh" | "acosh" | "atanh" | "cbrt" | "exp2"
                | "exp_m1" | "ln_1p" | "trunc",
                [],
            ) => {
                // Computed at the destination's width, as the interpreter's
                // `float_unary`.
                let x = self.at_dest_width(x, dest)?;
                let name = match method {
                    "ln" => "log",
                    "exp_m1" => "expm1",
                    "ln_1p" => "log1p",
                    m => m,
                };
                self.libm(name, x, None)?
            }
            ("powi", [y]) => {
                let yt = self.operand_type(y)?;
                if !matches!(self.tys.kind(yt), TyKind::Int(_)) {
                    return Ok(None);
                }
                let n = self.operand_scalar(y)?.into_int_value();
                let x = self.at_dest_width(x, dest)?;
                self.powi_by_squaring(x, n)?
            }
            ("pow" | "atan2" | "hypot" | "copysign", [y]) => {
                let yt = self.operand_type(y)?;
                if !matches!(self.tys.kind(yt), TyKind::Float(_)) {
                    return Ok(None);
                }
                let y = self.operand_scalar(y)?;
                let y = self.float_of(y, yt)?;
                let x = self.at_dest_width(x, dest)?;
                let y = self.at_dest_width(y, dest)?;
                let name = if method == "pow" { "pow" } else { method };
                self.libm(name, x, Some(y))?
            }
            // A narrow float's (a wide one's are `scalar_native`'s).
            ("abs" | "sqrt" | "floor" | "ceil" | "round", [])
                if self.narrow_float(xt).is_some() =>
            {
                let x = self.at_dest_width(x, dest)?;
                let name = if method == "abs" { "fabs" } else { method };
                self.float_intrinsic(name, &[x])?
            }
            ("max" | "min", [y]) if self.narrow_float(xt).is_some() => {
                let Some(y) = self.float_peer(x, xt, y)? else {
                    return Ok(None);
                };
                self.float_min_max(method, x, y)?
            }
            ("signum", []) => {
                // NaN stays NaN; anything else is 1 with its sign.
                let x = self.at_dest_width(x, dest)?;
                let one = x.get_type().const_float(1.0);
                let s = self.float_intrinsic("copysign", &[one, x])?;
                let nan = self
                    .builder
                    .build_float_compare(inkwell::FloatPredicate::UNO, x, x, "")
                    .map_err(e)?;
                self.builder
                    .build_select(nan, x, s, "")
                    .map_err(e)?
                    .into_float_value()
            }
            ("clamp", [l, h]) => {
                let (Some(l), Some(h)) = (self.float_peer(x, xt, l)?, self.float_peer(x, xt, h)?)
                else {
                    return Ok(None);
                };
                let b = &self.builder;
                let lt = b
                    .build_float_compare(inkwell::FloatPredicate::OLT, x, l, "")
                    .map_err(e)?;
                let gt = b
                    .build_float_compare(inkwell::FloatPredicate::OGT, x, h, "")
                    .map_err(e)?;
                let v = b.build_select(gt, h, x, "").map_err(e)?.into_float_value();
                b.build_select(lt, l, v, "").map_err(e)?.into_float_value()
            }
            ("rem_euclid" | "div_euclid", [y]) => {
                let Some(y) = self.float_peer(x, xt, y)? else {
                    return Ok(None);
                };
                let x = self.at_dest_width(x, dest)?;
                let y = self.at_dest_width(y, dest)?;
                let t = x.get_type();
                let b = &self.builder;
                let r = b.build_float_rem(x, y, "").map_err(e)?;
                let neg = b
                    .build_float_compare(inkwell::FloatPredicate::OLT, r, t.const_zero(), "")
                    .map_err(e)?;
                if method == "rem_euclid" {
                    let ay = self.float_intrinsic("fabs", &[y])?;
                    let b = &self.builder;
                    let up = b.build_float_add(r, ay, "").map_err(e)?;
                    b.build_select(neg, up, r, "")
                        .map_err(e)?
                        .into_float_value()
                } else {
                    let q = b.build_float_div(x, y, "").map_err(e)?;
                    let q = self.libm("trunc", q, None)?;
                    let b = &self.builder;
                    let ypos = b
                        .build_float_compare(inkwell::FloatPredicate::OGT, y, t.const_zero(), "")
                        .map_err(e)?;
                    let one = t.const_float(1.0);
                    let qm = b.build_float_sub(q, one, "").map_err(e)?;
                    let qp = b.build_float_add(q, one, "").map_err(e)?;
                    let fixed = b.build_select(ypos, qm, qp, "").map_err(e)?;
                    b.build_select(neg, fixed, q.into(), "")
                        .map_err(e)?
                        .into_float_value()
                }
            }
            ("recip" | "fract" | "to_degrees" | "to_radians", []) => {
                let x = self.at_dest_width(x, dest)?;
                let t = x.get_type();
                let narrow = t == f32t;
                let b = &self.builder;
                match method {
                    "recip" => b.build_float_div(t.const_float(1.0), x, "").map_err(e)?,
                    "fract" => {
                        let tr = self.libm("trunc", x, None)?;
                        self.builder.build_float_sub(x, tr, "").map_err(e)?
                    }
                    "to_degrees" => {
                        let k = if narrow {
                            f64::from(57.295_78_f32)
                        } else {
                            180.0f64 / std::f64::consts::PI
                        };
                        b.build_float_mul(x, t.const_float(k), "").map_err(e)?
                    }
                    _ => {
                        let k = if narrow {
                            f64::from(std::f32::consts::PI / 180.0f32)
                        } else {
                            std::f64::consts::PI / 180.0
                        };
                        b.build_float_mul(x, t.const_float(k), "").map_err(e)?
                    }
                }
            }
            _ => return Ok(None),
        };
        self.store_float_as(dest, v)?;
        Ok(Some(()))
    }

    /// `x` converted to the width of `dest`'s float type.
    /// `x.powi(n)` by repeated squaring, the reciprocal for a negative `n`:
    /// the multiplications the interpreter's `powi_by_squaring` does, in its
    /// order, so the two backends agree to the bit (B-2026-10-13-22).
    fn powi_by_squaring(&mut self, x: FloatValue<'ctx>, n: IntValue<'ctx>) -> R<FloatValue<'ctx>> {
        let ft = x.get_type();
        let it = n.get_type();
        let one = ft.const_float(1.0);
        let zero = it.const_zero();
        let f = self.cur_fn()?;
        let b = &self.builder;
        let neg = b
            .build_int_compare(IntPredicate::SLT, n, zero, "")
            .map_err(e)?;
        let flipped = b.build_int_sub(zero, n, "").map_err(e)?;
        let mag = b
            .build_select(neg, flipped, n, "")
            .map_err(e)?
            .into_int_value();
        let pre = b.get_insert_block().ok_or("no insert block")?;
        let head = self.llcx.append_basic_block(f, "powi");
        let step = self.llcx.append_basic_block(f, "powi.step");
        let done = self.llcx.append_basic_block(f, "powi.done");
        let b = &self.builder;
        b.build_unconditional_branch(head).map_err(e)?;
        b.position_at_end(head);
        let r = b.build_phi(ft, "r").map_err(e)?;
        let base = b.build_phi(ft, "b").map_err(e)?;
        let left = b.build_phi(it, "e").map_err(e)?;
        r.add_incoming(&[(&one, pre)]);
        base.add_incoming(&[(&x, pre)]);
        left.add_incoming(&[(&mag, pre)]);
        let (rv, bv, ev) = (
            r.as_basic_value().into_float_value(),
            base.as_basic_value().into_float_value(),
            left.as_basic_value().into_int_value(),
        );
        let more = b
            .build_int_compare(IntPredicate::NE, ev, zero, "")
            .map_err(e)?;
        b.build_conditional_branch(more, step, done).map_err(e)?;
        b.position_at_end(step);
        let low = b.build_and(ev, it.const_int(1, false), "").map_err(e)?;
        let odd = b
            .build_int_compare(IntPredicate::NE, low, zero, "")
            .map_err(e)?;
        let times = b.build_float_mul(rv, bv, "").map_err(e)?;
        let r2 = b
            .build_select(odd, times, rv, "")
            .map_err(e)?
            .into_float_value();
        let b2 = b.build_float_mul(bv, bv, "").map_err(e)?;
        let e2 = b
            .build_right_shift(ev, it.const_int(1, false), false, "")
            .map_err(e)?;
        r.add_incoming(&[(&r2, step)]);
        base.add_incoming(&[(&b2, step)]);
        left.add_incoming(&[(&e2, step)]);
        b.build_unconditional_branch(head).map_err(e)?;
        b.position_at_end(done);
        let inv = b.build_float_div(one, rv, "").map_err(e)?;
        Ok(b.build_select(neg, inv, rv, "")
            .map_err(e)?
            .into_float_value())
    }

    fn at_dest_width(&mut self, x: FloatValue<'ctx>, dest: &Place) -> R<FloatValue<'ctx>> {
        let dty = self.place_type(dest)?;
        let narrow = !matches!(self.tys.kind(dty), TyKind::Float(FloatTy::F64));
        let t = if narrow {
            self.llcx.f32_type()
        } else {
            self.llcx.f64_type()
        };
        self.builder.build_float_cast(x, t, "").map_err(e)
    }

    /// `Option.take(ref o)`: the value moves out and `None` is left;
    /// `Option.replace(ref o, v)` leaves `Some(v)`.
    fn option_take(&mut self, method: &str, args: &[Operand], dest: &Place) -> R<Option<()>> {
        let Some(recv) = args.first() else {
            return Ok(None);
        };
        let rt = self.operand_type(recv)?;
        let (TyKind::Ref(ot) | TyKind::MutRef(ot)) = self.tys.kind(rt) else {
            return Ok(None);
        };
        let at = self.ref_arg(recv)?;
        let d = self.place_ptr(dest)?;
        self.copy(d, at, ot)?;
        let (some, none) = self.option_variants(ot)?;
        match (method, &args[1..]) {
            ("take", []) => self.store_tag(at, ot, none)?,
            ("replace", [v]) => {
                let pt = self
                    .tys
                    .field_ty(ot, Some(some), 0)
                    .ok_or("an option without a payload")?;
                let src = self.operand_ptr(v)?;
                self.store_tag(at, ot, some)?;
                let q = self.offset(at, self.field_offset(ot, Some(some), 0)?)?;
                self.copy(q, src, pt)?;
            }
            _ => return Ok(None),
        }
        Ok(Some(()))
    }

    /// `mem.replace(ref a, v)`: the old value out, `v` in.
    fn mem_replace(&mut self, args: &[Operand], dest: &Place) -> R<Option<()>> {
        let [a, v] = args else {
            return Ok(None);
        };
        let rt = self.operand_type(a)?;
        let (TyKind::Ref(t) | TyKind::MutRef(t)) = self.tys.kind(rt) else {
            return Ok(None);
        };
        let at = self.ref_arg(a)?;
        let src = self.operand_ptr(v)?;
        let d = self.place_ptr(dest)?;
        self.copy(d, at, t)?;
        self.copy(at, src, t)?;
        Ok(Some(()))
    }
}
