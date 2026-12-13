//! Function values: the `Erase` cast that makes an erased `Fn` value, the
//! calls through a function item, closure or erased value, and the
//! adapters a native that takes a closure (`sort_by`, `sort_by_key`) hands
//! the runtime.
//!
//! An erased value is `{code, env, drop}` (`src/mir/layout.rs`). `code` is
//! a thunk `void(ptr ret, ptr env, i8 consume, ptr arg...)` built per body
//! and erased type: it calls the body with its environment (by reference,
//! or by value for a body that takes it so) and its arguments as the body
//! declares them. `env` is a heap block holding the closure's captures, or
//! null for a function item; `drop` drops them, or is null when they own
//! nothing. A call that consumes the value (`consume` 1) leaves the thunk
//! to drop and free the environment; the caller does not drop it again.
//! Reference semantics: the interpreter's `erase`, `call_erased` and
//! `call_callee` (`src/mir/interp.rs`).

use std::collections::HashMap;

use inkwell::attributes::{Attribute, AttributeLoc};
use inkwell::module::Linkage;
use inkwell::types::BasicMetadataTypeEnum;
use inkwell::values::{BasicMetadataValueEnum, FunctionValue, IntValue, PointerValue};
use inkwell::IntPredicate;

use super::{Cx, R};
use crate::mir::{coroutine, Body, Operand, Place, Ty, TyKind};

fn e<T: ToString>(x: T) -> String {
    x.to_string()
}

/// A deferred function: built after the bodies, like glue.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Shim {
    /// The thunk of body `name` behind an erased value of type `Ty`.
    Thunk(String, Ty),
    /// `i32 (ptr ctx, ptr a, ptr b)` for a `sort_by` comparator of type
    /// `Ty`, or (`by_key`) the key order of a `sort_by_key` key function.
    SortBy { f: Ty, by_key: bool, el: Ty },
    /// `void (ptr buf, i64 n, ptr ctx)`: the runtime's stable merge sort
    /// (`karac_mir_sort_ctx`) over `n` elements of `size` bytes, emitted
    /// with a direct call to that comparator so LLVM can inline it.
    MergeSort {
        f: Ty,
        by_key: bool,
        el: Ty,
        size: u64,
    },
    /// `void (ptr buf, ptr tmp, i64 n, ptr ctx, i64 width, i64 limit)`: a
    /// [`Shim::MergeSort`]'s passes of `width`, `2 * width`, ... below
    /// `limit`, between `buf` and `tmp`, ending in `buf`.
    MergeWidths {
        f: Ty,
        by_key: bool,
        el: Ty,
        size: u64,
    },
    /// `void (ptr buf, i64 n, ptr ctx)`: a [`Shim::MergeSort`] that first
    /// splits a long input of few distinct keys by partitioning
    /// ([`Shim::Partition`]), as the interpreter's `sort_order` does.
    PartSort {
        f: Ty,
        by_key: bool,
        el: Ty,
        size: u64,
    },
    /// `void (ptr buf, ptr tmp, ptr tags, i64 lo, i64 hi, ptr ctx, i64
    /// depth)`: one stable three-way partition of `buf[lo..hi]` around its
    /// middle element, then the same on the less and greater parts.
    Partition {
        f: Ty,
        by_key: bool,
        el: Ty,
        size: u64,
    },
    /// `i8 (ptr a, ptr b)`: the poll function of a task whose root is the
    /// resume body `resume` (`task.rs`).
    TaskPoll { resume: String, spawned: bool },
    /// `void (ptr ret, ptr data, ptr arg...)`: the method at `slot` of the
    /// program's vtable `vtable` (with `start`, its `dstart`), or its
    /// `clone` at `CLONE_SLOT`, on the value at `data` (`dyn_trait.rs`).
    DynSlot { vtable: u32, slot: u32, start: bool },
    /// `void (ptr out, i64 v)`: `f"{v}"` of a (`signed`) integer, written
    /// into a `String` from a `malloc` LLVM can see (`call.rs`).
    StringOfInt { signed: bool },
    /// `i64 (i64 v)`: the bytes `f"{v}"` of a (`signed`) integer takes,
    /// its digits and a sign (`call.rs`'s `format_direct`).
    IntLen { signed: bool },
    /// `void (ptr end, i64 v)`: `f"{v}"`'s bytes, written to end at `end`.
    IntWrite { signed: bool },
    /// `{ptr, i64} (ptr buf, i64 len, i64 cap)`: a full `Vec` or `String`
    /// buffer of `size`-byte elements grown by one, its new buffer and
    /// capacity (`seq.rs`'s `grow_by_one`). Cold and never inlined.
    GrowByOne { size: u64 },
    /// `{ptr, i64} (ptr buf, i64 len, i64 cap, i64 more)`: a `String`'s
    /// buffer with room made for `more` bytes, its new buffer and capacity
    /// (`seq.rs`'s `string_append`). Cold and never inlined, so an append
    /// site keeps no header slot of its own for the runtime's reserve.
    StrReserve,
}

#[derive(Default)]
pub(super) struct Shims<'ctx> {
    fns: HashMap<Shim, FunctionValue<'ctx>>,
    todo: Vec<(Shim, FunctionValue<'ctx>)>,
}

/// What a function-typed operand calls.
#[derive(Clone)]
pub(super) enum Callee<'ctx> {
    /// A body, with its environment's address when it is a closure (and
    /// whether the body takes the environment by value).
    Body {
        name: String,
        env: Option<(PointerValue<'ctx>, bool)>,
    },
    /// An erased value at this address; `consume` when moved into the call.
    Erased {
        at: PointerValue<'ctx>,
        ty: Ty,
        consume: bool,
    },
}

/// An argument: where its value is and the value's type at the call.
pub(super) type Arg<'ctx> = (PointerValue<'ctx>, Ty);

impl<'ctx> Cx<'ctx, '_> {
    pub(super) fn shims_pending(&self) -> bool {
        !self.shims.todo.is_empty()
    }

    pub(super) fn shim_fn(&mut self, s: Shim) -> FunctionValue<'ctx> {
        if let Some(&f) = self.shims.fns.get(&s) {
            return f;
        }
        let p = self.ptr_ty();
        let (name, ty) = match &s {
            Shim::Thunk(name, fty) => {
                let n = match self.tys.kind(*fty) {
                    TyKind::Fn { params, .. } => params.len(),
                    _ => 0,
                };
                let mut ps: Vec<BasicMetadataTypeEnum> =
                    vec![p.into(), p.into(), self.llcx.i8_type().into()];
                ps.extend((0..n).map(|_| BasicMetadataTypeEnum::from(p)));
                (
                    format!("thunk.{name}"),
                    self.llcx.void_type().fn_type(&ps, false),
                )
            }
            Shim::SortBy { f, by_key, .. } => (
                format!(
                    "{}.{}",
                    if *by_key { "sort_by_key" } else { "sort_by" },
                    self.tys.display(*f)
                ),
                self.llcx
                    .i32_type()
                    .fn_type(&[p.into(), p.into(), p.into()], false),
            ),
            Shim::MergeSort {
                f, by_key, size, ..
            } => (
                format!(
                    "merge_sort.{}.{}.{size}",
                    if *by_key { "by_key" } else { "by" },
                    self.tys.display(*f)
                ),
                self.llcx
                    .void_type()
                    .fn_type(&[p.into(), self.llcx.i64_type().into(), p.into()], false),
            ),
            Shim::MergeWidths {
                f, by_key, size, ..
            } => {
                let i = self.llcx.i64_type();
                (
                    format!(
                        "merge_widths.{}.{}.{size}",
                        if *by_key { "by_key" } else { "by" },
                        self.tys.display(*f)
                    ),
                    self.llcx.void_type().fn_type(
                        &[p.into(), p.into(), i.into(), p.into(), i.into(), i.into()],
                        false,
                    ),
                )
            }
            Shim::PartSort {
                f, by_key, size, ..
            } => (
                format!(
                    "part_sort.{}.{}.{size}",
                    if *by_key { "by_key" } else { "by" },
                    self.tys.display(*f)
                ),
                self.llcx
                    .void_type()
                    .fn_type(&[p.into(), self.llcx.i64_type().into(), p.into()], false),
            ),
            Shim::Partition {
                f, by_key, size, ..
            } => {
                let i = self.llcx.i64_type();
                (
                    format!(
                        "partition.{}.{}.{size}",
                        if *by_key { "by_key" } else { "by" },
                        self.tys.display(*f)
                    ),
                    self.llcx.void_type().fn_type(
                        &[
                            p.into(),
                            p.into(),
                            p.into(),
                            i.into(),
                            i.into(),
                            p.into(),
                            i.into(),
                            i.into(),
                            i.into(),
                            i.into(),
                        ],
                        false,
                    ),
                )
            }
            Shim::TaskPoll { resume, spawned } => (
                format!("poll.{}{resume}", if *spawned { "" } else { "root." }),
                self.llcx.i8_type().fn_type(&[p.into(), p.into()], false),
            ),
            Shim::DynSlot {
                vtable,
                slot,
                start,
            } => self.dyn_slot_sig(*vtable, *slot, *start),
            Shim::StringOfInt { signed } => (
                format!("string_of.{}64", if *signed { "i" } else { "u" }),
                self.llcx
                    .void_type()
                    .fn_type(&[p.into(), self.llcx.i64_type().into()], false),
            ),
            Shim::IntLen { signed } => (
                format!("int_len.{}64", if *signed { "i" } else { "u" }),
                self.llcx
                    .i64_type()
                    .fn_type(&[self.llcx.i64_type().into()], false),
            ),
            Shim::IntWrite { signed } => (
                format!("int_write.{}64", if *signed { "i" } else { "u" }),
                self.llcx
                    .void_type()
                    .fn_type(&[p.into(), self.llcx.i64_type().into()], false),
            ),
            Shim::GrowByOne { size } => {
                let i64t = self.llcx.i64_type();
                (
                    format!("grow1.{size}"),
                    self.llcx
                        .struct_type(&[p.into(), i64t.into()], false)
                        .fn_type(&[p.into(), i64t.into(), i64t.into()], false),
                )
            }
            Shim::StrReserve => {
                let i64t = self.llcx.i64_type();
                (
                    "str_reserve".to_string(),
                    self.llcx
                        .struct_type(&[p.into(), i64t.into()], false)
                        .fn_type(&[p.into(), i64t.into(), i64t.into(), i64t.into()], false),
                )
            }
        };
        let f = self.module.add_function(&name, ty, Some(Linkage::Internal));
        // The int-format shims stay out of line too: an f-string inlines
        // one loop per hole otherwise, each carrying the running offset,
        // and LSR grows as N^4 in the holes (B-2026-12-03-85).
        if matches!(
            s,
            Shim::GrowByOne { .. }
                | Shim::StrReserve
                | Shim::IntLen { .. }
                | Shim::IntWrite { .. }
                | Shim::StringOfInt { .. }
        ) {
            for a in ["noinline", "cold"] {
                let k = Attribute::get_named_enum_kind_id(a);
                f.add_attribute(
                    AttributeLoc::Function,
                    self.llcx.create_enum_attribute(k, 0),
                );
            }
        }
        self.shims.fns.insert(s.clone(), f);
        self.shims.todo.push((s, f));
        f
    }

    pub(super) fn finish_shims(&mut self) -> R<()> {
        while let Some((s, f)) = self.shims.todo.pop() {
            let entry = self.llcx.append_basic_block(f, "entry");
            self.builder.position_at_end(entry);
            let param = |i: u32| -> R<PointerValue<'ctx>> {
                Ok(f.get_nth_param(i)
                    .ok_or("a shim is missing a parameter")?
                    .into_pointer_value())
            };
            match s {
                Shim::Thunk(name, fty) => {
                    let TyKind::Fn { params, .. } = self.tys.kind(fty) else {
                        return Err("a thunk of a non-function type".into());
                    };
                    let (ret, env) = (param(0)?, param(1)?);
                    let consume = f
                        .get_nth_param(2)
                        .ok_or("a thunk has no consume flag")?
                        .into_int_value();
                    let args: Vec<Arg> = params
                        .iter()
                        .enumerate()
                        .map(|(i, t)| Ok((param(3 + i as u32)?, *t)))
                        .collect::<R<_>>()?;
                    if self.dyn_fns() {
                        self.build_dyn_thunk(&name, ret, env, consume, &args)?;
                    } else {
                        self.build_thunk(&name, ret, env, consume, &args)?;
                    }
                    self.builder.build_return(None).map_err(e)?;
                }
                Shim::DynSlot {
                    vtable,
                    slot,
                    start,
                } => self.build_dyn_slot(f, vtable, slot, start)?,
                Shim::SortBy { f: fty, by_key, el } => {
                    let (ctx, a, b) = (param(0)?, param(1)?, param(2)?);
                    let o = self.sort_by_order(fty, by_key, el, ctx, a, b)?;
                    self.builder.build_return(Some(&o)).map_err(e)?;
                }
                Shim::MergeSort {
                    f: fty,
                    by_key,
                    el,
                    size,
                } => {
                    let widths = self.shim_fn(Shim::MergeWidths {
                        f: fty,
                        by_key,
                        el,
                        size,
                    });
                    let n = f
                        .get_nth_param(1)
                        .ok_or("a merge sort has no length")?
                        .into_int_value();
                    self.build_merge_sort(widths, param(0)?, n, param(2)?, size)?;
                    self.builder.build_return(None).map_err(e)?;
                }
                Shim::MergeWidths {
                    f: fty,
                    by_key,
                    el,
                    size,
                } => {
                    let cmp = self.shim_fn(Shim::SortBy { f: fty, by_key, el });
                    let int = |i: u32| -> R<IntValue<'ctx>> {
                        Ok(f.get_nth_param(i)
                            .ok_or("merge passes are missing a parameter")?
                            .into_int_value())
                    };
                    let (n, width, limit) = (int(2)?, int(4)?, int(5)?);
                    self.build_merge_widths(
                        cmp,
                        param(0)?,
                        param(1)?,
                        n,
                        param(3)?,
                        width,
                        limit,
                        size,
                    )?;
                    self.builder.build_return(None).map_err(e)?;
                }
                Shim::PartSort {
                    f: fty,
                    by_key,
                    el,
                    size,
                } => {
                    let n = f
                        .get_nth_param(1)
                        .ok_or("a sort has no length")?
                        .into_int_value();
                    self.build_part_sort(fty, by_key, el, size, param(0)?, n, param(2)?)?;
                    self.builder.build_return(None).map_err(e)?;
                }
                Shim::Partition {
                    f: fty,
                    by_key,
                    el,
                    size,
                } => {
                    self.build_partition(f, fty, by_key, el, size)?;
                    self.builder.build_return(None).map_err(e)?;
                }
                Shim::TaskPoll { resume, spawned } => {
                    self.build_task_poll(f, &resume, spawned)?;
                }
                Shim::StringOfInt { signed } => {
                    let v = f
                        .get_nth_param(1)
                        .ok_or("string_of has no value")?
                        .into_int_value();
                    self.build_string_of_int(f, param(0)?, v, signed)?;
                    self.builder.build_return(None).map_err(e)?;
                }
                Shim::IntLen { signed } => {
                    let v = f
                        .get_nth_param(0)
                        .ok_or("int_len has no value")?
                        .into_int_value();
                    let (_, _, len) = self.int_digits(f, v, signed)?;
                    self.builder.build_return(Some(&len)).map_err(e)?;
                }
                Shim::IntWrite { signed } => {
                    let v = f
                        .get_nth_param(1)
                        .ok_or("int_write has no value")?
                        .into_int_value();
                    self.build_int_write(f, param(0)?, v, signed)?;
                    self.builder.build_return(None).map_err(e)?;
                }
                Shim::GrowByOne { size } => self.build_grow_by_one(f, size)?,
                Shim::StrReserve => self.build_str_reserve(f)?,
            }
        }
        Ok(())
    }

    /// The body a closure or function-item type names.
    pub(super) fn body_of_def(&self, ty: Ty) -> R<&'_ Body> {
        let def = match self.tys.kind(ty) {
            TyKind::Closure(def, _) | TyKind::FnDef(def) => def,
            _ => return Err(format!("`{}` names no body", self.tys.display(ty))),
        };
        let program = self.program;
        program
            .bodies
            .values()
            .find(|b| b.instance.def == def)
            .ok_or_else(|| format!("no body for `{}`", self.tys.display(ty)))
    }

    /// Whether `body` (a closure's) takes its environment by value.
    fn env_by_value(&self, body: &Body) -> bool {
        body.args().next().is_some_and(|l| {
            !matches!(
                self.tys.kind(body.local(l).ty),
                TyKind::Ref(_) | TyKind::MutRef(_)
            )
        })
    }

    /// What the function-typed operand `op` calls.
    pub(super) fn callee_of(&mut self, op: &Operand) -> R<Callee<'ctx>> {
        if let Operand::Const(c) = op {
            if let crate::mir::ConstKind::FnDef(inst) = &c.kind {
                return Ok(Callee::Body {
                    name: inst.name.clone(),
                    env: None,
                });
            }
        }
        let mut ty = self.operand_type(op)?;
        let mut at = self.operand_ptr(op)?;
        let mut by_ref = false;
        while let TyKind::Ref(i) | TyKind::MutRef(i) = self.tys.kind(ty) {
            at = self.load_ptr(at)?;
            ty = i;
            by_ref = true;
        }
        match self.tys.kind(ty) {
            TyKind::FnDef(_) => Ok(Callee::Body {
                name: self.body_of_def(ty)?.instance.name.clone(),
                env: None,
            }),
            TyKind::Closure(..) => {
                let body = self.body_of_def(ty)?;
                let by_value = self.env_by_value(body);
                Ok(Callee::Body {
                    name: body.instance.name.clone(),
                    env: Some((at, by_value && !by_ref)),
                })
            }
            TyKind::Fn { .. } => Ok(Callee::Erased {
                at,
                ty,
                consume: !by_ref && matches!(op, Operand::Move(_)),
            }),
            _ => Err(format!(
                "MIR to LLVM: a call through a `{}`",
                self.tys.display(ty)
            )),
        }
    }

    /// [`Self::callee_of`] for a callee called more than once: an erased
    /// value is called through a reference, never consumed, so the caller
    /// drops it once after the last call.
    pub(super) fn callee_by_ref(&mut self, op: &Operand) -> R<Callee<'ctx>> {
        Ok(match self.callee_of(op)? {
            Callee::Erased { at, ty, .. } => Callee::Erased {
                at,
                ty,
                consume: false,
            },
            c => c,
        })
    }

    /// The argument `a` as the parameter of type `want` takes it: a
    /// reference handed to a by-value parameter (`|a: i64, b: i64|` for a
    /// `Fn(ref T, ref T)`) passes a copy of what it points at.
    fn adapt_arg(&mut self, a: Arg<'ctx>, want: Ty) -> R<PointerValue<'ctx>> {
        let (p, t) = a;
        match self.tys.kind(t) {
            TyKind::Ref(inner) | TyKind::MutRef(inner)
                if !matches!(self.tys.kind(want), TyKind::Ref(_) | TyKind::MutRef(_))
                    && self.layout(t)?.size == 8 =>
            {
                let q = self.load_ptr(p)?;
                let tmp = self.temp(inner, "arg")?;
                self.copy(tmp, q, inner)?;
                Ok(tmp)
            }
            // A value handed to a borrowing parameter (`|c| c > 0` for a
            // `Fn(i64) -> bool`) is lent where it is.
            _ if matches!(self.tys.kind(want), TyKind::Ref(i) | TyKind::MutRef(i) if i == t)
                && self.layout(want)?.size == 8 =>
            {
                let slot = self.entry_slot(8, "arg")?;
                self.store(slot, p.into())?;
                Ok(slot)
            }
            _ => {
                let tmp = self.temp(t, "arg")?;
                self.copy(tmp, p, t)?;
                Ok(tmp)
            }
        }
    }

    /// Whether calling `c` disposes of the closure value it was made from
    /// (a by-value environment, or a consuming erased call), so the caller
    /// must not drop that value again.
    pub(super) fn consumes(c: &Callee<'ctx>) -> bool {
        match c {
            Callee::Body { env, .. } => matches!(env, Some((_, true))),
            Callee::Erased { consume, .. } => *consume,
        }
    }

    /// Calls `c` with `args`, writing its result at `ret`.
    pub(super) fn call_callee(
        &mut self,
        c: &Callee<'ctx>,
        ret: PointerValue<'ctx>,
        args: &[Arg<'ctx>],
    ) -> R<()> {
        match c {
            Callee::Body { name, env } => {
                let program = self.program;
                let body = program
                    .bodies
                    .get(name)
                    .ok_or_else(|| format!("no body named `{name}`"))?;
                let f = self.function(name)?;
                let mut vals: Vec<BasicMetadataValueEnum> = vec![ret.into()];
                let skip = usize::from(env.is_some());
                if let Some((p, by_value)) = env {
                    if *by_value {
                        vals.push((*p).into());
                    } else {
                        let slot = self.entry_slot(8, "env")?;
                        self.store(slot, (*p).into())?;
                        vals.push(slot.into());
                    }
                }
                for (i, a) in args.iter().enumerate() {
                    let want = body.locals[1 + skip + i].ty;
                    let q = self.adapt_arg(*a, want)?;
                    vals.push(q.into());
                }
                self.builder.build_call(f, &vals, "").map_err(e)?;
                self.leave_if_panicked()
            }
            Callee::Erased { at, ty, consume } => {
                let TyKind::Fn { params, .. } = self.tys.kind(*ty) else {
                    return Err("an erased callee of a non-function type".into());
                };
                let code = self.load_ptr(*at)?;
                let env = self.load_ptr(self.offset(*at, 8)?)?;
                let flag = self.llcx.i8_type().const_int(u64::from(*consume), false);
                let mut vals: Vec<BasicMetadataValueEnum> =
                    vec![ret.into(), env.into(), flag.into()];
                for (a, want) in args.iter().zip(params.iter()) {
                    let q = self.adapt_arg(*a, *want)?;
                    vals.push(q.into());
                }
                let p = self.ptr_ty();
                let mut ps: Vec<BasicMetadataTypeEnum> =
                    vec![p.into(), p.into(), self.llcx.i8_type().into()];
                ps.extend(params.iter().map(|_| BasicMetadataTypeEnum::from(p)));
                let fn_ty = self.llcx.void_type().fn_type(&ps, false);
                self.builder
                    .build_indirect_call(fn_ty, code, &vals, "")
                    .map_err(e)?;
                self.leave_if_panicked()
            }
        }
    }

    /// After a native calls a function value, in a task of an isolating
    /// group: a panic the value's frame left by (its cancel exits ran) ends
    /// the native's work too, and the native's call leaves by its own exit
    /// (core-semantics §11.12; [`Cx::contain_to`]).
    fn leave_if_panicked(&mut self) -> R<()> {
        let Some(exit) = self.contain_block() else {
            return Ok(());
        };
        let f = self.cur_fn()?;
        let on = self.llcx.append_basic_block(f, "called");
        let unwinding = self.rt_flag("unwinding", &[])?;
        self.builder
            .build_conditional_branch(unwinding, exit, on)
            .map_err(e)?;
        self.builder.position_at_end(on);
        Ok(())
    }

    /// A `Call` whose function is a place or a non-`FnDef` operand.
    pub(super) fn call_value(&mut self, func: &Operand, args: &[Operand], dest: &Place) -> R<()> {
        let c = self.callee_of(func)?;
        let dty = self.place_type(dest)?;
        let ret = self.temp(dty, "ret")?;
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            let t = self.operand_type(a)?;
            let slot = self.temp(t, "arg")?;
            self.store_operand(slot, a)?;
            vals.push((slot, t));
        }
        self.call_callee(&c, ret, &vals)?;
        let d = self.place_ptr(dest)?;
        self.copy(d, ret, dty)
    }

    /// The thunk's body: calls `name` with the environment at `env` and
    /// the arguments, then (for a consuming call) disposes of the
    /// environment.
    fn build_thunk(
        &mut self,
        name: &str,
        ret: PointerValue<'ctx>,
        env: PointerValue<'ctx>,
        consume: inkwell::values::IntValue<'ctx>,
        args: &[Arg<'ctx>],
    ) -> R<()> {
        let program = self.program;
        let body = program
            .bodies
            .get(name)
            .ok_or_else(|| format!("no body named `{name}`"))?;
        let has_env = body.arg_count == args.len() + 1;
        if !has_env {
            let c = Callee::Body {
                name: name.to_string(),
                env: None,
            };
            return self.call_callee(&c, ret, args);
        }
        let by_value = self.env_by_value(body);
        let c = Callee::Body {
            name: name.to_string(),
            env: Some((env, by_value)),
        };
        self.call_callee(&c, ret, args)?;
        let env_ty = body.locals[1].ty;
        let clo = match self.tys.kind(env_ty) {
            TyKind::Ref(i) | TyKind::MutRef(i) => i,
            _ => env_ty,
        };
        if by_value {
            // The body took the captures; only their block is left.
            let live = self.builder.build_is_not_null(env, "").map_err(e)?;
            return self.if_then(live, |cx| cx.free(env));
        }
        let consumed = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::NE,
                consume,
                consume.get_type().const_zero(),
                "",
            )
            .map_err(e)?;
        self.if_then(consumed, |cx| {
            if cx.tys.needs_drop(clo) {
                cx.call_glue(env, clo)?;
            }
            let live = cx.builder.build_is_not_null(env, "").map_err(e)?;
            cx.if_then(live, |cx| cx.free(env))
        })
    }

    /// Whether the program calls a suspending function through a value
    /// (M4 item 4): it has a `dstart` body, and every thunk then answers
    /// the modes of [`Self::build_dyn_thunk`].
    fn dyn_fns(&mut self) -> bool {
        if self.dyn_fns.is_none() {
            let any = self.program.bodies.keys().any(|n| coroutine::is_dstart(n));
            self.dyn_fns = Some(any);
        }
        self.dyn_fns == Some(true)
    }

    /// The thunk of `name` in a program that calls suspending functions
    /// through values. Its `consume` byte is a mode: 0 and 1 call `name`
    /// (by reference, or consuming the value) as [`Self::build_thunk`]
    /// does, 2 and 3 start it in a frame of its own (`coroutine::FN_START`)
    /// by calling its `dstart` the same way, and 4 writes at `ret` whether
    /// it suspends (`coroutine::FN_SUSPENDS`), and 5 writes at `ret` the
    /// code of the dropper of its environment (`suspending_drop::FN_DROPPER`),
    /// or null when that drop does not suspend, and 6 whether a consuming
    /// call drops the environment after the body through that dropper's
    /// glue (`suspending_drop::FN_CALL_DROPS`). A suspending `name` has no
    /// body to call synchronously, so modes 0 and 1 abort; a call from the
    /// program's own code asks first, and a native never gets one
    /// (`coroutine::passed_to_native`).
    fn build_dyn_thunk(
        &mut self,
        name: &str,
        ret: PointerValue<'ctx>,
        env: PointerValue<'ctx>,
        mode: IntValue<'ctx>,
        args: &[Arg<'ctx>],
    ) -> R<()> {
        let start = coroutine::dstart_name(name);
        let program = self.program;
        let suspends = program.bodies.get(&start);
        let f = self.cur_fn()?;
        let [call, by_ref, consuming, query, dropper, call_drops, done] = [
            "call",
            "start",
            "start.own",
            "query",
            "dropper",
            "call.drops",
            "done",
        ]
        .map(|n| self.llcx.append_basic_block(f, n));
        let i8t = self.llcx.i8_type();
        self.builder
            .build_switch(
                mode,
                call,
                &[
                    (i8t.const_int(2, false), by_ref),
                    (i8t.const_int(3, false), consuming),
                    (i8t.const_int(4, false), query),
                    (i8t.const_int(5, false), dropper),
                    (i8t.const_int(6, false), call_drops),
                ],
            )
            .map_err(e)?;
        // The environment's closure type's glue, when the program made one
        // that starts in a frame of its own: the drop suspends.
        self.builder.position_at_end(dropper);
        let with_env = program
            .bodies
            .get(name)
            .or(suspends)
            .filter(|b| b.arg_count == args.len() + 1);
        let glue = with_env
            .and_then(|b| {
                let mut t = b.locals[1].ty;
                while let TyKind::Ref(i) | TyKind::MutRef(i) = self.tys.kind(t) {
                    t = i;
                }
                matches!(self.tys.kind(t), TyKind::Closure(..))
                    .then(|| crate::mir::suspending_drop::glue_name(self.tys, t))
            })
            .filter(|g| program.bodies.contains_key(&coroutine::dstart_name(g)));
        let has_glue = glue.is_some();
        let code = match glue {
            Some(g) => {
                let to = crate::mir::suspending_drop::dropper_ty(self.tys);
                self.shim_fn(Shim::Thunk(g, to))
                    .as_global_value()
                    .as_pointer_value()
            }
            None => self.ptr_ty().const_null(),
        };
        self.store(ret, code.into())?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        // Mode 6: whether a consuming call drops the environment after
        // the body, which borrows it, through that glue
        // (`suspending_drop::FN_CALL_DROPS`).
        self.builder.position_at_end(call_drops);
        let borrows = has_glue && with_env.is_some_and(|b| !self.env_by_value(b));
        self.store(ret, i8t.const_int(u64::from(borrows), false).into())?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(query);
        let answer = i8t.const_int(u64::from(suspends.is_some()), false);
        self.store(ret, answer.into())?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        for (at, own) in [(by_ref, false), (consuming, true)] {
            self.builder.position_at_end(at);
            match suspends {
                Some(b) if own && b.arg_count == args.len() + 1 && !self.env_by_value(b) => {
                    // The frame would borrow captures the call gives back.
                    self.abort_with(
                        "a suspending closure that borrows its captures, called by value \
                         through a function value, is not supported yet",
                    )?;
                }
                Some(_) => {
                    let flag = i8t.const_int(u64::from(own), false);
                    self.build_thunk(&start, ret, env, flag, args)?;
                    self.builder.build_unconditional_branch(done).map_err(e)?;
                }
                None => {
                    self.builder.build_unreachable().map_err(e)?;
                }
            }
        }
        self.builder.position_at_end(call);
        if suspends.is_some() {
            self.abort_with("a suspending function value was called where it cannot wait")?;
        } else {
            let one = self
                .builder
                .build_int_compare(IntPredicate::NE, mode, i8t.const_zero(), "")
                .map_err(e)?;
            let consume = self.builder.build_int_z_extend(one, i8t, "").map_err(e)?;
            self.build_thunk(name, ret, env, consume, args)?;
            self.builder.build_unconditional_branch(done).map_err(e)?;
        }
        self.builder.position_at_end(done);
        Ok(())
    }

    /// `coroutine::FN_SUSPENDS` and `coroutine::FN_START`: the call through
    /// the erased value `args[0]` in mode 4 (whether it suspends, written
    /// at `dest`), or 2 or 3 (its frame started, as an erased poller at
    /// `dest`), as [`Self::build_dyn_thunk`] reads them.
    pub(super) fn fn_value_native(&mut self, start: bool, args: &[Operand], dest: &Place) -> R<()> {
        let (f, rest) = args
            .split_first()
            .ok_or("a function-value native takes a value")?;
        let Callee::Erased { at, ty, consume } = self.callee_of(f)? else {
            return Err("a function-value native's operand is not erased".into());
        };
        let TyKind::Fn { params, .. } = self.tys.kind(ty) else {
            return Err("an erased callee of a non-function type".into());
        };
        let i8t = self.llcx.i8_type();
        let (mode, ret, args) = if start {
            let mut vals = Vec::with_capacity(rest.len());
            for a in rest {
                let t = self.operand_type(a)?;
                let slot = self.temp(t, "arg")?;
                self.store_operand(slot, a)?;
                vals.push((slot, t));
            }
            (2 + u64::from(consume), self.place_ptr(dest)?, vals)
        } else {
            (4, self.entry_slot(1, "suspends")?, Vec::new())
        };
        let code = self.load_ptr(at)?;
        let env = self.load_ptr(self.offset(at, 8)?)?;
        let mut vals: Vec<BasicMetadataValueEnum> =
            vec![ret.into(), env.into(), i8t.const_int(mode, false).into()];
        let p = self.ptr_ty();
        let null = p.const_null();
        for (i, want) in params.iter().enumerate() {
            vals.push(match args.get(i) {
                Some(a) => self.adapt_arg(*a, *want)?.into(),
                None => null.into(),
            });
        }
        let mut ps: Vec<BasicMetadataTypeEnum> = vec![p.into(), p.into(), i8t.into()];
        ps.extend(params.iter().map(|_| BasicMetadataTypeEnum::from(p)));
        let fn_ty = self.llcx.void_type().fn_type(&ps, false);
        self.builder
            .build_indirect_call(fn_ty, code, &vals, "")
            .map_err(e)?;
        if !start {
            let b = self
                .builder
                .build_load(i8t, ret, "")
                .map_err(e)?
                .into_int_value();
            let on = self
                .builder
                .build_int_compare(IntPredicate::NE, b, i8t.const_zero(), "")
                .map_err(e)?;
            self.store_bool(dest, on)?;
        }
        Ok(())
    }

    /// `suspending_drop`'s natives on the erased value behind the reference
    /// `args[0]`: `__fn_drop_suspends` (whether its thunk, asked in mode 5,
    /// has a dropper), `__fn_dropper` (the value as that dropper, which
    /// owns the environment's block but drops nothing), `__fn_free`
    /// (the dropper's block freed) and `__fn_call_drops` (mode 6).
    pub(super) fn fn_drop_native(&mut self, name: &str, args: &[Operand], dest: &Place) -> R<()> {
        let f = args
            .first()
            .ok_or("a function-value native takes a value")?;
        let mut ty = self.operand_type(f)?;
        let mut at = self.operand_ptr(f)?;
        while let TyKind::Ref(i) | TyKind::MutRef(i) = self.tys.kind(ty) {
            at = self.load_ptr(at)?;
            ty = i;
        }
        let TyKind::Fn { params, .. } = self.tys.kind(ty) else {
            return Err(format!("{name} of a non-function type"));
        };
        let env = self.load_ptr(self.offset(at, 8)?)?;
        if name == crate::mir::suspending_drop::FN_FREE {
            let live = self.builder.build_is_not_null(env, "").map_err(e)?;
            return self.if_then(live, |cx| cx.free(env));
        }
        // The thunk in mode 5 (the dropper's code, or null) or 6 (whether a
        // consuming call drops the environment through it).
        let call_drops = name == crate::mir::suspending_drop::FN_CALL_DROPS;
        let i8t = self.llcx.i8_type();
        let p = self.ptr_ty();
        let ret = self.entry_slot(8, "dropper")?;
        let code = self.load_ptr(at)?;
        let mode = if call_drops { 6 } else { 5 };
        let mut vals: Vec<BasicMetadataValueEnum> =
            vec![ret.into(), env.into(), i8t.const_int(mode, false).into()];
        vals.extend(
            params
                .iter()
                .map(|_| BasicMetadataValueEnum::from(p.const_null())),
        );
        let mut ps: Vec<BasicMetadataTypeEnum> = vec![p.into(), p.into(), i8t.into()];
        ps.extend(params.iter().map(|_| BasicMetadataTypeEnum::from(p)));
        let fn_ty = self.llcx.void_type().fn_type(&ps, false);
        self.builder
            .build_indirect_call(fn_ty, code, &vals, "")
            .map_err(e)?;
        if call_drops {
            let b = self
                .builder
                .build_load(i8t, ret, "")
                .map_err(e)?
                .into_int_value();
            let on = self
                .builder
                .build_int_compare(IntPredicate::NE, b, i8t.const_zero(), "")
                .map_err(e)?;
            return self.store_bool(dest, on);
        }
        let dropper = self.load_ptr(ret)?;
        if name == crate::mir::suspending_drop::FN_DROP_SUSPENDS {
            let some = self.builder.build_is_not_null(dropper, "").map_err(e)?;
            return self.store_bool(dest, some);
        }
        let d = self.place_ptr(dest)?;
        self.store(d, dropper.into())?;
        self.store(self.offset(d, 8)?, env.into())?;
        self.store(self.offset(d, 16)?, p.const_null().into())
    }

    /// `coroutine::FRAME_START`: a frame of the resume body `args[0]` on
    /// the heap, zeroed (its first state), with the rest of `args` moved
    /// into its argument fields, as the erased poller at `dest` whose calls
    /// resume it and whose drop drops it through its `drop_frame`.
    pub(super) fn frame_start(&mut self, args: &[Operand], dest: &Place) -> R<()> {
        let (name, rest) = args
            .split_first()
            .ok_or("__frame_start takes a resume body")?;
        let resume = Self::str_operand(name)?.to_string();
        let (frame_ty, _) = self.task_types(&resume)?;
        let size = self.layout(frame_ty)?.size;
        let malloc = self.libc_fn("malloc");
        let frame = self
            .builder
            .build_call(malloc, &[self.i64(size.max(1)).into()], "frame")
            .map_err(e)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_pointer_value();
        self.builder
            .build_memset(frame, 8, self.llcx.i8_type().const_zero(), self.i64(size))
            .map_err(e)?;
        for (j, a) in rest.iter().enumerate() {
            let at = self.offset(frame, self.field_offset(frame_ty, None, j as u32 + 1)?)?;
            self.store_operand(at, a)?;
        }
        let poller = self.place_type(dest)?;
        let thunk = self.shim_fn(Shim::Thunk(resume, poller));
        let drop = if self.tys.needs_drop(frame_ty) {
            self.glue_fn(frame_ty).as_global_value().as_pointer_value()
        } else {
            self.ptr_ty().const_null()
        };
        let d = self.place_ptr(dest)?;
        self.store(d, thunk.as_global_value().as_pointer_value().into())?;
        self.store(self.offset(d, 8)?, frame.into())?;
        self.store(self.offset(d, 16)?, drop.into())
    }

    /// The `Erase` cast: `from` as an erased value at `dst`.
    pub(super) fn erase_into(
        &mut self,
        dst: PointerValue<'ctx>,
        a: &Operand,
        from: Ty,
        to: Ty,
    ) -> R<()> {
        let null = self.ptr_ty().const_null();
        if matches!(self.tys.kind(from), TyKind::Fn { .. }) {
            let src = self.operand_ptr(a)?;
            return self.copy(dst, src, from);
        }
        let name = match a {
            Operand::Const(c) => match &c.kind {
                crate::mir::ConstKind::FnDef(inst) => inst.name.clone(),
                _ => return Err("erasing a constant that is not a function".into()),
            },
            // A coroutine's closure is named by the function its generated
            // bodies were made from.
            _ => coroutine::made_from(&self.body_of_def(from)?.instance.name).to_string(),
        };
        let thunk = self.shim_fn(Shim::Thunk(name, to));
        self.store(dst, thunk.as_global_value().as_pointer_value().into())?;
        let (env, drop) = match self.tys.kind(from) {
            TyKind::Closure(..) => {
                let size = self.layout(from)?.size;
                let malloc = self.libc_fn("malloc");
                let env = self
                    .builder
                    .build_call(malloc, &[self.i64(size.max(1)).into()], "env")
                    .map_err(e)?
                    .try_as_basic_value()
                    .unwrap_basic()
                    .into_pointer_value();
                let src = self.operand_ptr(a)?;
                self.copy(env, src, from)?;
                let drop = if self.tys.needs_drop(from) {
                    self.glue_fn(from).as_global_value().as_pointer_value()
                } else {
                    null
                };
                (env, drop)
            }
            _ => (null, null),
        };
        self.store(self.offset(dst, 8)?, env.into())?;
        self.store(self.offset(dst, 16)?, drop.into())
    }

    /// The comparator adapter's body: the closure at `ctx` called on the
    /// elements `a` and `b` (by reference), as -1 / 0 / 1.
    fn sort_by_order(
        &mut self,
        fty: Ty,
        by_key: bool,
        el: Ty,
        ctx: PointerValue<'ctx>,
        a: PointerValue<'ctx>,
        b: PointerValue<'ctx>,
    ) -> R<inkwell::values::IntValue<'ctx>> {
        // A plain `sort()`: the element type in the comparator's place
        // stands for its own order, compared in line (B-2026-11-08-85).
        if fty == el && !by_key {
            let op = self.own_order(el);
            return self.cmp_call(op, a, b, el);
        }
        // `ctx` is where the function value is (the closure itself, or an
        // erased value), as `callee_of` would find it.
        let c = match self.tys.kind(fty) {
            TyKind::Fn { .. } => Callee::Erased {
                at: ctx,
                ty: fty,
                consume: false,
            },
            TyKind::Closure(..) => Callee::Body {
                name: self.body_of_def(fty)?.instance.name.clone(),
                env: Some((ctx, false)),
            },
            _ => Callee::Body {
                name: self.body_of_def(fty)?.instance.name.clone(),
                env: None,
            },
        };
        let (sa, el_ref) = self.elem_ref_arg(a, el, "a")?;
        let (sb, _) = self.elem_ref_arg(b, el, "b")?;
        let ret_ty = self.callee_ret(&c)?;
        if !by_key {
            let ret = self.temp(ret_ty, "ordering")?;
            self.call_callee(&c, ret, &[(sa, el_ref), (sb, el_ref)])?;
            return self.ordering_value(ret, ret_ty);
        }
        // The keys of both elements, compared by the key type's order and
        // then dropped.
        let (ka, kb) = (self.temp(ret_ty, "key")?, self.temp(ret_ty, "key")?);
        self.call_callee(&c, ka, &[(sa, el_ref)])?;
        self.call_callee(&c, kb, &[(sb, el_ref)])?;
        let op = if self.user_cmp_body(ret_ty).is_some() {
            super::key::KeyOp::User
        } else {
            super::key::KeyOp::Cmp
        };
        let o = self.cmp_call(op, ka, kb, ret_ty)?;
        if self.tys.needs_drop(ret_ty) {
            self.call_glue(ka, ret_ty)?;
            self.call_glue(kb, ret_ty)?;
        }
        Ok(o)
    }

    /// What a callee that takes an element by `ref` is handed, given the
    /// element's address `at`: the address of a place holding the argument,
    /// and the argument's type. That is a slot (named `name`) holding `at`
    /// as a `ref el`; or, when the element is itself a reference, the
    /// element's own place, as a borrow of a borrow is the borrow and the
    /// closure's parameter is then the element's own type
    /// (B-2026-11-21-6); or, for a `str`, a slice or a `dyn` value, the
    /// element's own place as a `ref el`, as a shared reference to one is
    /// its two words themselves ([`crate::mir::layout`]), not a pointer to
    /// them (B-2026-12-03-62). The element's place is handed, not a reference
    /// loaded from it, as a reference can be two words.
    pub(super) fn elem_ref_arg(
        &mut self,
        at: PointerValue<'ctx>,
        el: Ty,
        name: &str,
    ) -> R<(PointerValue<'ctx>, Ty)> {
        match self.tys.kind(el) {
            TyKind::Ref(_) => Ok((at, el)),
            TyKind::Str | TyKind::Slice(_) | TyKind::Dyn { .. } => {
                Ok((at, self.tys.intern(TyKind::Ref(el))))
            }
            _ => {
                let slot = self.entry_slot(8, name)?;
                self.store(slot, at.into())?;
                Ok((slot, self.tys.intern(TyKind::Ref(el))))
            }
        }
    }

    /// The return type of what `c` calls.
    pub(super) fn callee_ret(&self, c: &Callee<'ctx>) -> R<Ty> {
        match c {
            Callee::Body { name, .. } => Ok(self.program.bodies[name].return_ty()),
            Callee::Erased { ty, .. } => match self.tys.kind(*ty) {
                TyKind::Fn { ret, .. } => Ok(ret),
                _ => Err("an erased callee of a non-function type".into()),
            },
        }
    }

    /// The comparator a `sort_by` / `sort_by_key` hands the runtime, and
    /// the context it is called with.
    pub(super) fn sort_by_args(
        &mut self,
        f: &Operand,
        by_key: bool,
        el: Ty,
    ) -> R<(PointerValue<'ctx>, PointerValue<'ctx>)> {
        let mut ty = self.operand_type(f)?;
        let mut at = self.operand_ptr(f)?;
        while let TyKind::Ref(i) | TyKind::MutRef(i) = self.tys.kind(ty) {
            at = self.load_ptr(at)?;
            ty = i;
        }
        let cmp = self.shim_fn(Shim::SortBy { f: ty, by_key, el });
        Ok((cmp.as_global_value().as_pointer_value(), at))
    }

    /// `sort_by` / `sort_by_key` of the `n` elements of `el` at `buf` with
    /// the function operand `f`: the emitted merge sort, which calls the
    /// comparator directly (B-2026-10-13-18).
    pub(super) fn sort_with(
        &mut self,
        buf: PointerValue<'ctx>,
        n: IntValue<'ctx>,
        size: u64,
        f: &Operand,
        by_key: bool,
        el: Ty,
    ) -> R<()> {
        if size == 0 {
            // Every element is the same zero-sized value.
            return Ok(());
        }
        let (_, ctx) = self.sort_by_args(f, by_key, el)?;
        let mut ty = self.operand_type(f)?;
        while let TyKind::Ref(i) | TyKind::MutRef(i) = self.tys.kind(ty) {
            ty = i;
        }
        let sort = self.shim_fn(Shim::PartSort {
            f: ty,
            by_key,
            el,
            size,
        });
        self.builder
            .build_call(sort, &[buf.into(), n.into(), ctx.into()], "")
            .map_err(e)?;
        Ok(())
    }

    /// The body of a [`Shim::MergeSort`]: runs of four sorted by a network,
    /// then bottom-up merge passes of widths 4, 8, ... between `buf` and
    /// one scratch buffer, each merge from both ends at once. These are
    /// the interpreter's comparisons in its order (src/mir/interp.rs
    /// `merge_order`, and runtime/src/mir.rs `merge_widths`), so the result
    /// is the interpreter's even for a comparator that is not an order.
    #[allow(clippy::too_many_arguments)]
    fn build_merge_widths(
        &mut self,
        cmp: FunctionValue<'ctx>,
        buf: PointerValue<'ctx>,
        scratch: PointerValue<'ctx>,
        n: IntValue<'ctx>,
        ctx: PointerValue<'ctx>,
        width: IntValue<'ctx>,
        limit: IntValue<'ctx>,
        size: u64,
    ) -> R<()> {
        let b = &self.builder;
        let i64t = self.llcx.i64_type();
        let i8t = self.llcx.i8_type();
        let p = self.ptr_ty();
        let f = b
            .get_insert_block()
            .and_then(|bb| bb.get_parent())
            .ok_or("no function")?;
        let bb = |name: &str| self.llcx.append_basic_block(f, name);
        let (w_head, w_body, lo_head, lo_body) = (bb("w"), bb("w.body"), bb("run"), bb("run.body"));
        let (m_head, m_test, m_body, take_j, take_i) =
            (bb("m"), bb("m.right"), bb("m.cmp"), bb("m.j"), bb("m.i"));
        let (tail, w_next, finish, done) = (bb("run.tail"), bb("w.next"), bb("copy"), bb("done"));
        let sz = i64t.const_int(size, false);
        let one = i64t.const_int(1, false);
        let zero = i64t.const_zero();
        let at = |q: PointerValue<'ctx>, k: IntValue<'ctx>| -> R<PointerValue<'ctx>> {
            let off = b.build_int_mul(k, sz, "").map_err(e)?;
            // SAFETY of the address: `k` is below `n` (or equal, with a
            // zero-length copy), in a buffer of `n` elements.
            unsafe { b.build_in_bounds_gep(i8t, q, &[off], "") }.map_err(e)
        };
        let var =
            |name: &str, t: inkwell::types::BasicTypeEnum<'ctx>| b.build_alloca(t, name).map_err(e);
        let (v_src, v_dst, v_w, v_lo, v_k, v_i, v_j) = (
            var("src", p.into())?,
            var("dst", p.into())?,
            var("width", i64t.into())?,
            var("lo", i64t.into())?,
            var("k", i64t.into())?,
            var("i", i64t.into())?,
            var("j", i64t.into())?,
        );
        // The back cursors, one past the next element each end takes, and
        // the steps taken from both ends.
        let (v_ie, v_je, v_ke, v_t) = (
            var("ie", i64t.into())?,
            var("je", i64t.into())?,
            var("ke", i64t.into())?,
            var("t", i64t.into())?,
        );
        let ld = |v: PointerValue<'ctx>| -> R<IntValue<'ctx>> {
            Ok(b.build_load(i64t, v, "").map_err(e)?.into_int_value())
        };
        let ldp = |v: PointerValue<'ctx>| -> R<PointerValue<'ctx>> {
            Ok(b.build_load(p, v, "").map_err(e)?.into_pointer_value())
        };
        let lt = |x: IntValue<'ctx>, y: IntValue<'ctx>| {
            b.build_int_compare(IntPredicate::ULT, x, y, "").map_err(e)
        };
        let umin = |x: IntValue<'ctx>, y: IntValue<'ctx>| -> R<IntValue<'ctx>> {
            let c = lt(x, y)?;
            Ok(b.build_select(c, x, y, "").map_err(e)?.into_int_value())
        };
        let room = b.build_int_mul(n, sz, "").map_err(e)?;
        b.build_store(v_src, buf).map_err(e)?;
        b.build_store(v_dst, scratch).map_err(e)?;
        b.build_store(v_w, width).map_err(e)?;
        // A start at width 1 sorts each whole run of SMALL_RUN by
        // interp.rs `sort4`'s network, then insertion-sorts a short last
        // run (`small_runs`): an element moves left past each it is
        // strictly less than.
        let run = i64t.const_int(crate::mir::interp::SMALL_RUN as u64, false);
        let x = b
            .build_alloca(i8t.array_type(size as u32), "elem")
            .map_err(e)?;
        // The comparator takes it as a `ref` to an element, which promises
        // the element's alignment: 16 covers every layout (B-2026-12-04-55).
        x.as_instruction()
            .ok_or("an alloca is not an instruction")?
            .set_alignment(16)
            .map_err(e)?;
        let (ins, g_head, g_body) = (bb("ins"), bb("ins.four"), bb("ins.four.body"));
        let (r_head, r_body, k_head, k_body, s_head, s_test, s_body, s_done) = (
            bb("ins.run"),
            bb("ins.run.body"),
            bb("ins.k"),
            bb("ins.k.body"),
            bb("ins.shift"),
            bb("ins.shift.cmp"),
            bb("ins.shift.body"),
            bb("ins.put"),
        );
        // `cmp(ctx, x, y) < 0` as 0 or 1, through a value LLVM cannot see
        // into, so what it chooses stays arithmetic rather than a branch:
        // which way a comparison goes is as random as the data.
        let less01 = |x: PointerValue<'ctx>, y: PointerValue<'ctx>| -> R<IntValue<'ctx>> {
            let o = b
                .build_call(cmp, &[ctx.into(), x.into(), y.into()], "")
                .map_err(e)?
                .try_as_basic_value()
                .unwrap_basic()
                .into_int_value();
            let less = b
                .build_int_compare(IntPredicate::SLT, o, o.get_type().const_zero(), "")
                .map_err(e)?;
            let t = b.build_int_z_extend(less, i64t, "").map_err(e)?;
            opaque_i64(self.llcx, b, t)
        };
        // `t ? y : x` for `t` of 0 or 1, without a select.
        let pick = |t: IntValue<'ctx>, x: IntValue<'ctx>, y: IntValue<'ctx>| -> R<IntValue<'ctx>> {
            let mask = b.build_int_sub(zero, t, "").map_err(e)?;
            let gap = b.build_int_sub(y, x, "").map_err(e)?;
            let off = b.build_and(gap, mask, "").map_err(e)?;
            b.build_int_add(x, off, "").map_err(e)
        };
        let first = b
            .build_int_compare(IntPredicate::EQ, width, one, "")
            .map_err(e)?;
        b.build_conditional_branch(first, ins, w_head).map_err(e)?;
        b.position_at_end(ins);
        b.build_store(v_lo, zero).map_err(e)?;
        // At most SMALL_SORT elements (a whole sort: `limit` is `n`) are
        // one insertion run and no merges (interp.rs `merge_order`).
        let small_sort = i64t.const_int(crate::mir::interp::SMALL_SORT as u64, false);
        let small = b
            .build_int_compare(IntPredicate::ULE, limit, small_sort, "")
            .map_err(e)?;
        let run_len = b
            .build_select(small, n, run, "")
            .map_err(e)?
            .into_int_value();
        b.build_unconditional_branch(g_head).map_err(e)?;
        // while lo + 4 <= n: the network, out through `scratch` and back.
        b.position_at_end(g_head);
        let lo = ld(v_lo)?;
        let end = b.build_int_add(lo, run, "").map_err(e)?;
        let whole = b
            .build_int_compare(IntPredicate::ULE, end, n, "")
            .map_err(e)?;
        let not_small = b.build_not(small, "").map_err(e)?;
        let whole = b.build_and(whole, not_small, "").map_err(e)?;
        b.build_conditional_branch(whole, g_body, r_head)
            .map_err(e)?;
        b.position_at_end(g_body);
        let lo = ld(v_lo)?;
        let el = |k: IntValue<'ctx>| -> R<PointerValue<'ctx>> {
            at(buf, b.build_int_add(lo, k, "").map_err(e)?)
        };
        let c = |k: u64| i64t.const_int(k, false);
        let c1 = less01(el(c(1))?, el(c(0))?)?;
        let c2 = less01(el(c(3))?, el(c(2))?)?;
        let (ia, ib) = (c1, b.build_int_sub(one, c1, "").map_err(e)?);
        let ic = b.build_int_add(c(2), c2, "").map_err(e)?;
        let id = b.build_int_sub(c(3), c2, "").map_err(e)?;
        let c3 = less01(el(ic)?, el(ia)?)?;
        let c4 = less01(el(id)?, el(ib)?)?;
        let min = pick(c3, ia, ic)?;
        let max = pick(c4, id, ib)?;
        let left = pick(c3, pick(c4, ib, ic)?, ia)?;
        let right = pick(c4, pick(c3, ic, ib)?, id)?;
        let c5 = less01(el(right)?, el(left)?)?;
        let low = pick(c5, left, right)?;
        let high = pick(c5, right, left)?;
        for (k, from) in [min, low, high, max].into_iter().enumerate() {
            let to = at(scratch, b.build_int_add(lo, c(k as u64), "").map_err(e)?)?;
            b.build_memcpy(to, 1, el(from)?, 1, sz).map_err(e)?;
        }
        let four = b.build_int_mul(run, sz, "").map_err(e)?;
        b.build_memcpy(at(buf, lo)?, 1, at(scratch, lo)?, 1, four)
            .map_err(e)?;
        b.build_store(v_lo, b.build_int_add(lo, run, "").map_err(e)?)
            .map_err(e)?;
        b.build_unconditional_branch(g_head).map_err(e)?;
        // The short last run, from where the whole ones end: for lo in
        // (lo..n).step_by(RUN) runs at most once.
        b.position_at_end(r_head);
        let lo = ld(v_lo)?;
        let ins_done = bb("ins.done");
        b.build_conditional_branch(lt(lo, n)?, r_body, ins_done)
            .map_err(e)?;
        b.position_at_end(r_body);
        let lo = ld(v_lo)?;
        b.build_store(v_k, b.build_int_add(lo, one, "").map_err(e)?)
            .map_err(e)?;
        b.build_unconditional_branch(k_head).map_err(e)?;
        // for k in lo + 1 .. min(lo + RUN, n)
        b.position_at_end(k_head);
        let (lo, k) = (ld(v_lo)?, ld(v_k)?);
        let hi = umin(b.build_int_add(lo, run_len, "").map_err(e)?, n)?;
        let r_next = bb("ins.run.next");
        b.build_conditional_branch(lt(k, hi)?, k_body, r_next)
            .map_err(e)?;
        b.position_at_end(r_next);
        b.build_store(v_lo, b.build_int_add(lo, run_len, "").map_err(e)?)
            .map_err(e)?;
        b.build_unconditional_branch(r_head).map_err(e)?;
        b.position_at_end(k_body);
        let k = ld(v_k)?;
        b.build_memcpy(x, 1, at(buf, k)?, 1, sz).map_err(e)?;
        b.build_store(v_j, k).map_err(e)?;
        b.build_unconditional_branch(s_head).map_err(e)?;
        // while j > lo && cmp(x, buf[j - 1]) < 0
        b.position_at_end(s_head);
        let (lo, j) = (ld(v_lo)?, ld(v_j)?);
        b.build_conditional_branch(lt(lo, j)?, s_test, s_done)
            .map_err(e)?;
        b.position_at_end(s_test);
        let j = ld(v_j)?;
        let j1 = b.build_int_sub(j, one, "").map_err(e)?;
        let pj1 = at(buf, j1)?;
        let o = b
            .build_call(cmp, &[ctx.into(), x.into(), pj1.into()], "")
            .map_err(e)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_int_value();
        let less = b
            .build_int_compare(IntPredicate::SLT, o, o.get_type().const_zero(), "")
            .map_err(e)?;
        b.build_conditional_branch(less, s_body, s_done)
            .map_err(e)?;
        b.position_at_end(s_body);
        let j = ld(v_j)?;
        let j1 = b.build_int_sub(j, one, "").map_err(e)?;
        b.build_memcpy(at(buf, j)?, 1, at(buf, j1)?, 1, sz)
            .map_err(e)?;
        b.build_store(v_j, j1).map_err(e)?;
        b.build_unconditional_branch(s_head).map_err(e)?;
        b.position_at_end(s_done);
        let j = ld(v_j)?;
        b.build_memcpy(at(buf, j)?, 1, x, 1, sz).map_err(e)?;
        let k = ld(v_k)?;
        b.build_store(v_k, b.build_int_add(k, one, "").map_err(e)?)
            .map_err(e)?;
        b.build_unconditional_branch(k_head).map_err(e)?;
        // The merges start past the sorted runs.
        b.position_at_end(ins_done);
        let w0 = b.build_select(small, limit, run, "").map_err(e)?;
        b.build_store(v_w, w0).map_err(e)?;
        b.build_unconditional_branch(w_head).map_err(e)?;
        // while width < limit
        b.position_at_end(w_head);
        let w = ld(v_w)?;
        b.build_conditional_branch(lt(w, limit)?, w_body, finish)
            .map_err(e)?;
        b.position_at_end(w_body);
        b.build_store(v_lo, zero).map_err(e)?;
        b.build_unconditional_branch(lo_head).map_err(e)?;
        // for lo in (0..n).step_by(2 * width)
        b.position_at_end(lo_head);
        let lo = ld(v_lo)?;
        b.build_conditional_branch(lt(lo, n)?, lo_body, w_next)
            .map_err(e)?;
        // Each pair of runs merges from both ends at once (interp.rs
        // `merge_pass`), as many steps from each end as the shorter run
        // is long; the two chains of loads and comparisons do not wait on
        // each other. Then the middle from the front.
        let (b_head, b_body, b_check, b_reset) = (
            bb("m.both"),
            bb("m.both.body"),
            bb("m.both.check"),
            bb("m.both.redo"),
        );
        b.position_at_end(lo_body);
        let w = ld(v_w)?;
        let lo = ld(v_lo)?;
        let mid = umin(b.build_int_add(lo, w, "").map_err(e)?, n)?;
        let w2 = b.build_int_add(w, w, "").map_err(e)?;
        let hi = umin(b.build_int_add(lo, w2, "").map_err(e)?, n)?;
        let steps = umin(
            b.build_int_sub(mid, lo, "").map_err(e)?,
            b.build_int_sub(hi, mid, "").map_err(e)?,
        )?;
        // The cursors at the start of the pair: the front ones at each
        // run's first element, the back ones past each run's last.
        let start = || -> R<()> {
            b.build_store(v_i, lo).map_err(e)?;
            b.build_store(v_j, mid).map_err(e)?;
            b.build_store(v_k, lo).map_err(e)?;
            b.build_store(v_ie, mid).map_err(e)?;
            b.build_store(v_je, hi).map_err(e)?;
            Ok(())
        };
        start()?;
        b.build_store(v_ke, hi).map_err(e)?;
        b.build_store(v_t, zero).map_err(e)?;
        b.build_unconditional_branch(b_head).map_err(e)?;
        // One step at the front: the right element only when strictly less.
        let front = || -> R<()> {
            let (src, dst) = (ldp(v_src)?, ldp(v_dst)?);
            let (i, j, k) = (ld(v_i)?, ld(v_j)?, ld(v_k)?);
            let took_j = less01(at(src, j)?, at(src, i)?)?;
            b.build_memcpy(at(dst, k)?, 1, at(src, pick(took_j, i, j)?)?, 1, sz)
                .map_err(e)?;
            let took_i = b.build_int_sub(one, took_j, "").map_err(e)?;
            b.build_store(v_j, b.build_int_add(j, took_j, "").map_err(e)?)
                .map_err(e)?;
            b.build_store(v_i, b.build_int_add(i, took_i, "").map_err(e)?)
                .map_err(e)?;
            b.build_store(v_k, b.build_int_add(k, one, "").map_err(e)?)
                .map_err(e)?;
            Ok(())
        };
        // while t < steps: a step at each end.
        b.position_at_end(b_head);
        let t = ld(v_t)?;
        b.build_conditional_branch(lt(t, steps)?, b_body, b_check)
            .map_err(e)?;
        b.position_at_end(b_body);
        front()?;
        // One step at the back: the left element only when the right one
        // is strictly less than it.
        let (src, dst) = (ldp(v_src)?, ldp(v_dst)?);
        let (ie, je, ke) = (ld(v_ie)?, ld(v_je)?, ld(v_ke)?);
        let (ie1, je1) = (
            b.build_int_sub(ie, one, "").map_err(e)?,
            b.build_int_sub(je, one, "").map_err(e)?,
        );
        let ke1 = b.build_int_sub(ke, one, "").map_err(e)?;
        let took_l = less01(at(src, je1)?, at(src, ie1)?)?;
        b.build_memcpy(at(dst, ke1)?, 1, at(src, pick(took_l, je1, ie1)?)?, 1, sz)
            .map_err(e)?;
        let took_r = b.build_int_sub(one, took_l, "").map_err(e)?;
        b.build_store(v_ie, b.build_int_sub(ie, took_l, "").map_err(e)?)
            .map_err(e)?;
        b.build_store(v_je, b.build_int_sub(je, took_r, "").map_err(e)?)
            .map_err(e)?;
        b.build_store(v_ke, ke1).map_err(e)?;
        let t = ld(v_t)?;
        b.build_store(v_t, b.build_int_add(t, one, "").map_err(e)?)
            .map_err(e)?;
        b.build_unconditional_branch(b_head).map_err(e)?;
        // Both ends took one element (a comparator that is not an order):
        // the pair merges again from the front, so the result is a
        // permutation.
        b.position_at_end(b_check);
        let crossed_i = lt(ld(v_ie)?, ld(v_i)?)?;
        let crossed_j = lt(ld(v_je)?, ld(v_j)?)?;
        let crossed = b.build_or(crossed_i, crossed_j, "").map_err(e)?;
        b.build_conditional_branch(crossed, b_reset, m_head)
            .map_err(e)?;
        b.position_at_end(b_reset);
        start()?;
        b.build_unconditional_branch(m_head).map_err(e)?;
        // while i < ie && j < je
        b.position_at_end(m_head);
        b.build_conditional_branch(lt(ld(v_i)?, ld(v_ie)?)?, m_test, tail)
            .map_err(e)?;
        b.position_at_end(m_test);
        b.build_conditional_branch(lt(ld(v_j)?, ld(v_je)?)?, m_body, tail)
            .map_err(e)?;
        b.position_at_end(m_body);
        front()?;
        b.build_unconditional_branch(m_head).map_err(e)?;
        // The rest of each run, an element at a time: a merge of random
        // runs leaves a few, too few for a call to `memcpy`.
        b.position_at_end(tail);
        b.build_unconditional_branch(take_i).map_err(e)?;
        b.position_at_end(take_i);
        let (src, dst) = (ldp(v_src)?, ldp(v_dst)?);
        let (i, j, k) = (ld(v_i)?, ld(v_j)?, ld(v_k)?);
        let from_i = lt(i, ld(v_ie)?)?;
        let more = b.build_or(from_i, lt(j, ld(v_je)?)?, "").map_err(e)?;
        let rest = bb("run.rest");
        b.build_conditional_branch(more, take_j, rest).map_err(e)?;
        b.position_at_end(take_j);
        let x = b
            .build_select(from_i, i, j, "")
            .map_err(e)?
            .into_int_value();
        b.build_memcpy(at(dst, k)?, 1, at(src, x)?, 1, sz)
            .map_err(e)?;
        let step_i = b.build_int_z_extend(from_i, i64t, "").map_err(e)?;
        let step_j = b.build_int_sub(one, step_i, "").map_err(e)?;
        b.build_store(v_i, b.build_int_add(i, step_i, "").map_err(e)?)
            .map_err(e)?;
        b.build_store(v_j, b.build_int_add(j, step_j, "").map_err(e)?)
            .map_err(e)?;
        b.build_store(v_k, b.build_int_add(k, one, "").map_err(e)?)
            .map_err(e)?;
        b.build_unconditional_branch(take_i).map_err(e)?;
        b.position_at_end(rest);
        let lo = ld(v_lo)?;
        b.build_store(v_lo, b.build_int_add(lo, w2, "").map_err(e)?)
            .map_err(e)?;
        b.build_unconditional_branch(lo_head).map_err(e)?;
        // Swap the buffers and double the width.
        b.position_at_end(w_next);
        let (src, dst) = (ldp(v_src)?, ldp(v_dst)?);
        b.build_store(v_src, dst).map_err(e)?;
        b.build_store(v_dst, src).map_err(e)?;
        let w = ld(v_w)?;
        b.build_store(v_w, b.build_int_add(w, w, "").map_err(e)?)
            .map_err(e)?;
        b.build_unconditional_branch(w_head).map_err(e)?;
        // The sorted elements back into `buf` when they ended in scratch.
        b.position_at_end(finish);
        let src = ldp(v_src)?;
        let moved = b
            .build_int_compare(IntPredicate::NE, src, buf, "")
            .map_err(e)?;
        let copy = bb("copy.back");
        b.build_conditional_branch(moved, copy, done).map_err(e)?;
        b.position_at_end(copy);
        b.build_memcpy(buf, 1, src, 1, room).map_err(e)?;
        b.build_unconditional_branch(done).map_err(e)?;
        b.position_at_end(done);
        Ok(())
    }

    /// The body of a [`Shim::MergeSort`]: one scratch buffer, then the
    /// interpreter's schedule (src/mir/interp.rs `merge_order`). At most
    /// `SMALL_SORT` elements are one insertion sort in place, with no
    /// scratch: kata 56 sorts 16 intervals a call, a million times, and
    /// spent 92 instructions an element and a `malloc` a call where Rust's
    /// insertion sort spends about half. Past
    /// `MERGE_BLOCK` elements, the widths below it run block by block,
    /// then the wider passes over the whole buffer.
    fn build_merge_sort(
        &mut self,
        widths: FunctionValue<'ctx>,
        buf: PointerValue<'ctx>,
        n: IntValue<'ctx>,
        ctx: PointerValue<'ctx>,
        size: u64,
    ) -> R<()> {
        let i64t = self.llcx.i64_type();
        let i8t = self.llcx.i8_type();
        let f = self.cur_fn()?;
        let bb = |name: &str| self.llcx.append_basic_block(f, name);
        let (insert, in_place) = (bb("sort.few"), bb("sort.in_place"));
        let (setup, small, blocks, head, each, wide, free, done) = (
            bb("sort"),
            bb("sort.small"),
            bb("sort.blocks"),
            bb("sort.block.next"),
            bb("sort.block"),
            bb("sort.wide"),
            bb("sort.free"),
            bb("sort.done"),
        );
        let block = i64t.const_int(crate::mir::interp::MERGE_BLOCK as u64, false);
        let sz = i64t.const_int(size, false);
        let one = i64t.const_int(1, false);
        let malloc = self.libc_fn("malloc");
        let b = &self.builder;
        let v_b = b.build_alloca(i64t, "block").map_err(e)?;
        let short = b
            .build_int_compare(IntPredicate::ULT, n, i64t.const_int(2, false), "")
            .map_err(e)?;
        b.build_conditional_branch(short, done, insert).map_err(e)?;
        // At most SMALL_SORT elements sort in place, with no scratch.
        b.position_at_end(insert);
        let few = b
            .build_int_compare(
                IntPredicate::ULE,
                n,
                i64t.const_int(crate::mir::interp::SMALL_SORT as u64, false),
                "",
            )
            .map_err(e)?;
        b.build_conditional_branch(few, in_place, setup)
            .map_err(e)?;
        b.position_at_end(in_place);
        b.build_call(
            widths,
            &[
                buf.into(),
                buf.into(),
                n.into(),
                ctx.into(),
                one.into(),
                n.into(),
            ],
            "",
        )
        .map_err(e)?;
        b.build_unconditional_branch(done).map_err(e)?;
        b.position_at_end(setup);
        let room = b.build_int_mul(n, sz, "").map_err(e)?;
        let tmp = b
            .build_call(malloc, &[room.into()], "scratch")
            .map_err(e)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_pointer_value();
        let big = b
            .build_int_compare(IntPredicate::UGT, n, block, "")
            .map_err(e)?;
        b.build_conditional_branch(big, blocks, small).map_err(e)?;
        let call = |p: PointerValue<'ctx>,
                    t: PointerValue<'ctx>,
                    len: IntValue<'ctx>,
                    w: IntValue<'ctx>,
                    lim: IntValue<'ctx>|
         -> R<()> {
            b.build_call(
                widths,
                &[
                    p.into(),
                    t.into(),
                    len.into(),
                    ctx.into(),
                    w.into(),
                    lim.into(),
                ],
                "",
            )
            .map_err(e)?;
            Ok(())
        };
        b.position_at_end(small);
        call(buf, tmp, n, one, n)?;
        b.build_unconditional_branch(free).map_err(e)?;
        // Blocks of MERGE_BLOCK, the last one short.
        b.position_at_end(blocks);
        b.build_store(v_b, i64t.const_zero()).map_err(e)?;
        b.build_unconditional_branch(head).map_err(e)?;
        b.position_at_end(head);
        let at = b.build_load(i64t, v_b, "").map_err(e)?.into_int_value();
        let more = b
            .build_int_compare(IntPredicate::ULT, at, n, "")
            .map_err(e)?;
        b.build_conditional_branch(more, each, wide).map_err(e)?;
        b.position_at_end(each);
        let left = b.build_int_sub(n, at, "").map_err(e)?;
        let fits = b
            .build_int_compare(IntPredicate::ULT, left, block, "")
            .map_err(e)?;
        let len = b
            .build_select(fits, left, block, "")
            .map_err(e)?
            .into_int_value();
        let off = b.build_int_mul(at, sz, "").map_err(e)?;
        // SAFETY of the addresses: `at < n`, in buffers of `n` elements.
        let bp = unsafe { b.build_in_bounds_gep(i8t, buf, &[off], "") }.map_err(e)?;
        let tp = unsafe { b.build_in_bounds_gep(i8t, tmp, &[off], "") }.map_err(e)?;
        call(bp, tp, len, one, block)?;
        let next = b.build_int_add(at, block, "").map_err(e)?;
        b.build_store(v_b, next).map_err(e)?;
        b.build_unconditional_branch(head).map_err(e)?;
        b.position_at_end(wide);
        call(buf, tmp, n, block, n)?;
        b.build_unconditional_branch(free).map_err(e)?;
        b.position_at_end(free);
        self.free(tmp)?;
        self.builder.build_unconditional_branch(done).map_err(e)?;
        self.builder.position_at_end(done);
        Ok(())
    }

    /// The body of a [`Shim::PartSort`]. A short input, or one whose
    /// sampled elements rarely tie with the middle one, takes the merge
    /// sort; the rest is partitioned, which puts each element in place in
    /// about log2(distinct keys) passes of one comparison each, where the
    /// merge sort takes log2(n) (legacy's `emit_sort_partition_body`).
    #[allow(clippy::too_many_arguments)]
    fn build_part_sort(
        &mut self,
        fty: Ty,
        by_key: bool,
        el: Ty,
        size: u64,
        buf: PointerValue<'ctx>,
        n: IntValue<'ctx>,
        ctx: PointerValue<'ctx>,
    ) -> R<()> {
        // The interpreter's `sort_order` thresholds: the same calls.
        use crate::mir::interp::{PART_MIN, PART_ORD_HI, PART_ORD_LO, PART_PROBE, PART_PROBE_GATE};
        let (part_min, probe_n, probe_gate) =
            (PART_MIN as u64, PART_PROBE as u64, PART_PROBE_GATE as u64);
        let merge = self.shim_fn(Shim::MergeSort {
            f: fty,
            by_key,
            el,
            size,
        });
        let part = self.shim_fn(Shim::Partition {
            f: fty,
            by_key,
            el,
            size,
        });
        let cmp = self.shim_fn(Shim::SortBy { f: fty, by_key, el });
        let malloc = self.libc_fn("malloc");
        let f = self.cur_fn()?;
        let bb = |name: &str| self.llcx.append_basic_block(f, name);
        let (probe, p_head, p_body, judge, spread, go, by_merge, done) = (
            bb("probe"),
            bb("probe.k"),
            bb("probe.body"),
            bb("probe.judge"),
            bb("probe.spread"),
            bb("part"),
            bb("merge"),
            bb("done"),
        );
        let b = &self.builder;
        let i64t = self.llcx.i64_type();
        let i8t = self.llcx.i8_type();
        let sz = i64t.const_int(size, false);
        let one = i64t.const_int(1, false);
        let zero = i64t.const_zero();
        let (v_k, v_ties, v_ord, v_gate) = (
            b.build_alloca(i64t, "k").map_err(e)?,
            b.build_alloca(i64t, "ties").map_err(e)?,
            b.build_alloca(i64t, "ord").map_err(e)?,
            b.build_alloca(i64t, "gate").map_err(e)?,
        );
        let ld = |v: PointerValue<'ctx>| -> R<IntValue<'ctx>> {
            Ok(b.build_load(i64t, v, "").map_err(e)?.into_int_value())
        };
        let at = |k: IntValue<'ctx>| -> R<PointerValue<'ctx>> {
            let off = b.build_int_mul(k, sz, "").map_err(e)?;
            // SAFETY of the address: `k < n`, in a buffer of `n` elements.
            unsafe { b.build_in_bounds_gep(i8t, buf, &[off], "") }.map_err(e)
        };
        let short = b
            .build_int_compare(IntPredicate::ULE, n, i64t.const_int(part_min, false), "")
            .map_err(e)?;
        b.build_conditional_branch(short, by_merge, probe)
            .map_err(e)?;
        b.position_at_end(probe);
        let stride = b
            .build_int_unsigned_div(n, i64t.const_int(probe_n, false), "")
            .map_err(e)?;
        let mid = b
            .build_int_unsigned_div(n, i64t.const_int(2, false), "")
            .map_err(e)?;
        let pivot = at(mid)?;
        b.build_store(v_k, zero).map_err(e)?;
        b.build_store(v_ties, zero).map_err(e)?;
        b.build_store(v_ord, zero).map_err(e)?;
        b.build_unconditional_branch(p_head).map_err(e)?;
        b.position_at_end(p_head);
        let k = ld(v_k)?;
        let more = b
            .build_int_compare(IntPredicate::ULT, k, i64t.const_int(probe_n, false), "")
            .map_err(e)?;
        b.build_conditional_branch(more, p_body, judge).map_err(e)?;
        b.position_at_end(p_body);
        let k = ld(v_k)?;
        let ks = b.build_int_mul(k, stride, "").map_err(e)?;
        let x = at(ks)?;
        let o = b
            .build_call(cmp, &[ctx.into(), x.into(), pivot.into()], "")
            .map_err(e)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_int_value();
        let tie = b
            .build_int_compare(IntPredicate::EQ, o, o.get_type().const_zero(), "")
            .map_err(e)?;
        let tie = b.build_int_z_extend(tie, i64t, "").map_err(e)?;
        b.build_store(v_ties, b.build_int_add(ld(v_ties)?, tie, "").map_err(e)?)
            .map_err(e)?;
        // In order with the next one; `k * stride + 1 < n`, as stride >= 16.
        let y = at(b.build_int_add(ks, one, "").map_err(e)?)?;
        let o = b
            .build_call(cmp, &[ctx.into(), x.into(), y.into()], "")
            .map_err(e)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_int_value();
        let up = b
            .build_int_compare(IntPredicate::SLE, o, o.get_type().const_zero(), "")
            .map_err(e)?;
        let up = b.build_int_z_extend(up, i64t, "").map_err(e)?;
        b.build_store(v_ord, b.build_int_add(ld(v_ord)?, up, "").map_err(e)?)
            .map_err(e)?;
        b.build_store(v_k, b.build_int_add(k, one, "").map_err(e)?)
            .map_err(e)?;
        b.build_unconditional_branch(p_head).map_err(e)?;
        b.position_at_end(judge);
        let scaled = b
            .build_int_mul(ld(v_ties)?, i64t.const_int(probe_gate, false), "")
            .map_err(e)?;
        let few = b
            .build_int_compare(
                IntPredicate::UGE,
                scaled,
                i64t.const_int(probe_n, false),
                "",
            )
            .map_err(e)?;
        b.build_store(v_gate, one).map_err(e)?;
        b.build_conditional_branch(few, go, spread).map_err(e)?;
        // No runs to exploit either way: partition with no tie gate.
        b.position_at_end(spread);
        let ord = b
            .build_int_mul(ld(v_ord)?, i64t.const_int(100, false), "")
            .map_err(e)?;
        let lo_ok = b
            .build_int_compare(
                IntPredicate::UGE,
                ord,
                i64t.const_int(PART_ORD_LO as u64 * probe_n, false),
                "",
            )
            .map_err(e)?;
        let hi_ok = b
            .build_int_compare(
                IntPredicate::ULE,
                ord,
                i64t.const_int(PART_ORD_HI as u64 * probe_n, false),
                "",
            )
            .map_err(e)?;
        let band = b.build_and(lo_ok, hi_ok, "").map_err(e)?;
        b.build_store(v_gate, zero).map_err(e)?;
        b.build_conditional_branch(band, go, by_merge).map_err(e)?;
        b.position_at_end(go);
        let room = b.build_int_mul(n, sz, "").map_err(e)?;
        let tmp = b
            .build_call(malloc, &[room.into()], "scratch")
            .map_err(e)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_pointer_value();
        let tags = b
            .build_call(malloc, &[n.into()], "tags")
            .map_err(e)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_pointer_value();
        b.build_call(
            part,
            &[
                buf.into(),
                tmp.into(),
                tags.into(),
                zero.into(),
                n.into(),
                ctx.into(),
                zero.into(),
                ld(v_gate)?.into(),
                one.into(),
                zero.into(),
            ],
            "",
        )
        .map_err(e)?;
        self.free(tmp)?;
        self.free(tags)?;
        let b = &self.builder;
        b.build_unconditional_branch(done).map_err(e)?;
        b.position_at_end(by_merge);
        b.build_call(merge, &[buf.into(), n.into(), ctx.into()], "")
            .map_err(e)?;
        b.build_unconditional_branch(done).map_err(e)?;
        b.position_at_end(done);
        Ok(())
    }

    /// The body of a [`Shim::Partition`] (`f`). Each element of the range
    /// is compared once with a copy of the median of three of its
    /// elements, and the range is written to the other buffer split
    /// around it; the two sides are partitioned from there. The buffers
    /// swap roles each level, and a range reaches the sort's own buffer
    /// (`home` says whether it is in it) only when it is finished, so no
    /// level copies the whole range back.
    ///
    /// Ungated, one fused pass splits the range into the less elements, in
    /// order, and the rest, back to front (`rev` on that side's call): no
    /// count and no tags, and a reversed range is read from its end. Gated,
    /// or with nothing less than the pivot, the side of each element is
    /// counted first into `tags`, then the range is written in three runs
    /// (less, tied, greater), each in the order it had; a tied run is
    /// finished. Either way the split is stable, so for a comparator that
    /// is an order the result is the merge sort's. A range that is short,
    /// or too deep, or (gated) ties too rarely to pay for the pass, is
    /// merge sorted.
    fn build_partition(
        &mut self,
        f: FunctionValue<'ctx>,
        fty: Ty,
        by_key: bool,
        el: Ty,
        size: u64,
    ) -> R<()> {
        // The interpreter's `partition` thresholds: the same calls.
        use crate::mir::interp::{PART_DEPTH, PART_GATE, PART_SPAN};
        let (span, depth_max, gate) = (PART_SPAN as u64, PART_DEPTH as u64, PART_GATE as u64);
        let cmp = self.shim_fn(Shim::SortBy { f: fty, by_key, el });
        let widths = self.shim_fn(Shim::MergeWidths {
            f: fty,
            by_key,
            el,
            size,
        });
        let merge = self.shim_fn(Shim::MergeSort {
            f: fty,
            by_key,
            el,
            size,
        });
        let pp = |i: u32| -> R<PointerValue<'ctx>> {
            Ok(f.get_nth_param(i)
                .ok_or("a partition is missing a parameter")?
                .into_pointer_value())
        };
        let pi = |i: u32| -> R<IntValue<'ctx>> {
            Ok(f.get_nth_param(i)
                .ok_or("a partition is missing a parameter")?
                .into_int_value())
        };
        // The range is in `buf`; `tmp` is the other buffer. `rev` says the
        // range is in `buf` back to front, as a fused pass leaves its upper
        // side.
        let (buf, tmp, tags, lo, hi, ctx, depth, gated, home, rev) = (
            pp(0)?,
            pp(1)?,
            pp(2)?,
            pi(3)?,
            pi(4)?,
            pp(5)?,
            pi(6)?,
            pi(7)?,
            pi(8)?,
            pi(9)?,
        );
        let bb = |name: &str| self.llcx.append_basic_block(f, name);
        let (count, c_head, c_body, judge, split, s_head, s_body, s_done) = (
            bb("count"),
            bb("count.k"),
            bb("count.body"),
            bb("judge"),
            bb("split"),
            bb("scatter.k"),
            bb("scatter.body"),
            bb("scatter.done"),
        );
        let (left, after_left, right, leaf, leaf_small, leaf_big, done) = (
            bb("left"),
            bb("left.done"),
            bb("right"),
            bb("leaf"),
            bb("leaf.small"),
            bb("leaf.big"),
            bb("done"),
        );
        let (tied, back, settled, leaf_go, leaf_home) = (
            bb("tied"),
            bb("back"),
            bb("settled"),
            bb("leaf.go"),
            bb("leaf.home"),
        );
        let (pre, unrev, u_head, u_body, route) = (
            bb("pre"),
            bb("unrev"),
            bb("unrev.k"),
            bb("unrev.body"),
            bb("route"),
        );
        let (fused, f_done, f_split, f_retry) = (
            bb("fused"),
            bb("fused.done"),
            bb("fused.split"),
            bb("fused.retry"),
        );
        let (f_back, f_settled, f_left, f_after_left, f_right) = (
            bb("fused.back"),
            bb("fused.settled"),
            bb("fused.left"),
            bb("fused.left.done"),
            bb("fused.right"),
        );
        let b = &self.builder;
        let i64t = self.llcx.i64_type();
        let i8t = self.llcx.i8_type();
        let sz = i64t.const_int(size, false);
        let one = i64t.const_int(1, false);
        let zero = i64t.const_zero();
        let var = |name: &str| b.build_alloca(i64t, name).map_err(e);
        let (v_k, v_lt, v_eq, v_piv) = (var("k")?, var("lt")?, var("eq")?, var("piv.at")?);
        // The three runs' next free slots, as scalars so they live in
        // registers: an array indexed by the tag would carry each step's
        // cursor through memory into the next one's.
        let curs = [var("cur.lt")?, var("cur.eq")?, var("cur.gt")?];
        let piv = b
            .build_alloca(i8t.array_type(size as u32), "pivot")
            .map_err(e)?;
        // The comparator takes it as a `ref` to an element, which promises
        // the element's alignment: 16 covers every layout (B-2026-12-04-55).
        piv.as_instruction()
            .ok_or("an alloca is not an instruction")?
            .set_alignment(16)
            .map_err(e)?;
        let swp = b
            .build_alloca(i8t.array_type(size as u32), "swap")
            .map_err(e)?;
        // The comparator takes it as a `ref` to an element, which promises
        // the element's alignment: 16 covers every layout (B-2026-12-04-55).
        swp.as_instruction()
            .ok_or("an alloca is not an instruction")?
            .set_alignment(16)
            .map_err(e)?;
        let ld = |v: PointerValue<'ctx>| -> R<IntValue<'ctx>> {
            Ok(b.build_load(i64t, v, "").map_err(e)?.into_int_value())
        };
        let at = |q: PointerValue<'ctx>, k: IntValue<'ctx>| -> R<PointerValue<'ctx>> {
            let off = b.build_int_mul(k, sz, "").map_err(e)?;
            // SAFETY of the address: `k` is in `lo..=hi`, inside buffers of
            // the whole sort's length.
            unsafe { b.build_in_bounds_gep(i8t, q, &[off], "") }.map_err(e)
        };
        let ult = |x: IntValue<'ctx>, y: IntValue<'ctx>| {
            b.build_int_compare(IntPredicate::ULT, x, y, "").map_err(e)
        };
        let nonzero = |x: IntValue<'ctx>| {
            b.build_int_compare(IntPredicate::NE, x, zero, "")
                .map_err(e)
        };
        let len = b.build_int_sub(hi, lo, "len").map_err(e)?;
        let last = b.build_int_sub(hi, one, "").map_err(e)?;
        let short = b
            .build_int_compare(IntPredicate::ULE, len, i64t.const_int(span, false), "")
            .map_err(e)?;
        let deep = b
            .build_int_compare(
                IntPredicate::UGE,
                depth,
                i64t.const_int(depth_max, false),
                "",
            )
            .map_err(e)?;
        let stop = b.build_or(short, deep, "").map_err(e)?;
        let is_rev = nonzero(rev)?;
        let half = b.build_right_shift(len, one, false, "").map_err(e)?;
        let quarter = b
            .build_right_shift(len, i64t.const_int(2, false), false, "")
            .map_err(e)?;
        let flipped = b.build_xor(home, one, "").map_err(e)?;
        let deeper = b.build_int_add(depth, one, "").map_err(e)?;
        // An ungated range is split by one fused pass; the leaf and the
        // counted split take the range front to back.
        let counted = b.build_or(stop, nonzero(gated)?, "").map_err(e)?;
        b.build_conditional_branch(counted, pre, fused).map_err(e)?;
        b.position_at_end(pre);
        b.build_conditional_branch(is_rev, unrev, route)
            .map_err(e)?;
        // Back to front: turned around in place.
        b.position_at_end(unrev);
        b.build_store(v_k, zero).map_err(e)?;
        b.build_unconditional_branch(u_head).map_err(e)?;
        b.position_at_end(u_head);
        let k = ld(v_k)?;
        b.build_conditional_branch(ult(k, half)?, u_body, route)
            .map_err(e)?;
        b.position_at_end(u_body);
        let (x, y) = (
            at(buf, b.build_int_add(lo, k, "").map_err(e)?)?,
            at(buf, b.build_int_sub(last, k, "").map_err(e)?)?,
        );
        b.build_memcpy(swp, 1, x, 1, sz).map_err(e)?;
        b.build_memcpy(x, 1, y, 1, sz).map_err(e)?;
        b.build_memcpy(y, 1, swp, 1, sz).map_err(e)?;
        b.build_store(v_k, b.build_int_add(k, one, "").map_err(e)?)
            .map_err(e)?;
        b.build_unconditional_branch(u_head).map_err(e)?;
        b.position_at_end(route);
        b.build_conditional_branch(stop, leaf, count).map_err(e)?;
        // The pivot, copied to `piv`: the median of the quartiles and the
        // middle, in the interpreter's `median3` order of calls. `flip`
        // reads the range back to front.
        let median = |flip: IntValue<'ctx>| -> R<()> {
            let mid = b.build_int_add(lo, half, "").map_err(e)?;
            let qa = b.build_int_add(lo, quarter, "").map_err(e)?;
            let qc = b.build_int_add(mid, quarter, "").map_err(e)?;
            let place = |x: IntValue<'ctx>| -> R<IntValue<'ctx>> {
                let back = b
                    .build_int_sub(b.build_int_add(lo, last, "").map_err(e)?, x, "")
                    .map_err(e)?;
                Ok(b.build_select(flip, back, x, "")
                    .map_err(e)?
                    .into_int_value())
            };
            let order = |x: IntValue<'ctx>, y: IntValue<'ctx>| -> R<IntValue<'ctx>> {
                Ok(b.build_call(
                    cmp,
                    &[
                        ctx.into(),
                        at(buf, place(x)?)?.into(),
                        at(buf, place(y)?)?.into(),
                    ],
                    "",
                )
                .map_err(e)?
                .try_as_basic_value()
                .unwrap_basic()
                .into_int_value())
            };
            let sgt = |o: IntValue<'ctx>| {
                b.build_int_compare(IntPredicate::SGT, o, o.get_type().const_zero(), "")
                    .map_err(e)
            };
            let swap = sgt(order(qa, mid)?)?;
            let small = b
                .build_select(swap, mid, qa, "")
                .map_err(e)?
                .into_int_value();
            let big = b
                .build_select(swap, qa, mid, "")
                .map_err(e)?
                .into_int_value();
            b.build_store(v_piv, big).map_err(e)?;
            let (m_c, m_done) = (bb("median.c"), bb("median.done"));
            let past = sgt(order(big, qc)?)?;
            b.build_conditional_branch(past, m_c, m_done).map_err(e)?;
            b.position_at_end(m_c);
            let below = sgt(order(small, qc)?)?;
            let pick = b.build_select(below, small, qc, "").map_err(e)?;
            b.build_store(v_piv, pick).map_err(e)?;
            b.build_unconditional_branch(m_done).map_err(e)?;
            b.position_at_end(m_done);
            b.build_memcpy(piv, 1, at(buf, place(ld(v_piv)?)?)?, 1, sz)
                .map_err(e)?;
            Ok(())
        };
        let recurse = |from: IntValue<'ctx>, to: IntValue<'ctx>, rev: IntValue<'ctx>| -> R<()> {
            b.build_call(
                f,
                &[
                    tmp.into(),
                    buf.into(),
                    tags.into(),
                    from.into(),
                    to.into(),
                    ctx.into(),
                    deeper.into(),
                    gated.into(),
                    flipped.into(),
                    rev.into(),
                ],
                "",
            )
            .map_err(e)?;
            Ok(())
        };
        // One pass: each element against the pivot, the less ones to the
        // front of `tmp` in order and the rest to its back, back to front
        // (legacy's fused pass). A range read back to front is read from
        // its end, so the comparator sees each range front to back. With
        // nothing less than the pivot the split would not shrink, so the
        // range is counted instead, from the start.
        b.position_at_end(fused);
        median(is_rev)?;
        b.build_store(curs[0], lo).map_err(e)?;
        b.build_store(curs[2], last).map_err(e)?;
        let (f_fwd, f_bwd) = (bb("fused.fwd"), bb("fused.bwd"));
        b.build_conditional_branch(is_rev, f_bwd, f_fwd)
            .map_err(e)?;
        // A loop per direction, so each walks its range with a plain step.
        for (entry, from, step) in [(f_fwd, lo, one), (f_bwd, last, i64t.const_all_ones())] {
            let (head, body) = (bb("fused.k"), bb("fused.body"));
            b.position_at_end(entry);
            b.build_store(v_k, zero).map_err(e)?;
            b.build_unconditional_branch(head).map_err(e)?;
            b.position_at_end(head);
            b.build_conditional_branch(ult(ld(v_k)?, len)?, body, f_done)
                .map_err(e)?;
            b.position_at_end(body);
            let j = ld(v_k)?;
            let k = b
                .build_int_add(from, b.build_int_mul(j, step, "").map_err(e)?, "")
                .map_err(e)?;
            let x = at(buf, k)?;
            let o = b
                .build_call(cmp, &[ctx.into(), x.into(), piv.into()], "")
                .map_err(e)?
                .try_as_basic_value()
                .unwrap_basic()
                .into_int_value();
            let is_lt = b
                .build_int_compare(IntPredicate::SLT, o, o.get_type().const_zero(), "")
                .map_err(e)?;
            let (l, r) = (ld(curs[0])?, ld(curs[2])?);
            let to = b.build_select(is_lt, l, r, "").map_err(e)?.into_int_value();
            b.build_memcpy(at(tmp, to)?, 1, x, 1, sz).map_err(e)?;
            let lt1 = b.build_int_z_extend(is_lt, i64t, "").map_err(e)?;
            b.build_store(curs[0], b.build_int_add(l, lt1, "").map_err(e)?)
                .map_err(e)?;
            b.build_store(
                curs[2],
                b.build_int_sub(b.build_int_add(r, lt1, "").map_err(e)?, one, "")
                    .map_err(e)?,
            )
            .map_err(e)?;
            b.build_store(v_k, b.build_int_add(j, one, "").map_err(e)?)
                .map_err(e)?;
            b.build_unconditional_branch(head).map_err(e)?;
        }
        b.position_at_end(f_done);
        let c1 = ld(curs[0])?;
        let nlt = b.build_int_sub(c1, lo, "").map_err(e)?;
        let nge = b.build_int_sub(hi, c1, "").map_err(e)?;
        b.build_conditional_branch(nonzero(nlt)?, f_split, f_retry)
            .map_err(e)?;
        // `buf` is as it was: the counted split, from the start.
        b.position_at_end(f_retry);
        b.build_conditional_branch(is_rev, unrev, count)
            .map_err(e)?;
        // A side of one element is finished: home with it, when `tmp` is
        // not home.
        b.position_at_end(f_split);
        b.build_conditional_branch(nonzero(home)?, f_back, f_settled)
            .map_err(e)?;
        b.position_at_end(f_back);
        for (n, from) in [(nlt, lo), (nge, c1)] {
            let single = b
                .build_int_compare(IntPredicate::EQ, n, one, "")
                .map_err(e)?;
            let bytes = b
                .build_select(single, sz, zero, "")
                .map_err(e)?
                .into_int_value();
            b.build_memcpy(at(buf, from)?, 1, at(tmp, from)?, 1, bytes)
                .map_err(e)?;
        }
        b.build_unconditional_branch(f_settled).map_err(e)?;
        b.position_at_end(f_settled);
        b.build_conditional_branch(ult(one, nlt)?, f_left, f_after_left)
            .map_err(e)?;
        b.position_at_end(f_left);
        recurse(lo, c1, zero)?;
        b.build_unconditional_branch(f_after_left).map_err(e)?;
        b.position_at_end(f_after_left);
        b.build_conditional_branch(ult(one, nge)?, f_right, done)
            .map_err(e)?;
        b.position_at_end(f_right);
        recurse(c1, hi, one)?;
        b.build_unconditional_branch(done).map_err(e)?;
        // Each element against the pivot: tag 0 less, 1 tied, 2 greater.
        b.position_at_end(count);
        median(self.llcx.bool_type().const_zero())?;
        b.build_store(v_k, lo).map_err(e)?;
        b.build_store(v_lt, zero).map_err(e)?;
        b.build_store(v_eq, zero).map_err(e)?;
        b.build_unconditional_branch(c_head).map_err(e)?;
        b.position_at_end(c_head);
        b.build_conditional_branch(ult(ld(v_k)?, hi)?, c_body, judge)
            .map_err(e)?;
        b.position_at_end(c_body);
        let k = ld(v_k)?;
        let o = b
            .build_call(cmp, &[ctx.into(), at(buf, k)?.into(), piv.into()], "")
            .map_err(e)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_int_value();
        let oz = o.get_type().const_zero();
        let is_lt = b
            .build_int_compare(IntPredicate::SLT, o, oz, "")
            .map_err(e)?;
        let is_eq = b
            .build_int_compare(IntPredicate::EQ, o, oz, "")
            .map_err(e)?;
        // The adapter's order is -1, 0 or 1 ([`Self::sort_by_order`]),
        // so the tag (0 less, 1 tied, 2 greater) is the order plus one.
        // LLVM cannot see that range through the comparator, and spelled
        // as `1 + gt - lt` the count pass took 25 instructions an element
        // to legacy's 13 (kata 1665, B-2026-11-04-33).
        let tag = b
            .build_int_add(
                b.build_int_truncate(o, i8t, "").map_err(e)?,
                i8t.const_int(1, false),
                "tag",
            )
            .map_err(e)?;
        // SAFETY of the address: `k < hi`, in a buffer of the sort's length.
        let tp = unsafe { b.build_in_bounds_gep(i8t, tags, &[k], "") }.map_err(e)?;
        b.build_store(tp, tag).map_err(e)?;
        let add = |v: PointerValue<'ctx>, c: IntValue<'ctx>| -> R<()> {
            let c = b.build_int_z_extend(c, i64t, "").map_err(e)?;
            b.build_store(v, b.build_int_add(ld(v)?, c, "").map_err(e)?)
                .map_err(e)?;
            Ok(())
        };
        add(v_lt, is_lt)?;
        add(v_eq, is_eq)?;
        b.build_store(v_k, b.build_int_add(k, one, "").map_err(e)?)
            .map_err(e)?;
        b.build_unconditional_branch(c_head).map_err(e)?;
        // Too few ties to pay: merge. All tied: already in order.
        b.position_at_end(judge);
        let (lt, eq) = (ld(v_lt)?, ld(v_eq)?);
        let scaled = b
            .build_int_mul(eq, i64t.const_int(gate, false), "")
            .map_err(e)?;
        let rare = ult(scaled, len)?;
        let gate_on = b
            .build_int_compare(IntPredicate::NE, gated, zero, "")
            .map_err(e)?;
        let rare = b.build_and(rare, gate_on, "").map_err(e)?;
        let all = b
            .build_int_compare(IntPredicate::EQ, eq, len, "")
            .map_err(e)?;
        let to_split = bb("judge.split");
        b.build_conditional_branch(rare, leaf, to_split)
            .map_err(e)?;
        b.position_at_end(to_split);
        b.build_conditional_branch(all, tied, split).map_err(e)?;
        // All tied: in order where it is, so only taken home.
        b.position_at_end(tied);
        let bytes = b.build_int_mul(len, sz, "").map_err(e)?;
        let away = b
            .build_int_compare(IntPredicate::EQ, home, zero, "")
            .map_err(e)?;
        let to_home = bb("tied.home");
        b.build_conditional_branch(away, to_home, done).map_err(e)?;
        b.position_at_end(to_home);
        b.build_memcpy(at(tmp, lo)?, 1, at(buf, lo)?, 1, bytes)
            .map_err(e)?;
        b.build_unconditional_branch(done).map_err(e)?;
        // Each element to the next free slot of its run in `tmp`.
        b.position_at_end(split);
        let c1 = b.build_int_add(lo, lt, "").map_err(e)?;
        let c2 = b.build_int_add(c1, eq, "").map_err(e)?;
        for (v, c) in curs.iter().zip([lo, c1, c2]) {
            b.build_store(*v, c).map_err(e)?;
        }
        b.build_store(v_k, lo).map_err(e)?;
        b.build_unconditional_branch(s_head).map_err(e)?;
        b.position_at_end(s_head);
        b.build_conditional_branch(ult(ld(v_k)?, hi)?, s_body, s_done)
            .map_err(e)?;
        b.position_at_end(s_body);
        let k = ld(v_k)?;
        // SAFETY of the address: `k < hi`, as in the count.
        let tp = unsafe { b.build_in_bounds_gep(i8t, tags, &[k], "") }.map_err(e)?;
        let t = b.build_load(i8t, tp, "").map_err(e)?.into_int_value();
        let is = |n: u64| {
            b.build_int_compare(IntPredicate::EQ, t, i8t.const_int(n, false), "")
                .map_err(e)
        };
        let (t0, t1) = (is(0)?, is(1)?);
        let (k0, k1, k2) = (ld(curs[0])?, ld(curs[1])?, ld(curs[2])?);
        let c12 = b.build_select(t1, k1, k2, "").map_err(e)?;
        let c = b
            .build_select(t0, k0.into(), c12, "")
            .map_err(e)?
            .into_int_value();
        b.build_memcpy(at(tmp, c)?, 1, at(buf, k)?, 1, sz)
            .map_err(e)?;
        let t2 = b
            .build_not(b.build_or(t0, t1, "").map_err(e)?, "")
            .map_err(e)?;
        for (v, (kc, hit)) in curs.iter().zip([(k0, t0), (k1, t1), (k2, t2)]) {
            let inc = b.build_int_z_extend(hit, i64t, "").map_err(e)?;
            b.build_store(*v, b.build_int_add(kc, inc, "").map_err(e)?)
                .map_err(e)?;
        }
        b.build_store(v_k, b.build_int_add(k, one, "").map_err(e)?)
            .map_err(e)?;
        b.build_unconditional_branch(s_head).map_err(e)?;
        // The runs are in `tmp` now. When that is not home, the tied run
        // and a side of one element, which are finished, go back.
        b.position_at_end(s_done);
        let gt = b.build_int_sub(hi, c2, "").map_err(e)?;
        let tmp_away = b
            .build_int_compare(IntPredicate::NE, home, zero, "")
            .map_err(e)?;
        b.build_conditional_branch(tmp_away, back, settled)
            .map_err(e)?;
        b.position_at_end(back);
        let eq_bytes = b.build_int_mul(eq, sz, "").map_err(e)?;
        b.build_memcpy(at(buf, c1)?, 1, at(tmp, c1)?, 1, eq_bytes)
            .map_err(e)?;
        for (n, from) in [(lt, lo), (gt, c2)] {
            let single = b
                .build_int_compare(IntPredicate::EQ, n, one, "")
                .map_err(e)?;
            let bytes = b
                .build_select(single, sz, zero, "")
                .map_err(e)?
                .into_int_value();
            b.build_memcpy(at(buf, from)?, 1, at(tmp, from)?, 1, bytes)
                .map_err(e)?;
        }
        b.build_unconditional_branch(settled).map_err(e)?;
        b.position_at_end(settled);
        b.build_conditional_branch(ult(one, lt)?, left, after_left)
            .map_err(e)?;
        b.position_at_end(left);
        recurse(lo, c1, zero)?;
        b.build_unconditional_branch(after_left).map_err(e)?;
        b.position_at_end(after_left);
        b.build_conditional_branch(ult(one, gt)?, right, done)
            .map_err(e)?;
        b.position_at_end(right);
        recurse(c2, hi, zero)?;
        b.build_unconditional_branch(done).map_err(e)?;
        // The merge sort of the range, in its home buffer with the other as
        // scratch: its narrow passes here, or the whole schedule for a long
        // range.
        b.position_at_end(leaf);
        let at_home = b
            .build_int_compare(IntPredicate::NE, home, zero, "")
            .map_err(e)?;
        b.build_conditional_branch(at_home, leaf_go, leaf_home)
            .map_err(e)?;
        b.position_at_end(leaf_home);
        let bytes = b.build_int_mul(len, sz, "").map_err(e)?;
        b.build_memcpy(at(tmp, lo)?, 1, at(buf, lo)?, 1, bytes)
            .map_err(e)?;
        b.build_unconditional_branch(leaf_go).map_err(e)?;
        b.position_at_end(leaf_go);
        let (hb, ob) = (
            b.build_select(at_home, buf, tmp, "")
                .map_err(e)?
                .into_pointer_value(),
            b.build_select(at_home, tmp, buf, "")
                .map_err(e)?
                .into_pointer_value(),
        );
        let small = b
            .build_int_compare(
                IntPredicate::ULE,
                len,
                i64t.const_int(crate::mir::interp::MERGE_BLOCK as u64, false),
                "",
            )
            .map_err(e)?;
        b.build_conditional_branch(small, leaf_small, leaf_big)
            .map_err(e)?;
        b.position_at_end(leaf_small);
        let (bp, tp) = (at(hb, lo)?, at(ob, lo)?);
        b.build_call(
            widths,
            &[
                bp.into(),
                tp.into(),
                len.into(),
                ctx.into(),
                one.into(),
                len.into(),
            ],
            "",
        )
        .map_err(e)?;
        b.build_unconditional_branch(done).map_err(e)?;
        b.position_at_end(leaf_big);
        let bp = at(hb, lo)?;
        b.build_call(merge, &[bp.into(), len.into(), ctx.into()], "")
            .map_err(e)?;
        b.build_unconditional_branch(done).map_err(e)?;
        b.position_at_end(done);
        Ok(())
    }
}

/// `v`, through an empty `asm` the optimizer cannot look into, so
/// arithmetic on it is not folded back into a `select` or a branch.
fn opaque_i64<'ctx>(
    llcx: &'ctx inkwell::context::Context,
    b: &inkwell::builder::Builder<'ctx>,
    v: IntValue<'ctx>,
) -> R<IntValue<'ctx>> {
    let i64t = llcx.i64_type();
    let ft = i64t.fn_type(&[i64t.into()], false);
    let asm = llcx.create_inline_asm(
        ft,
        String::new(),
        "=r,0".to_string(),
        false,
        false,
        None,
        false,
    );
    Ok(b.build_indirect_call(ft, asm, &[v.into()], "")
        .map_err(e)?
        .try_as_basic_value()
        .unwrap_basic()
        .into_int_value())
}
