//! The elaborated `Drop` terminator and each type's drop glue.
//!
//! Elaboration (`crate::mir::elaborate`) has already decided every drop:
//! a `Drop` terminator in an elaborated body drops an initialized place,
//! and a maybe-initialized place is guarded by its flag, an ordinary `bool`
//! local that `body.rs` lowers like any other. So this file only has to
//! drop a value, and it does that the way the MIR interpreter's `drop_at`
//! does (core semantics §7.8):
//!
//! - an ADT with a `Drop` body runs it first, with every field alive, then
//!   drops its fields last to first (an enum: its active variant's);
//! - a tuple or closure drops its parts last to first, an array its
//!   elements first to last;
//! - a `String` frees its buffer, a `Vec` drops its elements first to last
//!   and then frees its buffer;
//! - a `shared` handle releases its box: at strong count 0 the body is
//!   dropped like the ADT's, and the box is freed when no weak handle
//!   keeps it; a `weak` handle (null when empty) frees a box whose strong
//!   count is already 0 when it was the last weak one;
//! - a `VecDeque` drops its elements front to back, across the wrap, then
//!   frees its buffer; a map or set drops each entry's key then its value,
//!   in the runtime table's order, then frees the table;
//! - an erased function value drops its captures through its own glue
//!   pointer and frees their block;
//! - a library cell hands its handle to the runtime (`LIBRARY_CELLS`).
//!
//! The glue of a type `T` is `void @"drop.T"(ptr)`, built once per type
//! and on demand, so recursive types (through a box or a buffer) are fine.

use std::collections::HashMap;

use inkwell::module::Linkage;
use inkwell::values::{BasicValue, FunctionValue, IntValue, PointerValue};
use inkwell::{AtomicOrdering, IntPredicate};

use super::table::Table;
use super::{Cx, R};
use crate::mir::coroutine;
use crate::mir::layout;
use crate::mir::place_ty::place_ty;
use crate::mir::ty::{AdtId, IntrinsicTy, TyKind};
use crate::mir::{BasicBlock, Place, Ty};

/// How the runtime drops a library cell.
#[derive(Clone, Copy)]
enum CellDrop {
    /// `void(ptr handle)`: the runtime owns everything behind the handle.
    /// A channel's undelivered payloads drop through the glue its
    /// `karac_mir_chan_new` recorded, once its last end is gone.
    Free(&'static str),
    /// A `OnceLock` / `OnceCell`: the held value, read through
    /// `karac_runtime_once_get` (null while unset), drops through its own
    /// glue, then `karac_runtime_once_free` frees the cell.
    Once,
    /// A `TaskHandle`: a malloc'd block holding its task's state and result
    /// (null once joined, `backend/mir/task.rs`). A finished task's result
    /// drops through its glue before the block is freed; a running one's
    /// block is marked detached, for the task to free.
    Boxed,
    /// An `Arena`: its items drop through their glue, last pushed first,
    /// then `karac_mir_arena_free` frees it.
    Arena,
    /// A `LazyLock`: a malloc'd block holding a `OnceLock` handle and the
    /// erased initializer after it (`backend/mir/cells.rs`). The held value
    /// and the cell drop as a `OnceLock`'s, then the initializer, then the
    /// block is freed.
    Lazy,
}

/// The library cells whose contents live in the runtime, behind a one-word
/// handle at offset 0 (the interpreter drops them by hand in
/// `Interp::drop_adt`), with how the runtime drops one. A null handle (a
/// hand-built literal) owns nothing. An unjoined `TaskHandle` drops the
/// result its task left. `Atomic[T]` holds a `T` in place,
/// which is never a type that owns anything.
const LIBRARY_CELLS: &[(&str, CellDrop)] = &[
    ("Sender", CellDrop::Free("karac_mir_chan_drop_sender")),
    ("Receiver", CellDrop::Free("karac_mir_chan_drop_receiver")),
    ("File", CellDrop::Free("karac_runtime_file_close")),
    // A `BufWriter` flushes first, ignoring a failure.
    ("BufReader", CellDrop::Free("karac_mir_buf_free")),
    ("BufWriter", CellDrop::Free("karac_mir_buf_free")),
    // `std.process` (B-2026-10-15-6): a dropped child neither waits nor
    // kills; a pipe or `Stdio` closes what it holds.
    ("Stdio", CellDrop::Free("karac_mir_stdio_free")),
    ("ChildProcess", CellDrop::Free("karac_mir_child_free")),
    ("ChildStdout", CellDrop::Free("karac_mir_pipe_free")),
    ("ChildStderr", CellDrop::Free("karac_mir_pipe_free")),
    ("ChildStdin", CellDrop::Free("karac_mir_pipe_free")),
    ("CString", CellDrop::Free("karac_mir_cstring_free")),
    ("Interner", CellDrop::Free("karac_mir_interner_free")),
    ("OnceLock", CellDrop::Once),
    ("OnceCell", CellDrop::Once),
    ("TaskHandle", CellDrop::Boxed),
    // Its tasks have returned: the transform waits for that first.
    ("TaskGroup", CellDrop::Free("karac_mir_group_drop")),
    ("Arena", CellDrop::Arena),
    ("LazyLock", CellDrop::Lazy),
];

/// Library types whose builtin `Drop` does nothing here, as in the
/// interpreter: a `critical_section` guard (interrupts were never masked),
/// and the handles of registries that outlive them.
const NOOP_DROPS: &[&str] = &["CriticalSectionGuard", "Semaphore", "RateLimiter"];

const ONCE_GET: &str = "karac_runtime_once_get";
const ONCE_FREE: &str = "karac_runtime_once_free";

/// The glue built or requested so far.
#[derive(Default)]
pub(super) struct Glue<'ctx> {
    fns: HashMap<Ty, FunctionValue<'ctx>>,
    /// The release of a `shared` type's box once its strong count is 0
    /// (`void @"last.shared T"(ptr box)`), kept out of the glue so the
    /// glue itself is a small count decrement that inlines.
    last: HashMap<Ty, FunctionValue<'ctx>>,
    /// Requested but not built yet (`true`: a `last` function).
    todo: Vec<(Ty, FunctionValue<'ctx>, bool)>,
}

/// The abort of a drop that reaches a suspending `Drop` body where it
/// cannot wait (B-2026-11-17-35).
const SUSPENDING_DROP: &str = "a `Drop` body that suspends was reached from a drop that cannot wait (one outside the routes `suspending_drop` lowers; B-2026-11-17-35)";

/// How the release of a `shared` struct reaches the handles of its own type
/// held in its body ([`Cx::drain_plan`]): each part at its offset in the
/// value that holds it.
#[derive(Clone)]
enum Part {
    /// A handle of the type itself (or an `Option` of one, a bare pointer).
    Handle(u64),
    /// A field whose drop runs no `Drop` body (`weak`, `String`, a `Vec`
    /// of plain data).
    Quiet(u64, Ty),
    /// A `Vec` whose elements are each the part (at offset 0), `size`
    /// bytes apart.
    Vec(u64, Box<Part>, u64),
    /// A `Map` whose values are each the part (at offset 0); its keys drop
    /// quietly or not at all.
    Map(u64, Table, Box<Part>),
    /// A plain struct (no `Drop` body) whose fields are these parts.
    Struct(u64, Vec<Part>),
    /// A struct with a `Drop` body, whose fields are these parts: its body
    /// runs as a task off the worklist, in its turn (B-2026-11-17-139).
    Owned(u64, Ty, AdtId, Vec<Part>),
    /// A plain enum: for each variant whose fields need a drop, its parts.
    Enum(u64, Ty, Vec<(u32, Vec<Part>)>),
    /// A `VecDeque` ring whose elements are each the part (at offset 0),
    /// `size` bytes apart (B-2026-11-18-28).
    Deque(u64, Box<Part>, u64),
    /// A boxed field: a pointer, null or to a heap value that is the part
    /// (at offset 0) (B-2026-11-18-28).
    Boxed(u64, Box<Part>),
    /// A value of a recursive type met again inside itself: a task that
    /// takes its parts, planned once per type (B-2026-11-18-28).
    Typed(u64, Ty),
    /// A `OnceLock` / `OnceCell` handle: its held value, when set, is the
    /// part (at offset 0 of `karac_runtime_once_get`'s pointer), and the
    /// cell is freed once its parts are taken (B-2026-11-18-37).
    Once(u64, Box<Part>),
}

/// The tasks of one drained release: each type's `Drop` body (if any) and
/// parts, in the order they were first needed; a `RUN` entry's kind picks
/// one.
struct Tasks {
    owner: Ty,
    list: Vec<(Ty, Option<AdtId>, Vec<Part>)>,
}

/// Whether the parts hold a handle anywhere.
fn holds_handle(parts: &[Part]) -> bool {
    parts.iter().any(|p| match p {
        // A recursive type is assumed to hold one: its plan is taken only
        // when it is needed.
        Part::Handle(_) | Part::Typed(..) => true,
        Part::Quiet(..) => false,
        Part::Vec(_, e, _)
        | Part::Map(_, _, e)
        | Part::Deque(_, e, _)
        | Part::Boxed(_, e)
        | Part::Once(_, e) => holds_handle(std::slice::from_ref(&**e)),
        Part::Struct(_, ps) | Part::Owned(_, _, _, ps) => holds_handle(ps),
        Part::Enum(_, _, vs) => vs.iter().any(|(_, ps)| holds_handle(ps)),
    })
}

/// Whether the parts hold a struct with a `Drop` body anywhere: its body
/// runs later, so the memory holding it is freed by a task after it.
fn defers(parts: &[Part]) -> bool {
    parts.iter().any(|p| match p {
        Part::Handle(_) | Part::Quiet(..) => false,
        Part::Owned(..) | Part::Typed(..) => true,
        Part::Vec(_, e, _)
        | Part::Map(_, _, e)
        | Part::Deque(_, e, _)
        | Part::Boxed(_, e)
        | Part::Once(_, e) => defers(std::slice::from_ref(&**e)),
        Part::Struct(_, ps) => defers(ps),
        Part::Enum(_, _, vs) => vs.iter().any(|(_, ps)| defers(ps)),
    })
}

/// What an entry of the drained release's worklist does with its pointer
/// ([`Cx::release_drained`]): `HANDLE` releases it, the others free memory
/// whose contents were waiting on tasks above them, and from `RUN` on,
/// each runs one [`Part::Owned`]'s `Drop` body and takes its parts.
const TASK_HANDLE: u64 = 0;
const TASK_FREE_BUF: u64 = 1;
const TASK_FREE_MAP: u64 = 2;
const TASK_FREE_BOX: u64 = 3;
const TASK_RUN: u64 = 4;

/// The quiet fields of a body ([`Cx::own_handle_fields`]): offset and type.
type QuietFields = Vec<(u64, Ty)>;

fn err<T>(e: impl ToString) -> R<T> {
    Err(e.to_string())
}

impl<'ctx> Cx<'ctx, '_> {
    /// `drop(place) -> target`: the place's glue when its type owns
    /// anything, then on to `target`. Unwinding is not lowered: a panic
    /// in a `Drop` body aborts (core semantics §10).
    pub(super) fn drop_terminator(&mut self, place: &Place, target: BasicBlock) -> R<()> {
        let ty = place_ty(self.cur()?, self.tys, place)?.ty;
        // A boxed field's box goes with its value.
        let (p, slot) = self.place_box(place)?;
        if self.tys.needs_drop(ty) {
            self.call_glue(p, ty)?;
        }
        if let Some(slot) = slot {
            self.free_box(slot)?;
        }
        self.builder
            .build_unconditional_branch(self.blocks[target.index()])
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The drop glue of `ty`, declared now and built by [`Cx::finish_glue`].
    pub fn glue_fn(&mut self, ty: Ty) -> FunctionValue<'ctx> {
        if let Some(&f) = self.glue.fns.get(&ty) {
            return f;
        }
        let fn_ty = self
            .llcx
            .void_type()
            .fn_type(&[self.ptr_ty().into()], false);
        let name = format!("drop.{}", self.tys.display(ty));
        let f = self
            .module
            .add_function(&name, fn_ty, Some(Linkage::Internal));
        if self.map_drop_boundary(ty) {
            self.keep_map_boundary(f);
        }
        self.glue.fns.insert(ty, f);
        self.glue.todo.push((ty, f, false));
        f
    }

    /// The release of the box of the `shared` type `ty` at strong count 0,
    /// declared now and built by [`Cx::finish_glue`].
    fn last_fn(&mut self, ty: Ty) -> FunctionValue<'ctx> {
        if let Some(&f) = self.glue.last.get(&ty) {
            return f;
        }
        let fn_ty = self
            .llcx
            .void_type()
            .fn_type(&[self.ptr_ty().into()], false);
        let name = format!("last.{}", self.tys.display(ty));
        let f = self
            .module
            .add_function(&name, fn_ty, Some(Linkage::Internal));
        self.glue.last.insert(ty, f);
        self.glue.todo.push((ty, f, true));
        f
    }

    /// Whether glue has been requested and not built yet.
    pub(super) fn glue_pending(&self) -> bool {
        !self.glue.todo.is_empty()
    }

    /// Builds every glue function requested so far, and those they request.
    pub fn finish_glue(&mut self) -> R<()> {
        while let Some((ty, f, last)) = self.glue.todo.pop() {
            let entry = self.llcx.append_basic_block(f, "entry");
            self.builder.position_at_end(entry);
            let p = f
                .get_first_param()
                .ok_or("glue has no parameter")?
                .into_pointer_value();
            match (last, self.tys.kind(ty)) {
                (true, TyKind::Shared(a)) => self.release_last(p, ty, a)?,
                _ => self.drop_value(p, ty)?,
            }
            self.builder.build_return(None).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub(super) fn call_glue(&mut self, p: PointerValue<'ctx>, ty: Ty) -> R<()> {
        // A `shared` handle, and an `Option` of one held as a bare pointer,
        // release in line: the count's decrement and zero test at the drop
        // site, with only the box's last release out of line. Through the
        // glue function each release was a call, and a self-recursive one
        // LLVM keeps out of line (154M calls in kata 510, B-2026-11-08-9).
        if let TyKind::Shared(a) = self.tys.kind(ty) {
            return self.release(p, ty, a);
        }
        let held = layout::null_niche(self.tys, ty)
            .and_then(|(_, some)| self.tys.field_ty(ty, Some(some), 0))
            .and_then(|inner| match self.tys.kind(inner) {
                TyKind::Shared(a) => Some((inner, a)),
                _ => None,
            });
        if let Some((inner, a)) = held {
            let b = self.load_ptr(p)?;
            let live = self
                .builder
                .build_is_not_null(b, "")
                .map_err(|e| e.to_string())?;
            return self.if_then(live, |cx| cx.release(p, inner, a));
        }
        let f = self.glue_fn(ty);
        self.builder
            .build_call(f, &[p.into()], "")
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Drops the value of type `ty` at `p`, at the builder's position.
    fn drop_value(&mut self, p: PointerValue<'ctx>, ty: Ty) -> R<()> {
        match self.tys.kind(ty) {
            TyKind::Adt(a) => {
                let name = self.tys.adt(a).name.clone();
                if let Some(co) = coroutine::frame_owner(&name) {
                    // A coroutine frame's fields are initialized only as its
                    // state says, so its own `drop_frame` drops it.
                    let slot = self.entry_slot(8, "frame")?;
                    self.builder
                        .build_store(slot, p)
                        .map_err(|e| e.to_string())?;
                    let f = self.function(&coroutine::drop_frame_name(co))?;
                    let ret = self.entry_slot(0, "unit")?;
                    self.builder
                        .build_call(f, &[ret.into(), slot.into()], "")
                        .map_err(|e| e.to_string())?;
                    return Ok(());
                }
                if let Some(rt) = self.cell_drop(a) {
                    return self.drop_cell(p, ty, rt);
                }
                // A library type's own drop, never a user type's of the
                // same name.
                let lib = self.tys.adt(a).library_name().unwrap_or("").to_string();
                if lib == "Atomic" {
                    return Ok(());
                }
                if lib == "Mutex" {
                    // A `Mutex[T]` holds its `T` in place.
                    if let Some(held) = self
                        .tys
                        .tcx()
                        .adt_of(ty)
                        .and_then(|(_, a)| a.first().copied())
                    {
                        if self.tys.needs_drop(held) {
                            self.call_glue(p, held)?;
                        }
                    }
                    return Ok(());
                }
                match lib.as_str() {
                    // The pool's own reference, or the connection's value
                    // back to its pool (`pool.rs`). The owner's drop closes
                    // the pool first: its idle values drop now, and a loan
                    // that outlives it drops its value when it comes back
                    // (pool.md, Giving values back).
                    "Pool" => {
                        let h = self.load_ptr(p)?;
                        let live = self
                            .builder
                            .build_is_not_null(h, "")
                            .map_err(|e| e.to_string())?;
                        self.if_then(live, |cx| cx.rt("pool_close", &[h.into()]))?;
                        return self.rt("pool_drop", &[h.into()]);
                    }
                    // A slot `__acquire_step` counted for a value the
                    // factory did not make (it failed, or its task was
                    // cancelled while it ran) gives the count back.
                    "PoolSlot" => {
                        let h = self.load_ptr(p)?;
                        let live = self
                            .builder
                            .build_is_not_null(h, "")
                            .map_err(|e| e.to_string())?;
                        return self.if_then(live, |cx| {
                            let back = cx.llcx.i64_type().const_int(u64::MAX, false);
                            cx.rt_int("pool_count", &[h.into(), back.into()], 8)?;
                            Ok(())
                        });
                    }
                    "PooledConnection" => {
                        let null = self.ptr_ty().const_null();
                        return self.pool_conn_return(p, ty, null);
                    }
                    _ => {}
                }
                if NOOP_DROPS.contains(&lib.as_str()) {
                    return Ok(());
                }
                // A client `Response` / `HttpError` forgets its runtime
                // side-table entries as it drops (B-2026-12-04-64).
                if name == "Response" || name == "HttpError" {
                    let field = if name == "Response" {
                        "body"
                    } else {
                        "message"
                    };
                    if let Some(k) = self.tys.adt(a).variants[0]
                        .fields
                        .iter()
                        .position(|(n, _)| n == field)
                    {
                        let off = self.field_offset(ty, None, k as u32)?;
                        let src = self.offset(p, off)?;
                        let body = self.load_ptr(src)?;
                        let n = self.load_len(self.offset(src, 8)?)?;
                        let f = self.extern_fn(
                            "karac_runtime_http_mir_forget",
                            self.llcx.void_type().fn_type(
                                &[self.ptr_ty().into(), self.llcx.i64_type().into()],
                                false,
                            ),
                        );
                        self.builder
                            .build_call(f, &[body.into(), n.into()], "")
                            .map_err(|e| e.to_string())?;
                    }
                }
                if lib == "Secret" {
                    // secret.md § Clone, drop and zeroize: the inner
                    // buffer's bytes are overwritten before it is freed.
                    self.zeroize_secret(p, ty)?;
                }
                if self.adt_has_drop_body(a)? {
                    // `fn T.drop(mut ref self)`: its argument slot holds
                    // the reference.
                    let slot = self.entry_slot(8, "self")?;
                    self.builder
                        .build_store(slot, p)
                        .map_err(|e| e.to_string())?;
                    self.call_drop_body(a, ty, slot)?;
                }
                self.drop_fields(p, ty)
            }
            TyKind::Shared(a) => self.release(p, ty, a),
            TyKind::Weak(_) => self.release_weak(p, ty),
            TyKind::Tuple(ts) | TyKind::Closure(_, ts) => {
                for i in (0..ts.len()).rev() {
                    if self.tys.needs_drop(ts[i]) {
                        let off = self.field_offset(ty, None, i as u32)?;
                        let q = self.offset(p, off)?;
                        self.call_glue(q, ts[i])?;
                    }
                }
                Ok(())
            }
            TyKind::Array(e, n) => {
                if self.tys.needs_drop(e) {
                    self.each_elem(p, self.i64(n), e)?;
                }
                Ok(())
            }
            TyKind::Intrinsic(IntrinsicTy::String) => self.free_buffer(p),
            TyKind::Intrinsic(IntrinsicTy::Vec(e)) => {
                if self.tys.needs_drop(e) {
                    let buf = self.load_ptr(p)?;
                    let len = self.load_i64(self.offset(p, 8)?)?;
                    self.each_elem(buf, len, e)?;
                }
                self.free_buffer(p)
            }
            TyKind::Intrinsic(IntrinsicTy::VecDeque(e)) => {
                if self.tys.needs_drop(e) {
                    self.drop_ring(p, e)?;
                }
                self.free_buffer_at(p, 24)
            }
            TyKind::Intrinsic(
                IntrinsicTy::Map(..)
                | IntrinsicTy::SortedMap(..)
                | IntrinsicTy::Set(_)
                | IntrinsicTy::SortedSet(_),
            ) => self.drop_table(p, ty),
            TyKind::Fn { .. } => self.drop_erased_fn(p),
            TyKind::Dyn { .. } => self.drop_dyn(p),
            _ => err(format!(
                "MIR to LLVM: dropping a `{}` is not lowered yet",
                self.tys.display(ty)
            )),
        }
    }

    fn adt_has_drop_body(&self, a: AdtId) -> R<bool> {
        Ok(self.tys.adt(a).has_drop_impl)
    }

    /// How the runtime drops the library cell `a`, if it is one.
    fn cell_drop(&self, a: AdtId) -> Option<CellDrop> {
        let name = self.tys.adt(a).library_name()?.to_string();
        LIBRARY_CELLS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|&(_, d)| d)
    }

    /// Drops the library cell of type `ty` at `p` through the runtime.
    fn drop_cell(&mut self, p: PointerValue<'ctx>, ty: Ty, how: CellDrop) -> R<()> {
        let pt = self.ptr_ty();
        let void = self.llcx.void_type();
        let h = self.load_ptr(p)?;
        let null = self
            .builder
            .build_is_null(h, "")
            .map_err(|e| e.to_string())?;
        let some = self
            .builder
            .build_not(null, "")
            .map_err(|e| e.to_string())?;
        match how {
            CellDrop::Free(rt) => {
                let f = self.extern_fn(rt, void.fn_type(&[pt.into()], false));
                self.if_then(some, |cx| {
                    cx.builder
                        .build_call(f, &[h.into()], "")
                        .map_err(|e| e.to_string())?;
                    Ok(())
                })
            }
            CellDrop::Boxed => {
                let held = self
                    .tys
                    .tcx()
                    .adt_of(ty)
                    .and_then(|(_, args)| args.first().copied())
                    .ok_or("a TaskHandle has no result type")?;
                self.if_then(some, |cx| {
                    // Detach while the task runs, in one compare-and-swap
                    // with the task's mark; a task that already finished
                    // left the block to the handle.
                    let r = cx
                        .builder
                        .build_cmpxchg(
                            h,
                            cx.i64(super::task::RUNNING),
                            cx.i64(super::task::DETACHED),
                            AtomicOrdering::AcquireRelease,
                            AtomicOrdering::Acquire,
                        )
                        .map_err(|e| e.to_string())?;
                    let state = cx
                        .builder
                        .build_extract_value(r, 0, "")
                        .map_err(|e| e.to_string())?
                        .into_int_value();
                    let running = cx
                        .builder
                        .build_extract_value(r, 1, "")
                        .map_err(|e| e.to_string())?
                        .into_int_value();
                    let f = cx.cur_fn()?;
                    let (done, end) = (
                        cx.llcx.append_basic_block(f, "done"),
                        cx.llcx.append_basic_block(f, "dropped"),
                    );
                    cx.builder
                        .build_conditional_branch(running, end, done)
                        .map_err(|e| e.to_string())?;
                    cx.builder.position_at_end(done);
                    // A cancelled task left no result.
                    if cx.tys.needs_drop(held) {
                        let returned = cx
                            .builder
                            .build_int_compare(
                                IntPredicate::NE,
                                state,
                                cx.i64(super::task::CANCELLED),
                                "",
                            )
                            .map_err(|e| e.to_string())?;
                        cx.if_then(returned, |cx| {
                            let at = cx.offset(h, cx.task_result_offset(held)?)?;
                            cx.call_glue(at, held)
                        })?;
                    }
                    cx.free(h)?;
                    cx.builder
                        .build_unconditional_branch(end)
                        .map_err(|e| e.to_string())?;
                    cx.builder.position_at_end(end);
                    Ok(())
                })
            }
            CellDrop::Lazy => {
                let held = self
                    .tys
                    .tcx()
                    .adt_of(ty)
                    .and_then(|(_, args)| args.first().copied())
                    .ok_or("a LazyLock has no type argument")?;
                let init = self.tys.intern(TyKind::Fn {
                    ref_captures: false,
                    params: Vec::new(),
                    ret: held,
                    kind: crate::mir::ty::FnKind::Fn,
                });
                // The `OnceLock` drop reads only the held type, which is
                // this type's argument as it is a `OnceLock`'s.
                self.if_then(some, |cx| {
                    cx.drop_cell(h, ty, CellDrop::Once)?;
                    cx.call_glue(cx.offset(h, 8)?, init)?;
                    cx.free(h)
                })
            }
            CellDrop::Arena => {
                let held = self
                    .tys
                    .tcx()
                    .adt_of(ty)
                    .and_then(|(_, args)| args.first().copied())
                    .ok_or("an Arena has no item type")?;
                let free =
                    self.extern_fn("karac_mir_arena_free", void.fn_type(&[pt.into()], false));
                self.if_then(some, |cx| {
                    let n = cx.load_i64(cx.offset(h, 8)?)?;
                    cx.drop_back_to(h, cx.i64(0), n, held)?;
                    cx.builder
                        .build_call(free, &[h.into()], "")
                        .map_err(|e| e.to_string())?;
                    Ok(())
                })
            }
            CellDrop::Once => {
                let held = self
                    .tys
                    .tcx()
                    .adt_of(ty)
                    .and_then(|(_, args)| args.first().copied())
                    .filter(|&t| self.tys.needs_drop(t));
                let get = self.extern_fn(ONCE_GET, pt.fn_type(&[pt.into()], false));
                let free = self.extern_fn(ONCE_FREE, void.fn_type(&[pt.into()], false));
                self.if_then(some, |cx| {
                    if let Some(t) = held {
                        let v = cx
                            .builder
                            .build_call(get, &[h.into()], "held")
                            .map_err(|e| e.to_string())?
                            .try_as_basic_value()
                            .basic()
                            .ok_or("karac_runtime_once_get returns nothing")?
                            .into_pointer_value();
                        let set = cx
                            .builder
                            .build_is_not_null(v, "")
                            .map_err(|e| e.to_string())?;
                        cx.if_then(set, |cx| cx.call_glue(v, t))?;
                    }
                    cx.builder
                        .build_call(free, &[h.into()], "")
                        .map_err(|e| e.to_string())?;
                    Ok(())
                })
            }
        }
    }

    /// Drops the items `from..to` of the vector at `v`, last first.
    pub(super) fn drop_back_to(
        &mut self,
        v: PointerValue<'ctx>,
        from: IntValue<'ctx>,
        to: IntValue<'ctx>,
        e: Ty,
    ) -> R<()> {
        if !self.tys.needs_drop(e) {
            return Ok(());
        }
        let size = self.layout(e)?.size;
        let buf = self.load_ptr(v)?;
        let n = self
            .builder
            .build_int_sub(to, from, "")
            .map_err(|e| e.to_string())?;
        self.count_loop(n, |cx, i| {
            let j = cx
                .builder
                .build_int_sub(to, i, "")
                .map_err(|e| e.to_string())?;
            let j = cx
                .builder
                .build_int_sub(j, cx.i64(1), "")
                .map_err(|e| e.to_string())?;
            let x = cx.elem_ptr(buf, j, size)?;
            cx.call_glue(x, e)
        })
    }

    /// Drops the elements of the `VecDeque` ring at `p`: `len` of them from
    /// slot `head`, wrapping at `cap`, front to back.
    pub(super) fn drop_ring(&mut self, p: PointerValue<'ctx>, e: Ty) -> R<()> {
        let size = self.layout(e)?.size;
        let buf = self.load_ptr(p)?;
        let head = self.load_i64(self.offset(p, 8)?)?;
        let len = self.load_i64(self.offset(p, 16)?)?;
        let cap = self.load_i64(self.offset(p, 24)?)?;
        let b = &self.builder;
        let room = b.build_int_sub(cap, head, "").map_err(|e| e.to_string())?;
        let fits = b
            .build_int_compare(IntPredicate::ULE, len, room, "")
            .map_err(|e| e.to_string())?;
        let first = b
            .build_select(fits, len, room, "first")
            .map_err(|e| e.to_string())?
            .into_int_value();
        let wrapped = b
            .build_int_sub(len, first, "wrapped")
            .map_err(|e| e.to_string())?;
        let at = b
            .build_int_mul(head, self.i64(size), "")
            .map_err(|e| e.to_string())?;
        // SAFETY: slot `head < cap` of a buffer of `cap` elements (or the
        // end of an empty one, which is not read).
        let front = unsafe {
            b.build_in_bounds_gep(self.llcx.i8_type(), buf, &[at], "")
                .map_err(|e| e.to_string())?
        };
        self.each_elem(front, first, e)?;
        self.each_elem(buf, wrapped, e)
    }

    /// Drops the erased function value `{code, env, drop}` at `p`: its
    /// captures through `drop`, then their block. A null `env` owns
    /// nothing; a null `drop` has captures that own nothing.
    fn drop_erased_fn(&mut self, p: PointerValue<'ctx>) -> R<()> {
        let env = self.load_ptr(self.offset(p, 8)?)?;
        let null = self
            .builder
            .build_is_null(env, "")
            .map_err(|e| e.to_string())?;
        let some = self
            .builder
            .build_not(null, "")
            .map_err(|e| e.to_string())?;
        self.if_then(some, |cx| {
            let d = cx.load_ptr(cx.offset(p, 16)?)?;
            let no = cx.builder.build_is_null(d, "").map_err(|e| e.to_string())?;
            let has = cx.builder.build_not(no, "").map_err(|e| e.to_string())?;
            cx.if_then(has, |cx| {
                let ty = cx.llcx.void_type().fn_type(&[cx.ptr_ty().into()], false);
                cx.builder
                    .build_indirect_call(ty, d, &[env.into()], "")
                    .map_err(|e| e.to_string())?;
                Ok(())
            })?;
            cx.free(env)
        })
    }

    /// Calls the `Drop` body of the ADT `a` (instance `ty`), whose argument
    /// slot `slot` holds the `mut ref` to the value.
    fn call_drop_body(&mut self, a: AdtId, ty: Ty, slot: PointerValue<'ctx>) -> R<()> {
        let program = self.program;
        let Some(name) = program
            .drop_impls
            .get(&a)
            .or_else(|| program.drop_by_ty.get(&ty))
        else {
            return err(format!(
                "no Drop body registered for `{}`",
                self.tys.display(ty)
            ));
        };
        if !program.bodies.contains_key(name) && self.tys.adt(a).name == "BoundedChannel" {
            // The `#[compiler_builtin]` Drop: both counts of the runtime
            // channel the first word holds.
            let v = self.load_ptr(slot)?;
            let h = self.load_ptr(v)?;
            let i8t = self.llcx.i8_type();
            for s in [1, 0] {
                self.rt("chan_end", &[h.into(), i8t.const_int(s, false).into()])?;
            }
            return Ok(());
        }
        if !program.bodies.contains_key(name)
            && self.io_drop(&self.tys.adt(a).name.clone(), slot)?
        {
            return Ok(());
        }
        if !program.bodies.contains_key(name)
            && program.bodies.contains_key(&coroutine::resume_name(name))
        {
            // A `Drop` body that suspends, reached from glue that cannot
            // wait: `suspending_drop` lowers every drop MIR can reach to a
            // suspending call, and the rest stop here (B-2026-11-17-35).
            self.abort_with(SUSPENDING_DROP)?;
            let after = self
                .llcx
                .append_basic_block(self.cur_fn()?, "drop.unreached");
            self.builder.position_at_end(after);
            return Ok(());
        }
        let f = self.function(name)?;
        let ret = self.entry_slot(0, "unit")?;
        self.builder
            .build_call(f, &[ret.into(), slot.into()], "")
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Drops the fields of the ADT body at `p` of type `ty` (plain or
    /// `shared`), last to first; for an enum, those of the active variant.
    fn drop_fields(&mut self, p: PointerValue<'ctx>, ty: Ty) -> R<()> {
        let Some((adt, _)) = self.tys.tcx().adt_of(ty) else {
            return err(format!("`{}` is not an ADT", self.tys.display(ty)));
        };
        if !adt.is_enum {
            return self.drop_variant_fields(p, ty, None, adt.variants[0].fields.len());
        }
        let Some(tag) = layout::enum_tag(self.tys, ty) else {
            return Ok(());
        };
        let tag_ty = self.int_ty(tag.size as u32 * 8);
        let f = self.cur_fn()?;
        let done = self.llcx.append_basic_block(f, "dropped");
        let mut cases = Vec::new();
        for (v, var) in adt.variants.iter().enumerate() {
            let owns = (0..var.fields.len() as u32).any(|i| {
                self.tys
                    .field_ty(ty, Some(v as u32), i)
                    .is_some_and(|t| self.tys.needs_drop(t))
            });
            if owns {
                let bb = self.llcx.append_basic_block(f, &format!("variant{v}"));
                cases.push((tag_ty.const_int(v as u64, false), bb, v, var.fields.len()));
            }
        }
        let tag_v = self.tag_at(p, ty)?;
        let arms: Vec<_> = cases.iter().map(|(k, bb, _, _)| (*k, *bb)).collect();
        self.builder
            .build_switch(tag_v, done, &arms)
            .map_err(|e| e.to_string())?;
        for (_, bb, v, n) in cases {
            self.builder.position_at_end(bb);
            self.drop_variant_fields(p, ty, Some(v as u32), n)?;
            self.builder
                .build_unconditional_branch(done)
                .map_err(|e| e.to_string())?;
        }
        self.builder.position_at_end(done);
        Ok(())
    }

    fn drop_variant_fields(
        &mut self,
        p: PointerValue<'ctx>,
        ty: Ty,
        v: Option<u32>,
        n: usize,
    ) -> R<()> {
        for i in (0..n as u32).rev() {
            let Some(fty) = self.tys.field_ty(ty, v, i) else {
                return err(format!("`{}` has no field {i}", self.tys.display(ty)));
            };
            let q = self.offset(p, self.field_offset(ty, v, i)?)?;
            if layout::boxed_field(self.tys, ty, v, i) {
                let b = self.load_ptr(q)?;
                let live = self
                    .builder
                    .build_is_not_null(b, "")
                    .map_err(|e| e.to_string())?;
                self.if_then(live, |cx| {
                    if cx.tys.needs_drop(fty) {
                        cx.call_glue(b, fty)?;
                    }
                    cx.free(b)
                })?;
            } else if self.tys.needs_drop(fty) {
                self.call_glue(q, fty)?;
            }
        }
        Ok(())
    }

    /// Releases the `shared` handle at `p`: the box's own release
    /// ([`Cx::release_last`]) runs when this was the last strong handle.
    fn release(&mut self, p: PointerValue<'ctx>, ty: Ty, _a: AdtId) -> R<()> {
        let b = self.load_ptr(p)?;
        let left = self.add_count(b, false, self.atomic_counts(ty))?;
        let last = self.is_zero(left)?;
        let f = self.last_fn(ty);
        self.if_then(last, |cx| {
            cx.builder
                .build_call(f, &[b.into()], "")
                .map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    /// The body of `last.shared T`: drops the body of the box `b`, whose
    /// strong count is 0, and frees the box when no weak handle keeps it.
    /// When the body's only field that needs dropping is another handle
    /// of the same type (`next: Option[Node]`), that handle is released
    /// last, after the box is freed, and its box in turn by the same loop,
    /// so a long chain is not dropped by one call per node.
    fn release_last(&mut self, b0: PointerValue<'ctx>, ty: Ty, a: AdtId) -> R<()> {
        if let Some((offs, quiet)) = self.own_handle_fields(ty)?.filter(|(o, _)| o.len() > 1) {
            return self.release_tree(b0, ty, a, &offs, &quiet);
        }
        if self.own_handle_fields(ty)?.is_none() {
            if let Some(parts) = self.drain_plan(ty, ty)?.filter(|p| holds_handle(p)) {
                return self.release_drained(b0, ty, a, &parts);
            }
        }
        let chain = self.chain_field(ty)?;
        let cur = self.entry_slot(8, "box")?;
        self.store(cur, b0.into())?;
        let f = self.cur_fn()?;
        let top = self.llcx.append_basic_block(f, "release");
        self.builder
            .build_unconditional_branch(top)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(top);
        let b = self.load_ptr(cur)?;
        // The weak count the strong handles held together keeps the box
        // through the drop, so the body may release the last weak handle
        // to its own box without freeing it. A type no `weak` type names
        // has no weak count, and its box goes with its last strong handle.
        let atomic = self.atomic_counts(ty);
        let weak = self.has_weak_count(ty);
        if self.adt_has_drop_body(a)? {
            // The body takes a reference to a handle, as every read
            // through one does: a handle on `b`.
            let h = self.entry_slot(8, "handle")?;
            self.store(h, b.into())?;
            let slot = self.entry_slot(8, "self")?;
            self.store(slot, h.into())?;
            self.call_drop_body(a, ty, slot)?;
        }
        let off = self
            .shared_body_off(ty)
            .ok_or_else(|| format!("`{}` has no layout", self.tys.display(ty)))?;
        let body = self.offset(b, off)?;
        let next = match &chain {
            // Every other field is plain data or quiet: the quiet ones
            // drop, and the handle is taken.
            Some((foff, quiet)) => {
                self.drop_quiet(body, quiet)?;
                Some(self.load_ptr(self.offset(body, *foff)?)?)
            }
            None => {
                self.drop_fields(body, ty)?;
                None
            }
        };
        if weak {
            let wp = self.weak_count_ptr(b, ty)?;
            let left = self.add_count(wp, false, atomic)?;
            let no_weak = self.is_zero(left)?;
            self.if_then(no_weak, |cx| cx.free(b))?;
        } else {
            self.free(b)?;
        }
        if let Some(next) = next {
            let null = self
                .builder
                .build_is_null(next, "")
                .map_err(|e| e.to_string())?;
            let some = self
                .builder
                .build_not(null, "")
                .map_err(|e| e.to_string())?;
            let more = self.llcx.append_basic_block(f, "next");
            let done = self.llcx.append_basic_block(f, "released");
            self.builder
                .build_conditional_branch(some, more, done)
                .map_err(|e| e.to_string())?;
            self.builder.position_at_end(more);
            let left = self.add_count(next, false, atomic)?;
            self.store(cur, next.into())?;
            let last = self.is_zero(left)?;
            self.builder
                .build_conditional_branch(last, top, done)
                .map_err(|e| e.to_string())?;
            self.builder.position_at_end(done);
        }
        Ok(())
    }

    /// [`Cx::release_last`] for a `shared` struct whose fields needing a
    /// drop are two or more handles of its own type at `offs` (a tree's
    /// `left` and `right`): the boxes whose bodies still have handles to
    /// release form a stack, kept in those bodies' own handle slots, so a
    /// deep tree is not dropped by one call per level (B-2026-11-16-311:
    /// wasm's engine stack ended a 20000-deep one). Each box's handles are
    /// released last to first, each subtree whole before the next, as
    /// the recursive glue releases them, so `Drop` bodies run in the same
    /// order. A box waiting on the stack is freed once its last handle is
    /// released; its strong count is 0, so no handle can reach its body.
    fn release_tree(
        &mut self,
        b0: PointerValue<'ctx>,
        ty: Ty,
        a: AdtId,
        offs: &[u64],
        quiet: &[(u64, Ty)],
    ) -> R<()> {
        let k = offs.len();
        let atomic = self.atomic_counts(ty);
        let off = self
            .shared_body_off(ty)
            .ok_or_else(|| format!("`{}` has no layout", self.tys.display(ty)))?;
        let null = self.ptr_ty().const_null();
        let cur = self.entry_slot(8, "box")?;
        let stack = self.entry_slot(8, "pending")?;
        self.store(cur, b0.into())?;
        self.store(stack, null.into())?;
        let f = self.cur_fn()?;
        let top = self.llcx.append_basic_block(f, "release");
        let pop = self.llcx.append_basic_block(f, "pending");
        let cell = self.llcx.append_basic_block(f, "cell");
        let done = self.llcx.append_basic_block(f, "released");
        self.builder
            .build_unconditional_branch(top)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(top);
        let b = self.load_ptr(cur)?;
        if self.adt_has_drop_body(a)? {
            let h = self.entry_slot(8, "handle")?;
            self.store(h, b.into())?;
            let slot = self.entry_slot(8, "self")?;
            self.store(slot, h.into())?;
            self.call_drop_body(a, ty, slot)?;
        }
        let body = self.offset(b, off)?;
        self.drop_quiet(body, quiet)?;
        let mut hs = Vec::with_capacity(k);
        for &o in offs {
            hs.push(self.load_ptr(self.offset(body, o)?)?);
        }
        // The body, its handles taken, becomes the stack's top cell: the
        // first slot links the cell below, the others hold the handles
        // still to release, all but the last field's.
        self.store(self.offset(body, offs[0])?, self.load_ptr(stack)?.into())?;
        for i in 0..k - 1 {
            self.store(self.offset(body, offs[i + 1])?, hs[i].into())?;
        }
        self.store(stack, b.into())?;
        self.release_into(hs[k - 1], cur, top, pop, atomic)?;
        self.builder.position_at_end(pop);
        let s = self.load_ptr(stack)?;
        let empty = self
            .builder
            .build_is_null(s, "")
            .map_err(|e| e.to_string())?;
        self.builder
            .build_conditional_branch(empty, done, cell)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(cell);
        let sbody = self.offset(s, off)?;
        for i in (0..k - 1).rev() {
            let p = self.offset(sbody, offs[i + 1])?;
            let h = self.load_ptr(p)?;
            self.store(p, null.into())?;
            let next = self.llcx.append_basic_block(f, "cell.next");
            self.release_into(h, cur, top, next, atomic)?;
            self.builder.position_at_end(next);
        }
        let below = self.load_ptr(self.offset(sbody, offs[0])?)?;
        self.store(stack, below.into())?;
        self.free_dropped_box(s, ty)?;
        self.builder
            .build_unconditional_branch(pop)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(done);
        Ok(())
    }

    /// Releases the handle `h` (null for `None`): when it was its box's
    /// last strong handle, `cur` takes the box and the code goes to `top`
    /// to release it; otherwise to `otherwise`.
    fn release_into(
        &mut self,
        h: PointerValue<'ctx>,
        cur: PointerValue<'ctx>,
        top: inkwell::basic_block::BasicBlock<'ctx>,
        otherwise: inkwell::basic_block::BasicBlock<'ctx>,
        atomic: bool,
    ) -> R<()> {
        let f = self.cur_fn()?;
        let some = self.llcx.append_basic_block(f, "handle");
        let last = self.llcx.append_basic_block(f, "handle.last");
        let null = self
            .builder
            .build_is_null(h, "")
            .map_err(|e| e.to_string())?;
        self.builder
            .build_conditional_branch(null, otherwise, some)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(some);
        let left = self.add_count(h, false, atomic)?;
        let zero = self.is_zero(left)?;
        self.builder
            .build_conditional_branch(zero, last, otherwise)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(last);
        self.store(cur, h.into())?;
        self.builder
            .build_unconditional_branch(top)
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Frees the box `b`, whose body is dropped, unless a `weak` handle
    /// still keeps it.
    fn free_dropped_box(&mut self, b: PointerValue<'ctx>, ty: Ty) -> R<()> {
        if self.has_weak_count(ty) {
            let atomic = self.atomic_counts(ty);
            let wp = self.weak_count_ptr(b, ty)?;
            let left = self.add_count(wp, false, atomic)?;
            let no_weak = self.is_zero(left)?;
            self.if_then(no_weak, |cx| cx.free(b))
        } else {
            self.free(b)
        }
    }

    /// For the `shared` struct `ty` whose only field needing a drop, past
    /// the quiet ones ([`Cx::own_handle_fields`]), is a handle of `ty`
    /// itself (as `ty` or as an `Option[ty]` held as a bare pointer), that
    /// field's offset in the body, and the quiet fields.
    fn chain_field(&self, ty: Ty) -> R<Option<(u64, QuietFields)>> {
        Ok(match self.own_handle_fields(ty)? {
            Some((h, quiet)) if h.len() == 1 => Some((h[0], quiet)),
            _ => None,
        })
    }

    /// For the `shared` struct `ty` each of whose fields needing a drop is
    /// a handle of `ty` itself (as `ty` or as an `Option[ty]` held as a
    /// bare pointer) or a quiet one, those handles' offsets in the body, in
    /// field order, and the quiet fields' offsets and types; `None` when
    /// another field needs a drop or no handle does. A quiet field's drop
    /// runs no `Drop` body (a `weak` handle, a `String`, a `Vec` of plain
    /// data), so when it runs among the handles' releases is not seen
    /// (B-2026-11-17-117).
    fn own_handle_fields(&self, ty: Ty) -> R<Option<(Vec<u64>, QuietFields)>> {
        let Some((adt, _)) = self.tys.tcx().adt_of(ty) else {
            return Ok(None);
        };
        if adt.is_enum {
            return Ok(None);
        }
        let mut found = Vec::new();
        let mut quiet = Vec::new();
        for f in 0..adt.variants[0].fields.len() as u32 {
            let Some(ft) = self.tys.field_ty(ty, None, f) else {
                return Ok(None);
            };
            if !self.tys.needs_drop(ft) {
                continue;
            }
            let own = ft == ty
                || (layout::null_niche(self.tys, ft).is_some()
                    && self
                        .tys
                        .tcx()
                        .adt_of(ft)
                        .and_then(|(_, a)| a.first().copied())
                        == Some(ty));
            if own {
                found.push(self.field_offset(ty, None, f)?);
                continue;
            }
            let is_quiet = !layout::boxed_field(self.tys, ty, None, f)
                && match self.tys.kind(ft) {
                    TyKind::Weak(_) | TyKind::Intrinsic(IntrinsicTy::String) => true,
                    TyKind::Intrinsic(IntrinsicTy::Vec(e)) => !self.tys.needs_drop(e),
                    _ => false,
                };
            if !is_quiet {
                return Ok(None);
            }
            quiet.push((self.field_offset(ty, None, f)?, ft));
        }
        Ok((!found.is_empty()).then_some((found, quiet)))
    }

    /// Whether `ft` is a handle of the `shared` type `owner` (as `owner`
    /// or as an `Option[owner]` held as a bare pointer).
    fn is_own_handle(&self, ft: Ty, owner: Ty) -> bool {
        ft == owner
            || (layout::null_niche(self.tys, ft).is_some()
                && self
                    .tys
                    .tcx()
                    .adt_of(ft)
                    .and_then(|(_, a)| a.first().copied())
                    == Some(owner))
    }

    /// Whether dropping `ft` runs no `Drop` body.
    fn is_quiet(&self, ft: Ty) -> bool {
        match self.tys.kind(ft) {
            TyKind::Weak(_) | TyKind::Intrinsic(IntrinsicTy::String) => true,
            TyKind::Intrinsic(IntrinsicTy::Vec(e)) => !self.tys.needs_drop(e),
            _ => false,
        }
    }

    /// The parts of the struct `ty` (the body of the `shared` type
    /// `owner`, or a struct inside it) through which the release of
    /// `owner` reaches its own handles, in field order: each field needing
    /// a drop is such a handle, a quiet field, a container (`Vec`,
    /// `VecDeque`, a map) of parts, a box of one, a struct or an enum of
    /// parts. A type met again inside itself (a recursive enum) is a task
    /// planned on its own. `None` when another field needs a drop
    /// (B-2026-11-17-138, B-2026-11-17-139, B-2026-11-18-28).
    fn drain_plan(&self, ty: Ty, owner: Ty) -> R<Option<Vec<Part>>> {
        let Some((adt, _)) = self.tys.tcx().adt_of(ty) else {
            return Ok(None);
        };
        if adt.is_enum {
            return Ok(None);
        }
        let n = adt.variants[0].fields.len();
        self.fields_plan(ty, None, n, owner, 0, &mut Vec::new())
    }

    /// The parts of the fields of `ty` (of its variant `v`, for an enum).
    fn fields_plan(
        &self,
        ty: Ty,
        v: Option<u32>,
        n: usize,
        owner: Ty,
        depth: u32,
        open: &mut Vec<Ty>,
    ) -> R<Option<Vec<Part>>> {
        let mut parts = Vec::new();
        for f in 0..n as u32 {
            let Some(ft) = self.tys.field_ty(ty, v, f) else {
                return Ok(None);
            };
            if !self.tys.needs_drop(ft) {
                continue;
            }
            let off = self.field_offset(ty, v, f)?;
            if layout::boxed_field(self.tys, ty, v, f) {
                let Some(inner) = self.part_at(ft, 0, owner, depth + 1, open)? else {
                    return Ok(None);
                };
                parts.push(Part::Boxed(off, Box::new(inner)));
                continue;
            }
            let Some(part) = self.part_at(ft, off, owner, depth, open)? else {
                return Ok(None);
            };
            parts.push(part);
        }
        Ok(Some(parts))
    }

    /// The part a value of type `ft` at `off` is in a drain plan. `open`
    /// holds the types being planned around it: meeting one again is a
    /// recursive type, planned once as its own task ([`Part::Typed`]).
    fn part_at(
        &self,
        ft: Ty,
        off: u64,
        owner: Ty,
        depth: u32,
        open: &mut Vec<Ty>,
    ) -> R<Option<Part>> {
        if self.is_own_handle(ft, owner) {
            return Ok(Some(Part::Handle(off)));
        }
        if self.is_quiet(ft) {
            return Ok(Some(Part::Quiet(off, ft)));
        }
        // Only a type that grows without repeating (`W[Vec[T]]` inside
        // `W[T]`) gets this deep.
        if depth > 32 {
            return Ok(None);
        }
        if let TyKind::Intrinsic(IntrinsicTy::Vec(e)) = self.tys.kind(ft) {
            let Some(elem) = self.part_at(e, 0, owner, depth + 1, open)? else {
                return Ok(None);
            };
            return Ok(Some(Part::Vec(off, Box::new(elem), self.layout(e)?.size)));
        }
        if let TyKind::Intrinsic(IntrinsicTy::VecDeque(e)) = self.tys.kind(ft) {
            let Some(elem) = self.part_at(e, 0, owner, depth + 1, open)? else {
                return Ok(None);
            };
            return Ok(Some(Part::Deque(off, Box::new(elem), self.layout(e)?.size)));
        }
        if let Some(t) = self.table_of(ft) {
            // A set's entries are its keys, each the part; a map's keys
            // drop quietly or not at all (B-2026-11-18-37).
            let v = match t.val {
                Some(v) if !self.tys.needs_drop(t.key) || self.is_quiet(t.key) => v,
                Some(_) => return Ok(None),
                None => t.key,
            };
            let Some(elem) = self.part_at(v, 0, owner, depth + 1, open)? else {
                return Ok(None);
            };
            return Ok(Some(Part::Map(off, t, Box::new(elem))));
        }
        let TyKind::Adt(a) = self.tys.kind(ft) else {
            return Ok(None);
        };
        // A library cell whose contents are in reach (B-2026-11-18-37): a
        // `Mutex[T]` holds its `T` in place, and a `OnceLock` / `OnceCell`
        // holds its value behind the runtime's handle. The others' contents
        // live in the runtime, and drop through their own paths.
        let lib = self.tys.adt(a).library_name().unwrap_or("").to_string();
        let held = self
            .tys
            .tcx()
            .adt_of(ft)
            .and_then(|(_, args)| args.first().copied());
        match (lib.as_str(), held) {
            ("Mutex", Some(t)) => return self.part_at(t, off, owner, depth + 1, open),
            ("OnceLock" | "OnceCell", Some(t)) => {
                let Some(elem) = self.part_at(t, 0, owner, depth + 1, open)? else {
                    return Ok(None);
                };
                // A value whose memory a later task frees is not drained:
                // the cell would be freed under it.
                if defers(std::slice::from_ref(&elem)) {
                    return Ok(None);
                }
                return Ok(Some(Part::Once(off, Box::new(elem))));
            }
            _ => {}
        }
        if open.contains(&ft) {
            return Ok(Some(Part::Typed(off, ft)));
        }
        open.push(ft);
        let part = self.adt_part(ft, a, off, owner, depth, open);
        open.pop();
        part
    }

    /// [`Cx::part_at`] for the user struct or enum (or `Option` /
    /// `Result`) `ft`.
    fn adt_part(
        &self,
        ft: Ty,
        a: AdtId,
        off: u64,
        owner: Ty,
        depth: u32,
        open: &mut Vec<Ty>,
    ) -> R<Option<Part>> {
        let def = self.tys.adt(a);
        if coroutine::frame_owner(&def.name).is_some() {
            return Ok(None);
        }
        let has_drop = def.has_drop_impl;
        if def.is_enum {
            if !matches!(def.library_name(), None | Some("Option" | "Result")) {
                return Ok(None);
            }
            let Some((adt, _)) = self.tys.tcx().adt_of(ft) else {
                return Ok(None);
            };
            let counts: Vec<usize> = adt.variants.iter().map(|v| v.fields.len()).collect();
            let mut vs = Vec::new();
            for (v, n) in counts.into_iter().enumerate() {
                let Some(ps) = self.fields_plan(ft, Some(v as u32), n, owner, depth + 1, open)?
                else {
                    return Ok(None);
                };
                if !ps.is_empty() {
                    vs.push((v as u32, ps));
                }
            }
            // An enum with a `Drop` body is a task like such a struct: its
            // body, then its active variant's parts (B-2026-11-18-28).
            return Ok(Some(if has_drop {
                Part::Owned(off, ft, a, vec![Part::Enum(0, ft, vs)])
            } else {
                Part::Enum(off, ft, vs)
            }));
        }
        if def.library_name().is_some() {
            return Ok(None);
        }
        let Some((adt, _)) = self.tys.tcx().adt_of(ft) else {
            return Ok(None);
        };
        let n = adt.variants[0].fields.len();
        let Some(ps) = self.fields_plan(ft, None, n, owner, depth + 1, open)? else {
            return Ok(None);
        };
        Ok(Some(if has_drop {
            Part::Owned(off, ft, a, ps)
        } else {
            Part::Struct(off, ps)
        }))
    }

    /// The task of a [`Part::Typed`] value of type `ty`: its `Drop` body,
    /// if any, and its parts, planned with `ty` itself open so a value of
    /// it inside is another such task.
    fn task_plan(&self, ty: Ty, owner: Ty) -> R<(Option<AdtId>, Vec<Part>)> {
        let TyKind::Adt(a) = self.tys.kind(ty) else {
            return err(format!("`{}` is not an ADT", self.tys.display(ty)));
        };
        let mut open = vec![ty];
        match self.adt_part(ty, a, 0, owner, 0, &mut open)? {
            Some(Part::Owned(_, _, a, ps)) => Ok((Some(a), ps)),
            Some(Part::Struct(_, ps)) => Ok((None, ps)),
            Some(p @ Part::Enum(..)) => Ok((None, vec![p])),
            _ => err(format!(
                "`{}` has no drain plan of its own",
                self.tys.display(ty)
            )),
        }
    }

    /// [`Cx::release_last`] for a `shared` struct whose own handles sit in
    /// `Vec`s, `Map`s, structs or enums in its body (an n-ary tree's
    /// `children`, a trie's map of nodes, an AST's `Vec` of node enums):
    /// one growable worklist holds what is still to do, last to be done
    /// first. Releasing a box runs its `Drop` body, pushes its handles and
    /// its fields' `Drop` bodies (tasks), drops its quiet fields and frees
    /// what nothing waits on. Each entry is then popped and done: a handle
    /// released (a box whose last handle that was going the same way), a
    /// task run (its `Drop` body, then its own parts pushed), or memory a
    /// finished task's value lived in freed. Each value's parts are done
    /// in the order its drop glue does them, each whole before the next,
    /// so `Drop` bodies run in the recursive release's order
    /// (B-2026-11-17-138, B-2026-11-17-139).
    fn release_drained(
        &mut self,
        b0: PointerValue<'ctx>,
        ty: Ty,
        a: AdtId,
        parts: &[Part],
    ) -> R<()> {
        let atomic = self.atomic_counts(ty);
        let off = self
            .shared_body_off(ty)
            .ok_or_else(|| format!("`{}` has no layout", self.tys.display(ty)))?;
        let null = self.ptr_ty().const_null();
        let cur = self.entry_slot(8, "box")?;
        // The worklist, a `Vec` of (kind, pointer) pairs the runtime grows.
        let stack = self.entry_slot(24, "pending")?;
        self.store(cur, b0.into())?;
        self.store(stack, null.into())?;
        self.store(self.offset(stack, 8)?, self.i64(0).into())?;
        self.store(self.offset(stack, 16)?, self.i64(0).into())?;
        let f = self.cur_fn()?;
        let top = self.llcx.append_basic_block(f, "release");
        let pop = self.llcx.append_basic_block(f, "pending");
        let take = self.llcx.append_basic_block(f, "pending.take");
        let done = self.llcx.append_basic_block(f, "released");
        self.builder
            .build_unconditional_branch(top)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(top);
        let b = self.load_ptr(cur)?;
        if self.adt_has_drop_body(a)? {
            let h = self.entry_slot(8, "handle")?;
            self.store(h, b.into())?;
            let slot = self.entry_slot(8, "self")?;
            self.store(slot, h.into())?;
            self.call_drop_body(a, ty, slot)?;
        }
        let body = self.offset(b, off)?;
        let mut tasks = Tasks {
            owner: ty,
            list: Vec::new(),
        };
        let late = defers(parts);
        if late {
            self.push_entry(TASK_FREE_BOX, b, stack)?;
        }
        self.push_parts(body, parts, stack, &mut tasks)?;
        self.finish_parts(body, parts)?;
        if !late {
            self.free_dropped_box(b, ty)?;
        }
        self.builder
            .build_unconditional_branch(pop)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(pop);
        let len = self.load_i64(self.offset(stack, 8)?)?;
        let empty = self
            .builder
            .build_int_compare(IntPredicate::EQ, len, self.i64(0), "")
            .map_err(|e| e.to_string())?;
        self.builder
            .build_conditional_branch(empty, done, take)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(take);
        let last = self
            .builder
            .build_int_sub(len, self.i64(1), "")
            .map_err(|e| e.to_string())?;
        self.store(self.offset(stack, 8)?, last.into())?;
        let buf = self.load_ptr(stack)?;
        let at = self
            .builder
            .build_int_mul(last, self.i64(16), "")
            .map_err(|e| e.to_string())?;
        // SAFETY: `last < len`, the worklist's length.
        let slot = unsafe {
            self.builder
                .build_in_bounds_gep(self.llcx.i8_type(), buf, &[at], "")
                .map_err(|e| e.to_string())?
        };
        let kind = self.load_i64(slot)?;
        let p = self.load_ptr(self.offset(slot, 8)?)?;
        let handle = self.llcx.append_basic_block(f, "pending.handle");
        let free_buf = self.llcx.append_basic_block(f, "pending.free_buf");
        let free_map = self.llcx.append_basic_block(f, "pending.free_map");
        let free_box = self.llcx.append_basic_block(f, "pending.free_box");
        let mut arms = vec![
            (self.i64(TASK_FREE_BUF), free_buf),
            (self.i64(TASK_FREE_MAP), free_map),
            (self.i64(TASK_FREE_BOX), free_box),
        ];
        self.builder.position_at_end(handle);
        self.release_into(p, cur, top, pop, atomic)?;
        self.builder.position_at_end(free_buf);
        self.free(p)?;
        self.builder
            .build_unconditional_branch(pop)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(free_map);
        self.rt("map_free", &[p.into()])?;
        self.builder
            .build_unconditional_branch(pop)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(free_box);
        self.free_dropped_box(p, ty)?;
        self.builder
            .build_unconditional_branch(pop)
            .map_err(|e| e.to_string())?;
        let mut k = 0;
        while k < tasks.list.len() {
            let (tty, ta, tparts) = tasks.list[k].clone();
            let run = self.llcx.append_basic_block(f, "pending.run");
            arms.push((self.i64(TASK_RUN + k as u64), run));
            self.builder.position_at_end(run);
            let me = self.entry_slot(8, "self")?;
            self.store(me, p.into())?;
            if let Some(ta) = ta {
                self.call_drop_body(ta, tty, me)?;
            }
            self.push_parts(p, &tparts, stack, &mut tasks)?;
            self.finish_parts(p, &tparts)?;
            self.builder
                .build_unconditional_branch(pop)
                .map_err(|e| e.to_string())?;
            k += 1;
        }
        self.builder.position_at_end(take);
        self.builder
            .build_switch(kind, handle, &arms)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(done);
        self.free_buffer(stack)
    }

    /// Pushes what `parts` (the value at `base`) leave to do on `stack`,
    /// the one to do last first: fields first to last, each field's
    /// entries in the reverse of the order its glue does them. A struct
    /// with a `Drop` body becomes a task, registered in `tasks` once per
    /// type; memory holding one is freed by an entry beneath it.
    fn push_parts(
        &mut self,
        base: PointerValue<'ctx>,
        parts: &[Part],
        stack: PointerValue<'ctx>,
        tasks: &mut Tasks,
    ) -> R<()> {
        for part in parts {
            match part {
                Part::Handle(off) => {
                    let h = self.load_ptr(self.offset(base, *off)?)?;
                    self.push_handle(h, stack)?;
                }
                Part::Quiet(..) => {}
                Part::Vec(off, elem, size) => {
                    let v = self.offset(base, *off)?;
                    let buf = self.load_ptr(v)?;
                    let n = self.load_i64(self.offset(v, 8)?)?;
                    let one = std::slice::from_ref(&**elem);
                    if defers(one) {
                        let cap = self.load_i64(self.offset(v, 16)?)?;
                        let has = self
                            .builder
                            .build_int_compare(IntPredicate::NE, cap, self.i64(0), "")
                            .map_err(|e| e.to_string())?;
                        self.if_then(has, |cx| cx.push_entry(TASK_FREE_BUF, buf, stack))?;
                    }
                    if !holds_handle(one) && !defers(one) {
                        continue;
                    }
                    let size = *size;
                    let elem = (**elem).clone();
                    self.count_loop(n, |cx, i| {
                        let back = cx
                            .builder
                            .build_int_sub(n, cx.i64(1), "")
                            .map_err(|e| e.to_string())?;
                        let j = cx
                            .builder
                            .build_int_sub(back, i, "")
                            .map_err(|e| e.to_string())?;
                        let at = cx
                            .builder
                            .build_int_mul(j, cx.i64(size), "")
                            .map_err(|e| e.to_string())?;
                        // SAFETY: element `j < n` of a buffer of `n` elements.
                        let q = unsafe {
                            cx.builder
                                .build_in_bounds_gep(cx.llcx.i8_type(), buf, &[at], "")
                                .map_err(|e| e.to_string())?
                        };
                        cx.push_parts(q, std::slice::from_ref(&elem), stack, tasks)
                    })?;
                }
                Part::Map(off, t, elem) => {
                    let h = self.load_ptr(self.offset(base, *off)?)?;
                    let t = *t;
                    let elem = (**elem).clone();
                    let live = self
                        .builder
                        .build_is_not_null(h, "")
                        .map_err(|e| e.to_string())?;
                    self.if_then(live, |cx| {
                        let one = std::slice::from_ref(&elem);
                        if defers(one) {
                            cx.push_entry(TASK_FREE_MAP, h, stack)?;
                        }
                        let voff = cx.val_off(t)?;
                        let n = cx.table_len(h)?;
                        cx.count_loop(n, |cx, i| {
                            let back = cx
                                .builder
                                .build_int_sub(n, cx.i64(1), "")
                                .map_err(|e| e.to_string())?;
                            let j = cx
                                .builder
                                .build_int_sub(back, i, "")
                                .map_err(|e| e.to_string())?;
                            let at = cx.walk_at(h, j, t)?;
                            let q = cx.offset(at, voff)?;
                            cx.push_parts(q, std::slice::from_ref(&elem), stack, tasks)
                        })
                    })?;
                }
                Part::Struct(off, sub) => {
                    let q = self.offset(base, *off)?;
                    self.push_parts(q, sub, stack, tasks)?;
                }
                Part::Owned(off, ty, a, sub) => {
                    let q = self.offset(base, *off)?;
                    let k = match tasks.list.iter().position(|(t, _, _)| t == ty) {
                        Some(k) => k,
                        None => {
                            tasks.list.push((*ty, Some(*a), sub.clone()));
                            tasks.list.len() - 1
                        }
                    };
                    self.push_entry(TASK_RUN + k as u64, q, stack)?;
                }
                Part::Typed(off, ty) => {
                    let q = self.offset(base, *off)?;
                    let k = match tasks.list.iter().position(|(t, _, _)| t == ty) {
                        Some(k) => k,
                        None => {
                            let (a, sub) = self.task_plan(*ty, tasks.owner)?;
                            tasks.list.push((*ty, a, sub));
                            tasks.list.len() - 1
                        }
                    };
                    self.push_entry(TASK_RUN + k as u64, q, stack)?;
                }
                Part::Enum(off, ty, vs) => {
                    let q = self.offset(base, *off)?;
                    self.each_variant_part(q, *ty, vs, |cx, ps| {
                        cx.push_parts(q, ps, stack, tasks)
                    })?;
                }
                Part::Deque(off, elem, size) => {
                    let v = self.offset(base, *off)?;
                    let buf = self.load_ptr(v)?;
                    let head = self.load_i64(self.offset(v, 8)?)?;
                    let n = self.load_i64(self.offset(v, 16)?)?;
                    let cap = self.load_i64(self.offset(v, 24)?)?;
                    let one = std::slice::from_ref(&**elem);
                    if defers(one) {
                        let has = self
                            .builder
                            .build_int_compare(IntPredicate::NE, cap, self.i64(0), "")
                            .map_err(|e| e.to_string())?;
                        self.if_then(has, |cx| cx.push_entry(TASK_FREE_BUF, buf, stack))?;
                    }
                    if !holds_handle(one) && !defers(one) {
                        continue;
                    }
                    let size = *size;
                    let elem = (**elem).clone();
                    self.count_loop(n, |cx, i| {
                        let back = cx
                            .builder
                            .build_int_sub(n, cx.i64(1), "")
                            .map_err(|e| e.to_string())?;
                        let j = cx
                            .builder
                            .build_int_sub(back, i, "")
                            .map_err(|e| e.to_string())?;
                        let q = cx.ring_slot(buf, head, cap, j, size)?;
                        cx.push_parts(q, std::slice::from_ref(&elem), stack, tasks)
                    })?;
                }
                Part::Boxed(off, inner) => {
                    let b = self.load_ptr(self.offset(base, *off)?)?;
                    let inner = (**inner).clone();
                    let live = self
                        .builder
                        .build_is_not_null(b, "")
                        .map_err(|e| e.to_string())?;
                    self.if_then(live, |cx| {
                        let one = std::slice::from_ref(&inner);
                        if defers(one) {
                            cx.push_entry(TASK_FREE_BUF, b, stack)?;
                        }
                        cx.push_parts(b, one, stack, tasks)
                    })?;
                }
                Part::Once(off, inner) => {
                    let h = self.load_ptr(self.offset(base, *off)?)?;
                    let inner = (**inner).clone();
                    self.if_once_set(h, |cx, v| {
                        cx.push_parts(v, std::slice::from_ref(&inner), stack, tasks)
                    })?;
                }
            }
        }
        Ok(())
    }

    /// Runs `body` with the value the `OnceLock` handle `h` holds, when `h`
    /// is not null and the cell is set.
    fn if_once_set(
        &mut self,
        h: PointerValue<'ctx>,
        body: impl FnOnce(&mut Self, PointerValue<'ctx>) -> R<()>,
    ) -> R<()> {
        let pt = self.ptr_ty();
        let get = self.extern_fn(ONCE_GET, pt.fn_type(&[pt.into()], false));
        let live = self
            .builder
            .build_is_not_null(h, "")
            .map_err(|e| e.to_string())?;
        self.if_then(live, |cx| {
            let v = cx
                .builder
                .build_call(get, &[h.into()], "held")
                .map_err(|e| e.to_string())?
                .try_as_basic_value()
                .basic()
                .ok_or("karac_runtime_once_get returns nothing")?
                .into_pointer_value();
            let set = cx
                .builder
                .build_is_not_null(v, "")
                .map_err(|e| e.to_string())?;
            cx.if_then(set, |cx| body(cx, v))
        })
    }

    /// The element at logical index `j` of a `VecDeque` ring: slot
    /// `(head + j) % cap` of `buf`, `size` bytes each.
    fn ring_slot(
        &mut self,
        buf: PointerValue<'ctx>,
        head: IntValue<'ctx>,
        cap: IntValue<'ctx>,
        j: IntValue<'ctx>,
        size: u64,
    ) -> R<PointerValue<'ctx>> {
        let b = &self.builder;
        let k = b.build_int_add(head, j, "").map_err(|e| e.to_string())?;
        let slot = b
            .build_int_unsigned_rem(k, cap, "")
            .map_err(|e| e.to_string())?;
        let at = b
            .build_int_mul(slot, self.i64(size), "")
            .map_err(|e| e.to_string())?;
        // SAFETY: a slot `< cap` of a ring of `cap` elements, reached only
        // for an index below its length (so `cap > 0`).
        unsafe {
            self.builder
                .build_in_bounds_gep(self.llcx.i8_type(), buf, &[at], "")
                .map_err(|e| e.to_string())
        }
    }

    /// Runs `f` on the parts of the active variant of the enum `ty` at
    /// `q`, when it is one of `vs`.
    fn each_variant_part(
        &mut self,
        q: PointerValue<'ctx>,
        ty: Ty,
        vs: &[(u32, Vec<Part>)],
        mut f: impl FnMut(&mut Self, &[Part]) -> R<()>,
    ) -> R<()> {
        if vs.is_empty() {
            return Ok(());
        }
        let tag = self.tag_at(q, ty)?;
        let it = tag.get_type();
        let fun = self.cur_fn()?;
        let join = self.llcx.append_basic_block(fun, "variant.done");
        let mut arms = Vec::new();
        for (v, _) in vs {
            arms.push((
                it.const_int(u64::from(*v), false),
                self.llcx.append_basic_block(fun, "variant.parts"),
            ));
        }
        self.builder
            .build_switch(tag, join, &arms)
            .map_err(|e| e.to_string())?;
        for ((_, ps), (_, bb)) in vs.iter().zip(arms) {
            self.builder.position_at_end(bb);
            f(self, ps)?;
            self.builder
                .build_unconditional_branch(join)
                .map_err(|e| e.to_string())?;
        }
        self.builder.position_at_end(join);
        Ok(())
    }

    /// Pushes the handle `h` on `stack` unless it is null (`None`).
    fn push_handle(&mut self, h: PointerValue<'ctx>, stack: PointerValue<'ctx>) -> R<()> {
        let some = self
            .builder
            .build_is_not_null(h, "")
            .map_err(|e| e.to_string())?;
        self.if_then(some, |cx| cx.push_entry(TASK_HANDLE, h, stack))
    }

    /// Pushes the entry (`kind`, `p`) on `stack`.
    fn push_entry(&mut self, kind: u64, p: PointerValue<'ctx>, stack: PointerValue<'ctx>) -> R<()> {
        let len = self.load_i64(self.offset(stack, 8)?)?;
        let cap = self.load_i64(self.offset(stack, 16)?)?;
        let full = self
            .builder
            .build_int_compare(IntPredicate::EQ, len, cap, "")
            .map_err(|e| e.to_string())?;
        self.if_then(full, |cx| {
            cx.rt(
                "vec_reserve",
                &[stack.into(), cx.i64(1).into(), cx.i64(16).into()],
            )
        })?;
        let buf = self.load_ptr(stack)?;
        let at = self
            .builder
            .build_int_mul(len, self.i64(16), "")
            .map_err(|e| e.to_string())?;
        // SAFETY: `len < cap` once reserved.
        let slot = unsafe {
            self.builder
                .build_in_bounds_gep(self.llcx.i8_type(), buf, &[at], "")
                .map_err(|e| e.to_string())?
        };
        self.store(slot, self.i64(kind).into())?;
        self.store(self.offset(slot, 8)?, p.into())?;
        let more = self
            .builder
            .build_int_add(len, self.i64(1), "")
            .map_err(|e| e.to_string())?;
        self.store(self.offset(stack, 8)?, more.into())
    }

    /// Drops what `parts` leave once their entries are pushed: the quiet
    /// fields, a map's keys, and the containers' own memory unless a task
    /// still needs it (an entry beneath that task frees it then).
    fn finish_parts(&mut self, base: PointerValue<'ctx>, parts: &[Part]) -> R<()> {
        for part in parts.iter().rev() {
            match part {
                Part::Handle(_) | Part::Owned(..) | Part::Typed(..) => {}
                Part::Quiet(off, ft) => {
                    let q = self.offset(base, *off)?;
                    self.call_glue(q, *ft)?;
                }
                Part::Vec(off, elem, size) => {
                    let v = self.offset(base, *off)?;
                    if !matches!(**elem, Part::Handle(_) | Part::Owned(..) | Part::Typed(..)) {
                        let buf = self.load_ptr(v)?;
                        let n = self.load_i64(self.offset(v, 8)?)?;
                        let size = *size;
                        let elem = (**elem).clone();
                        self.count_loop(n, |cx, i| {
                            let at = cx
                                .builder
                                .build_int_mul(i, cx.i64(size), "")
                                .map_err(|e| e.to_string())?;
                            // SAFETY: element `i < n` of a buffer of `n` elements.
                            let q = unsafe {
                                cx.builder
                                    .build_in_bounds_gep(cx.llcx.i8_type(), buf, &[at], "")
                                    .map_err(|e| e.to_string())?
                            };
                            cx.finish_parts(q, std::slice::from_ref(&elem))
                        })?;
                    }
                    if !defers(std::slice::from_ref(&**elem)) {
                        self.free_buffer(v)?;
                    }
                }
                Part::Map(off, t, elem) => {
                    let h = self.load_ptr(self.offset(base, *off)?)?;
                    let t = *t;
                    let elem = (**elem).clone();
                    let live = self
                        .builder
                        .build_is_not_null(h, "")
                        .map_err(|e| e.to_string())?;
                    self.if_then(live, |cx| {
                        // A set's keys are its part (B-2026-11-18-37).
                        let kd = t.val.is_some() && cx.tys.needs_drop(t.key);
                        let vd =
                            !matches!(elem, Part::Handle(_) | Part::Owned(..) | Part::Typed(..));
                        if kd || vd {
                            let voff = cx.val_off(t)?;
                            let n = cx.table_len(h)?;
                            cx.count_loop(n, |cx, i| {
                                let at = cx.walk_at(h, i, t)?;
                                if kd {
                                    cx.call_glue(at, t.key)?;
                                }
                                if vd {
                                    let q = cx.offset(at, voff)?;
                                    cx.finish_parts(q, std::slice::from_ref(&elem))?;
                                }
                                Ok(())
                            })?;
                        }
                        if defers(std::slice::from_ref(&elem)) {
                            return Ok(());
                        }
                        cx.rt("map_free", &[h.into()])
                    })?;
                }
                Part::Struct(off, sub) => {
                    let q = self.offset(base, *off)?;
                    self.finish_parts(q, sub)?;
                }
                Part::Enum(off, ty, vs) => {
                    let q = self.offset(base, *off)?;
                    self.each_variant_part(q, *ty, vs, |cx, ps| cx.finish_parts(q, ps))?;
                }
                Part::Deque(off, elem, size) => {
                    let v = self.offset(base, *off)?;
                    if !matches!(**elem, Part::Handle(_) | Part::Owned(..) | Part::Typed(..)) {
                        let buf = self.load_ptr(v)?;
                        let head = self.load_i64(self.offset(v, 8)?)?;
                        let n = self.load_i64(self.offset(v, 16)?)?;
                        let cap = self.load_i64(self.offset(v, 24)?)?;
                        let size = *size;
                        let elem = (**elem).clone();
                        self.count_loop(n, |cx, i| {
                            let q = cx.ring_slot(buf, head, cap, i, size)?;
                            cx.finish_parts(q, std::slice::from_ref(&elem))
                        })?;
                    }
                    if !defers(std::slice::from_ref(&**elem)) {
                        self.free_buffer_at(v, 24)?;
                    }
                }
                Part::Boxed(off, inner) => {
                    let b = self.load_ptr(self.offset(base, *off)?)?;
                    let inner = (**inner).clone();
                    let live = self
                        .builder
                        .build_is_not_null(b, "")
                        .map_err(|e| e.to_string())?;
                    self.if_then(live, |cx| {
                        let one = std::slice::from_ref(&inner);
                        cx.finish_parts(b, one)?;
                        if defers(one) {
                            return Ok(());
                        }
                        cx.free(b)
                    })?;
                }
                Part::Once(off, inner) => {
                    let h = self.load_ptr(self.offset(base, *off)?)?;
                    let inner = (**inner).clone();
                    self.if_once_set(h, |cx, v| cx.finish_parts(v, std::slice::from_ref(&inner)))?;
                    let live = self
                        .builder
                        .build_is_not_null(h, "")
                        .map_err(|e| e.to_string())?;
                    self.if_then(live, |cx| {
                        let pt = cx.ptr_ty();
                        let void = cx.llcx.void_type();
                        let free = cx.extern_fn(ONCE_FREE, void.fn_type(&[pt.into()], false));
                        cx.builder
                            .build_call(free, &[h.into()], "")
                            .map_err(|e| e.to_string())?;
                        Ok(())
                    })?;
                }
            }
        }
        Ok(())
    }

    /// Drops the quiet fields ([`Cx::own_handle_fields`]) of the body at
    /// `body`, last to first.
    fn drop_quiet(&mut self, body: PointerValue<'ctx>, quiet: &[(u64, Ty)]) -> R<()> {
        for &(off, ft) in quiet.iter().rev() {
            let q = self.offset(body, off)?;
            self.call_glue(q, ft)?;
        }
        Ok(())
    }

    /// Drops the `weak` handle of type `ty` at `p`.
    fn release_weak(&mut self, p: PointerValue<'ctx>, ty: Ty) -> R<()> {
        let atomic = self.atomic_counts(ty);
        let b = self.load_ptr(p)?;
        let empty = self
            .builder
            .build_is_null(b, "empty")
            .map_err(|e| e.to_string())?;
        let some = self
            .builder
            .build_not(empty, "")
            .map_err(|e| e.to_string())?;
        self.if_then(some, |cx| {
            // While a strong handle lives the weak count is at least the
            // one they hold together, so it reaches 0 only once the body
            // is dropped: no read of the strong count, which another
            // thread's last release could race.
            let wp = cx.weak_count_ptr(b, ty)?;
            let left = cx.add_count(wp, false, atomic)?;
            let dead = cx.is_zero(left)?;
            cx.if_then(dead, |cx| cx.free(b))
        })?;
        Ok(())
    }

    /// Frees the buffer of the `String` or `Vec` at `p` when it has one.
    /// Zeros the heap buffer of a `Secret[String]` or a `Secret[Vec[I]]`
    /// over an integer `I`, whole capacity, with a volatile `memset` that
    /// the free right after it cannot make dead (B-2026-11-16-192). Any
    /// other inner type is left alone: its `Zeroize` is not implemented.
    fn zeroize_secret(&mut self, p: PointerValue<'ctx>, ty: Ty) -> R<()> {
        let Some(inner) = self
            .tys
            .tcx()
            .adt_of(ty)
            .and_then(|(_, a)| a.first().copied())
        else {
            return Ok(());
        };
        let elem = match self.tys.kind(inner) {
            TyKind::Intrinsic(IntrinsicTy::String) => 1,
            TyKind::Intrinsic(IntrinsicTy::Vec(e)) => match self.tys.kind(e) {
                TyKind::Int(_) => self.layout(e)?.size,
                _ => return Ok(()),
            },
            _ => return Ok(()),
        };
        // The `Secret`'s one field sits at offset 0.
        let cap = self.load_i64(self.offset(p, 16)?)?;
        let has = self
            .builder
            .build_int_compare(IntPredicate::NE, cap, self.i64(0), "")
            .map_err(|e| e.to_string())?;
        self.if_then(has, |cx| {
            let buf = cx.load_ptr(p)?;
            let n = cx
                .builder
                .build_int_mul(cap, cx.i64(elem), "")
                .map_err(|e| e.to_string())?;
            let i = inkwell::intrinsics::Intrinsic::find("llvm.memset")
                .ok_or("no intrinsic llvm.memset")?;
            let f = i
                .get_declaration(&cx.module, &[cx.ptr_ty().into(), cx.llcx.i64_type().into()])
                .ok_or("llvm.memset has no declaration")?;
            let volatile = cx.llcx.bool_type().const_int(1, false);
            cx.builder
                .build_call(
                    f,
                    &[
                        buf.into(),
                        cx.llcx.i8_type().const_zero().into(),
                        n.into(),
                        volatile.into(),
                    ],
                    "",
                )
                .map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    fn free_buffer(&mut self, p: PointerValue<'ctx>) -> R<()> {
        self.free_buffer_at(p, 16)
    }

    /// Frees the buffer at offset 0 of `p` when the capacity at `cap_at`
    /// is not zero.
    fn free_buffer_at(&mut self, p: PointerValue<'ctx>, cap_at: u64) -> R<()> {
        let cap = self.load_i64(self.offset(p, cap_at)?)?;
        let has = self
            .builder
            .build_int_compare(IntPredicate::NE, cap, self.i64(0), "")
            .map_err(|e| e.to_string())?;
        self.if_then(has, |cx| {
            let buf = cx.load_ptr(p)?;
            cx.free(buf)
        })
    }

    /// Drops `n` elements of type `e` laid out from `base`, first to last.
    fn each_elem(&mut self, base: PointerValue<'ctx>, n: IntValue<'ctx>, e: Ty) -> R<()> {
        let size = self.layout(e)?.size;
        self.count_loop(n, |cx, i| {
            let at = cx
                .builder
                .build_int_mul(i, cx.i64(size), "")
                .map_err(|e| e.to_string())?;
            // SAFETY: element `i < n` of a buffer of `n` elements of `size` bytes.
            let q = unsafe {
                cx.builder
                    .build_in_bounds_gep(cx.llcx.i8_type(), base, &[at], "")
                    .map_err(|e| e.to_string())?
            };
            cx.call_glue(q, e)
        })
    }

    /// `for i in 0..n { body(i) }`, leaving the builder after it.
    pub(super) fn count_loop(
        &mut self,
        n: IntValue<'ctx>,
        body: impl FnOnce(&mut Self, IntValue<'ctx>) -> R<()>,
    ) -> R<()> {
        let f = self.cur_fn()?;
        let pre = self.builder.get_insert_block().ok_or("no insert block")?;
        let head = self.llcx.append_basic_block(f, "elem");
        let each = self.llcx.append_basic_block(f, "elem.drop");
        let done = self.llcx.append_basic_block(f, "elems.dropped");
        self.builder
            .build_unconditional_branch(head)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(head);
        let i = self
            .builder
            .build_phi(self.llcx.i64_type(), "i")
            .map_err(|e| e.to_string())?;
        i.add_incoming(&[(&self.i64(0), pre)]);
        let iv = i.as_basic_value().into_int_value();
        let more = self
            .builder
            .build_int_compare(IntPredicate::ULT, iv, n, "")
            .map_err(|e| e.to_string())?;
        self.builder
            .build_conditional_branch(more, each, done)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(each);
        body(self, iv)?;
        let next = self
            .builder
            .build_int_add(iv, self.i64(1), "")
            .map_err(|e| e.to_string())?;
        let end = self.builder.get_insert_block().ok_or("no insert block")?;
        i.add_incoming(&[(&next, end)]);
        self.builder
            .build_unconditional_branch(head)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(done);
        Ok(())
    }

    // ── helpers ─────────────────────────────────────────────────────

    pub(super) fn field_offset(&self, ty: Ty, v: Option<u32>, f: u32) -> R<u64> {
        layout::field_offset(self.tys, ty, v, f)
            .ok_or_else(|| format!("`{}` has no field {f}", self.tys.display(ty)))
    }

    /// The address of field `f` of the value of type `ty` (seen as `v`)
    /// at `p`: through its box when the field is boxed
    /// ([`layout::boxed_field`]). For reading a live value only.
    pub(super) fn field_ptr(
        &mut self,
        p: PointerValue<'ctx>,
        ty: Ty,
        v: Option<u32>,
        f: u32,
    ) -> R<PointerValue<'ctx>> {
        let q = self.offset(p, self.field_offset(ty, v, f)?)?;
        if layout::boxed_field(self.tys, ty, v, f) {
            self.load_ptr(q)
        } else {
            Ok(q)
        }
    }

    /// A fresh box for a value of `fty`, its pointer stored at `slot`.
    pub(super) fn new_box(&mut self, slot: PointerValue<'ctx>, fty: Ty) -> R<PointerValue<'ctx>> {
        let n = self.layout(fty)?.size.max(1);
        // A recursive coroutine's callee frame is started field by field,
        // so the box starts zeroed: state 0, and its own callee box empty.
        let frame = matches!(self.tys.kind(fty), TyKind::Adt(a)
            if crate::mir::coroutine::is_frame(&self.tys.adt(a).name));
        let b = if frame {
            let calloc = self.libc_fn("calloc");
            self.builder
                .build_call(calloc, &[self.i64(1).into(), self.i64(n).into()], "box")
        } else {
            let malloc = self.libc_fn("malloc");
            self.builder
                .build_call(malloc, &[self.i64(n).into()], "box")
        };
        let b = b
            .map_err(|e| e.to_string())?
            .try_as_basic_value()
            .basic()
            .ok_or("malloc returns nothing")?
            .into_pointer_value();
        self.store(slot, b.into())?;
        Ok(b)
    }

    /// The box at `slot` for a value of `fty`, made now if the slot is
    /// empty (the field was moved out or dropped, and is being written).
    pub(super) fn box_at(&mut self, slot: PointerValue<'ctx>, fty: Ty) -> R<PointerValue<'ctx>> {
        let b = self.load_ptr(slot)?;
        let empty = self
            .builder
            .build_is_null(b, "")
            .map_err(|e| e.to_string())?;
        self.if_then(empty, |cx| cx.new_box(slot, fty).map(|_| ()))?;
        self.load_ptr(slot)
    }

    /// Frees the box at `slot` and empties the slot: its value was moved
    /// out or dropped.
    pub(super) fn free_box(&mut self, slot: PointerValue<'ctx>) -> R<()> {
        let b = self.load_ptr(slot)?;
        self.free(b)?;
        self.store(slot, self.ptr_ty().const_null().into())
    }

    pub(super) fn cur_fn(&self) -> R<FunctionValue<'ctx>> {
        self.builder
            .get_insert_block()
            .and_then(|b| b.get_parent())
            .ok_or_else(|| "the builder is not in a function".to_string())
    }

    /// An 8-aligned stack slot of `size` bytes in the current function's
    /// entry block, so a loop does not grow the stack. A slot that holds a
    /// value of a MIR type is [`Cx::temp`], aligned as its layout says.
    pub(super) fn entry_slot(&self, size: u32, name: &str) -> R<PointerValue<'ctx>> {
        self.entry_slot_aligned(size, 8, name)
    }

    /// A stack slot of `size` bytes aligned to `align` (at least 8) in the
    /// current function's entry block. A slot whose address reaches a
    /// function as a `ref T` must be aligned as `T`'s layout says: the
    /// parameter promises that alignment (`align` and the entry block's
    /// assume bundles), and once the callee is inlined LLVM copies an
    /// `i128`-holding value with 16-byte vector moves that fault at 8 mod
    /// 16 (B-2026-12-04-55).
    pub(super) fn entry_slot_aligned(
        &self,
        size: u32,
        align: u64,
        name: &str,
    ) -> R<PointerValue<'ctx>> {
        let f = self.cur_fn()?;
        let entry = f.get_first_basic_block().ok_or("no entry block")?;
        let b = self.llcx.create_builder();
        match entry.get_first_instruction() {
            Some(i) => b.position_before(&i),
            None => b.position_at_end(entry),
        }
        let a = b
            .build_alloca(self.llcx.i8_type().array_type(size), name)
            .map_err(|e| e.to_string())?;
        a.as_instruction()
            .ok_or("an alloca is not an instruction")?
            .set_alignment(align.max(8) as u32)
            .map_err(|e| e.to_string())?;
        Ok(a)
    }

    pub(super) fn load_ptr(&self, p: PointerValue<'ctx>) -> R<PointerValue<'ctx>> {
        Ok(self
            .builder
            .build_load(self.ptr_ty(), p, "")
            .map_err(|e| e.to_string())?
            .into_pointer_value())
    }

    pub(super) fn load_i64(&self, p: PointerValue<'ctx>) -> R<IntValue<'ctx>> {
        Ok(self
            .builder
            .build_load(self.llcx.i64_type(), p, "")
            .map_err(|e| e.to_string())?
            .into_int_value())
    }

    /// A sequence's length, loaded from its header word at `p`: at most
    /// `isize::MAX`, which the load says (`!range`), so a loop bounded by
    /// it can drop the checks its indexes need below it (B-2026-10-31-38)
    /// and a cursor below it steps without overflowing.
    /// `KARAC_MIR_LEN_RANGE=0` loads it bare.
    pub(super) fn load_len(&self, p: PointerValue<'ctx>) -> R<IntValue<'ctx>> {
        self.load_len_bounded(p, i64::MAX as u64)
    }

    /// A vector of non-zero-sized elements occupies at least
    /// `len * size_of(element)` bytes of one buffer, so a wider element
    /// also bounds its count. Even an externally allocated valid buffer
    /// fits in a signed pointer offset. Keep the existing bound for
    /// zero-sized and byte-sized elements (B-2026-12-04-26).
    /// The per-body profitability gate preserves the element-independent
    /// range for ordinary code. `KARAC_MIR_SIZED_VEC_LEN=0` disables it;
    /// `=1` forces it for controlled comparisons.
    pub(super) fn load_vec_len(&self, p: PointerValue<'ctx>, el: Ty) -> R<IntValue<'ctx>> {
        if !len_range_flag() || !self.sized_vec_len {
            return self.load_len(p);
        }
        let size = self.layout(el)?.size;
        let end = if size > 1 {
            i64::MAX as u64 / size + 1
        } else {
            i64::MAX as u64
        };
        self.load_len_bounded(p, end)
    }

    fn load_len_bounded(&self, p: PointerValue<'ctx>, end: u64) -> R<IntValue<'ctx>> {
        let n = self.load_i64(p)?;
        if !len_range_flag() {
            return Ok(n);
        }
        if let Some(load) = n.as_instruction_value() {
            let i64t = self.llcx.i64_type();
            let range = self
                .llcx
                .metadata_node(&[i64t.const_zero().into(), i64t.const_int(end, false).into()]);
            let _ = load.set_metadata(range, self.llcx.get_kind_id("range"));
        }
        Ok(n)
    }

    pub(super) fn is_zero(&self, v: IntValue<'ctx>) -> R<IntValue<'ctx>> {
        self.builder
            .build_int_compare(IntPredicate::EQ, v, v.get_type().const_zero(), "")
            .map_err(|e| e.to_string())
    }

    pub(super) fn free(&self, p: PointerValue<'ctx>) -> R<()> {
        let free = self.libc_fn("free");
        self.builder
            .build_call(free, &[p.into()], "")
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// `if cond { then }`, leaving the builder after it.
    pub(super) fn if_then(
        &mut self,
        cond: IntValue<'ctx>,
        then: impl FnOnce(&mut Self) -> R<()>,
    ) -> R<()> {
        let f = self.cur_fn()?;
        let yes = self.llcx.append_basic_block(f, "then");
        let done = self.llcx.append_basic_block(f, "endif");
        self.builder
            .build_conditional_branch(cond, yes, done)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(yes);
        then(self)?;
        self.builder
            .build_unconditional_branch(done)
            .map_err(|e| e.to_string())?;
        self.builder.position_at_end(done);
        Ok(())
    }
}

/// Whether sequence lengths load with their `!range` (`load_len`);
/// `KARAC_MIR_LEN_RANGE=0` turns it off.
fn len_range_flag() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| std::env::var("KARAC_MIR_LEN_RANGE").as_deref() != Ok("0"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::lower::{build_source, Lowered};
    use inkwell::context::Context;
    use inkwell::execution_engine::ExecutionEngine;
    use inkwell::targets::{InitializationConfig, Target};
    use inkwell::OptimizationLevel;
    use std::cell::RefCell;
    use std::ffi::c_void;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Ev {
        Free(usize),
        Drop(i64),
        /// A library cell's runtime free, and its handle.
        Cell(&'static str, usize),
    }

    thread_local! {
        static LOG: RefCell<Vec<Ev>> = const { RefCell::new(Vec::new()) };
        /// The first four bytes of each buffer as it was freed.
        static FREED: RefCell<Vec<[u8; 4]>> = const { RefCell::new(Vec::new()) };
    }

    extern "C" fn logged_free(p: *mut c_void) {
        LOG.with(|l| l.borrow_mut().push(Ev::Free(p as usize)));
        // SAFETY: every buffer a test frees came from `calloc`, whose
        // smallest chunk holds more than four bytes.
        let head = unsafe { (p as *const [u8; 4]).read_unaligned() };
        FREED.with(|f| f.borrow_mut().push(head));
        // SAFETY: `p` came from `malloc` in the test that built the value.
        unsafe { libc::free(p) }
    }

    extern "C" fn logged_drop(id: i64) {
        LOG.with(|l| l.borrow_mut().push(Ev::Drop(id)));
    }

    extern "C" fn closed(h: usize) {
        LOG.with(|l| l.borrow_mut().push(Ev::Cell("close", h)));
    }

    extern "C" fn once_free(h: usize) {
        LOG.with(|l| l.borrow_mut().push(Ev::Cell("once_free", h)));
    }

    /// A `OnceLock` stand-in whose handle is the address of its held value,
    /// or of a zero word while unset.
    extern "C" fn once_get(h: *mut u64) -> *mut u64 {
        // SAFETY: the test's handle points at a readable word.
        if unsafe { *h } == 0 {
            std::ptr::null_mut()
        } else {
            h
        }
    }

    /// The real runtime table: keys hashed and compared by their first word.
    extern "C" fn env_drop(env: *mut u8) {
        // SAFETY: the test's env block holds an id at offset 0.
        let id = unsafe { (env as *mut i64).read() };
        LOG.with(|l| l.borrow_mut().push(Ev::Drop(id)));
    }

    const SRC: &str = "
struct R { id: i64 }
impl Drop for R { fn drop(mut ref self) { println(f\"{self.id}\") } }
enum E { A(String), B(i64), C(R, String) }
shared struct Node { name: String, mut next: Option[Node], mut parent: weak Node }
fn main() {
    let a: (String, Vec[String]) = (String.from(\"x\"), Vec.new());
    let r: Vec[R] = Vec.new();
    let e: E = E.B(1);
    let n: Node = Node { name: String.from(\"n\"), next: None, parent: None };
    let arr: Array[String, 2] = [String.from(\"a\"), String.from(\"b\")];
    cells(OnceLock.new(), None, Atomic.new(0), VecDeque.new(), Map.new(), Set.new());
}
fn cells(o: own OnceLock[R], f: own Option[File], x: own Atomic[i64], q: own VecDeque[R], m: own Map[String, R], s: own Set[String]) {}
";

    /// The type displayed as `name` among the program's locals.
    fn ty_named(l: &Lowered, name: &str) -> Ty {
        l.program
            .bodies
            .values()
            .flat_map(|b| b.locals.iter())
            .map(|d| d.ty)
            .find(|&t| l.tys.display(t) == name)
            .unwrap_or_else(|| panic!("no local of type {name}"))
    }

    /// Builds the glue of each of `tys` under MCJIT, with `free` and the
    /// `R.drop` body logged; returns the engine and each glue's address.
    fn jit<'c>(c: &'c Context, l: &Lowered, tys: &[Ty]) -> (ExecutionEngine<'c>, Vec<usize>) {
        Target::initialize_native(&InitializationConfig::default()).unwrap();
        let mut cx = Cx::new(c, "glue", &l.program, &l.tys);
        cx.declare_bodies().unwrap();
        // `R.drop`, by hand (its body is `body.rs`'s): log the id.
        let (_, name) = l.program.drop_impls.iter().next().unwrap();
        let drop_r = cx.function(name).unwrap();
        let i64t = c.i64_type();
        let log = cx.module.add_function(
            "log_drop",
            c.void_type().fn_type(&[i64t.into()], false),
            Some(Linkage::External),
        );
        cx.builder
            .position_at_end(c.append_basic_block(drop_r, "entry"));
        let slot = drop_r.get_nth_param(1).unwrap().into_pointer_value();
        let this = cx.load_ptr(slot).unwrap();
        let id = cx.load_i64(this).unwrap();
        cx.builder.build_call(log, &[id.into()], "").unwrap();
        cx.builder.build_return(None).unwrap();
        // Every other body stays a declaration; give each an empty body
        // so the module verifies.
        for f in cx.fns.values() {
            if f.count_basic_blocks() == 0 {
                cx.builder
                    .position_at_end(c.append_basic_block(*f, "entry"));
                cx.builder.build_unreachable().unwrap();
            }
        }
        let glue: Vec<_> = tys.iter().map(|&t| cx.glue_fn(t)).collect();
        cx.finish_glue().unwrap();
        cx.module.verify().unwrap();
        let free = cx.libc_fn("free");
        let names: Vec<String> = glue
            .iter()
            .map(|f| f.get_name().to_str().unwrap().to_string())
            .collect();
        let engine = cx
            .module
            .create_jit_execution_engine(OptimizationLevel::None)
            .unwrap();
        engine.add_global_mapping(&free, logged_free as *const () as usize);
        engine.add_global_mapping(&log, logged_drop as *const () as usize);
        use karac_runtime::mir_map as rt;
        let stubs: [(&str, usize); 9] = [
            (
                "karac_mir_map_len",
                rt::karac_mir_map_len as *const () as usize,
            ),
            (
                "karac_mir_map_at",
                rt::karac_mir_map_at as *const () as usize,
            ),
            (
                "karac_mir_map_walk_entry",
                rt::karac_mir_map_walk_entry as *const () as usize,
            ),
            (
                "karac_mir_map_walk_perm",
                rt::karac_mir_map_walk_perm as *const () as usize,
            ),
            (
                "karac_mir_map_free",
                rt::karac_mir_map_free as *const () as usize,
            ),
            (ONCE_GET, once_get as *const () as usize),
            (ONCE_FREE, once_free as *const () as usize),
            ("karac_runtime_file_close", closed as *const () as usize),
            ("karac_mir_chan_drop_sender", closed as *const () as usize),
        ];
        for (n, a) in stubs {
            if let Some(f) = cx.module.get_function(n) {
                engine.add_global_mapping(&f, a);
            }
        }
        let addrs = names
            .iter()
            .map(|n| engine.get_function_address(n).unwrap())
            .collect();
        (engine, addrs)
    }

    fn run(glue: usize, p: *mut u8) -> Vec<Ev> {
        LOG.with(|l| l.borrow_mut().clear());
        // SAFETY: `glue` is a `void(ptr)` drop glue and `p` holds a value
        // of its type.
        let f: extern "C" fn(*mut u8) = unsafe { std::mem::transmute(glue) };
        f(p);
        LOG.with(|l| l.borrow().clone())
    }

    fn alloc(n: usize) -> *mut u8 {
        // SAFETY: plain allocation; freed by the glue under test.
        unsafe { libc::calloc(1, n.max(1)) as *mut u8 }
    }

    fn put(p: *mut u8, off: u64, v: u64) {
        // SAFETY: `off` is within the value, from its layout.
        unsafe { (p.add(off as usize) as *mut u64).write_unaligned(v) }
    }

    fn put_u8(p: *mut u8, off: u64, v: u8) {
        // SAFETY: as `put`.
        unsafe { *p.add(off as usize) = v }
    }

    /// A `String` with a heap buffer, written at `p`; the buffer.
    fn string_at(p: *mut u8) -> usize {
        let buf = alloc(4);
        put(p, 0, buf as u64);
        put(p, 8, 1);
        put(p, 16, 4);
        buf as usize
    }

    fn off(l: &Lowered, t: Ty, v: Option<u32>, f: u32) -> u64 {
        layout::field_offset(&l.tys, t, v, f).unwrap()
    }

    fn variant(l: &Lowered, t: Ty, name: &str) -> u32 {
        let (adt, _) = l.tys.tcx().adt_of(t).unwrap();
        adt.variants.iter().position(|v| v.name == name).unwrap() as u32
    }

    /// Parts drop last to first, a `Vec`'s elements first to last before
    /// its buffer, an array's first to last, and a `Drop` body runs on
    /// each element it is declared for.
    #[test]
    fn mir_llvm_glue_drops_parts_in_order() {
        let l = build_source(SRC).unwrap();
        let tup = ty_named(&l, "(String, Vec[String])");
        let vr = ty_named(&l, "Vec[R]");
        let arr = ty_named(&l, "Array[String, 2]");
        let c = Context::create();
        let (_e, g) = jit(&c, &l, &[tup, vr, arr]);

        // (String, Vec[String]): the Vec (its elements, then its buffer),
        // then the String.
        let t = alloc(48);
        let s = string_at(t);
        let v = unsafe { t.add(off(&l, tup, None, 1) as usize) };
        let buf = alloc(48);
        let (a, b) = (string_at(buf), string_at(unsafe { buf.add(24) }));
        put(v, 0, buf as u64);
        put(v, 8, 2);
        put(v, 16, 2);
        assert_eq!(
            run(g[0], t),
            vec![
                Ev::Free(a),
                Ev::Free(b),
                Ev::Free(buf as usize),
                Ev::Free(s)
            ]
        );

        // Vec[R]: each R's Drop body, first to last, then the buffer.
        let v = alloc(24);
        let buf = alloc(24);
        for i in 0..3u64 {
            put(buf, i * 8, i + 1);
        }
        put(v, 0, buf as u64);
        put(v, 8, 3);
        put(v, 16, 3);
        assert_eq!(
            run(g[1], v),
            vec![
                Ev::Drop(1),
                Ev::Drop(2),
                Ev::Drop(3),
                Ev::Free(buf as usize)
            ]
        );

        // Array[String, 2]: first to last.
        let p = alloc(48);
        let (a, b) = (string_at(p), string_at(unsafe { p.add(24) }));
        assert_eq!(run(g[2], p), vec![Ev::Free(a), Ev::Free(b)]);
        // SAFETY: the glue dropped the contents, not the memory.
        unsafe { libc::free(t as *mut c_void) };
        unsafe { libc::free(v as *mut c_void) };
        unsafe { libc::free(p as *mut c_void) };
    }

    /// An enum drops its active variant's fields, last to first; a
    /// fieldless or `Copy` variant owns nothing.
    #[test]
    fn mir_llvm_glue_drops_the_active_variant() {
        let l = build_source(SRC).unwrap();
        let e = ty_named(&l, "E");
        let c = Context::create();
        let (_e, g) = jit(&c, &l, &[e]);
        let size = layout::layout(&l.tys, e).unwrap().size as usize;

        let p = alloc(size);
        let cv = variant(&l, e, "C");
        put_u8(p, 0, cv as u8);
        put(p, off(&l, e, Some(cv), 0), 7);
        let s = string_at(unsafe { p.add(off(&l, e, Some(cv), 1) as usize) });
        assert_eq!(run(g[0], p), vec![Ev::Free(s), Ev::Drop(7)]);

        let av = variant(&l, e, "A");
        put_u8(p, 0, av as u8);
        let s = string_at(unsafe { p.add(off(&l, e, Some(av), 0) as usize) });
        assert_eq!(run(g[0], p), vec![Ev::Free(s)]);

        put_u8(p, 0, variant(&l, e, "B") as u8);
        assert_eq!(run(g[0], p), vec![]);
        unsafe { libc::free(p as *mut c_void) };
    }

    /// A `shared` handle frees its body and box at the last strong handle,
    /// and a box a weak handle still holds is freed by the last weak one.
    #[test]
    fn mir_llvm_glue_releases_shared_and_weak() {
        let l = build_source(SRC).unwrap();
        let node = ty_named(&l, "shared Node");
        let weak = l.tys.field_ty(node, None, 2).unwrap();
        let c = Context::create();
        let (_e, g) = jit(&c, &l, &[node, weak]);
        // `Node` names itself in a `weak` field: its box has both counts.
        let body = layout::shared_body_offset(&l.tys, node, layout::SHARED_COUNTS).unwrap();
        let size = layout::body_layout(&l.tys, node).unwrap().size;
        let next_ty = l.tys.field_ty(node, None, 1).unwrap();
        // `Option[Node]` is a bare pointer: `None` is null.
        assert!(layout::null_niche(&l.tys, next_ty).is_some());

        // `weak` counts the weak handles; the strong ones hold one more
        // weak count together.
        let new_box = |strong: u64, weak: u64| {
            let b = alloc((body + size) as usize);
            put(b, 0, strong);
            put(b, 8, weak + 1);
            let name = string_at(unsafe { b.add((body + off(&l, node, None, 0)) as usize) });
            put(b, body + off(&l, node, None, 1), 0);
            (b, name)
        };
        let handle = alloc(8);

        // Two strong handles: the first release frees nothing.
        let (b, name) = new_box(2, 0);
        put(handle, 0, b as u64);
        assert_eq!(run(g[0], handle), vec![]);
        assert_eq!(
            run(g[0], handle),
            vec![Ev::Free(name), Ev::Free(b as usize)]
        );

        // A weak handle keeps the box past the last strong one.
        let (b, name) = new_box(1, 1);
        put(handle, 0, b as u64);
        assert_eq!(run(g[0], handle), vec![Ev::Free(name)]);
        assert_eq!(run(g[1], handle), vec![Ev::Free(b as usize)]);

        // A body whose weak field points at its own box: releasing that
        // handle during the drop must not free the box under it.
        let (b, name) = new_box(1, 1);
        put(b, body + off(&l, node, None, 2), b as u64);
        put(handle, 0, b as u64);
        assert_eq!(
            run(g[0], handle),
            vec![Ev::Free(name), Ev::Free(b as usize)]
        );

        // An empty weak handle is null and owns nothing.
        put(handle, 0, 0);
        assert_eq!(run(g[1], handle), vec![]);
        unsafe { libc::free(handle as *mut c_void) };
    }

    fn param_ty(l: &Lowered, body: &str, i: usize) -> Ty {
        let keys: Vec<_> = l
            .program
            .bodies
            .keys()
            .filter(|k| !k.contains('.'))
            .collect();
        l.program
            .bodies
            .get(body)
            .unwrap_or_else(|| panic!("no body {body} in {keys:?}"))
            .locals[i]
            .ty
    }

    /// A `VecDeque` drops its elements front to back, across the wrap,
    /// then its buffer; an empty one with no buffer owns nothing.
    #[test]
    fn mir_llvm_glue_drops_a_ring_front_to_back() {
        let l = build_source(SRC).unwrap();
        let q = param_ty(&l, "cells", 4);
        assert_eq!(l.tys.display(q), "VecDeque[R]");
        assert_eq!(layout::layout(&l.tys, q).unwrap().size, 32);
        let c = Context::create();
        let (_e, g) = jit(&c, &l, &[q]);

        // cap 4, head 3, len 3: slots 3, 0, 1.
        let p = alloc(32);
        let buf = alloc(32);
        for (slot, id) in [(3u64, 10u64), (0, 11), (1, 12), (2, 99)] {
            put(buf, slot * 8, id);
        }
        put(p, 0, buf as u64);
        put(p, 8, 3);
        put(p, 16, 3);
        put(p, 24, 4);
        assert_eq!(
            run(g[0], p),
            vec![
                Ev::Drop(10),
                Ev::Drop(11),
                Ev::Drop(12),
                Ev::Free(buf as usize)
            ]
        );

        // No wrap: head 1, len 2.
        let buf = alloc(32);
        for (slot, id) in [(1u64, 20u64), (2, 21)] {
            put(buf, slot * 8, id);
        }
        put(p, 0, buf as u64);
        put(p, 8, 1);
        put(p, 16, 2);
        assert_eq!(
            run(g[0], p),
            vec![Ev::Drop(20), Ev::Drop(21), Ev::Free(buf as usize)]
        );

        for i in 0..4 {
            put(p, i * 8, 0);
        }
        assert_eq!(run(g[0], p), vec![]);
        unsafe { libc::free(p as *mut c_void) };
    }

    /// A map drops each entry's key then its value, then the table; a set
    /// drops its keys; a null handle owns nothing. The table is the real
    /// runtime's, whose order is unspecified, so only the pairing is
    /// asserted.
    #[test]
    fn mir_llvm_glue_drops_map_and_set_entries() {
        use karac_runtime::mir_map as rt;
        let l = build_source(SRC).unwrap();
        let (m, st) = (param_ty(&l, "cells", 5), param_ty(&l, "cells", 6));
        assert_eq!(l.tys.display(m), "Map[String, R]");
        let c = Context::create();
        let (_e, g) = jit(&c, &l, &[m, st]);
        let h = alloc(8);
        let kv = alloc(32);

        // Map[String, R]: entries in insertion order, each key before its
        // value.
        put(h, 0, 0);
        let mut keys = Vec::new();
        for id in 1..=2u64 {
            keys.push(string_at(kv));
            put(kv, 24, id);
            // SAFETY: `h` holds a table handle; `kv` is one 32-byte entry.
            unsafe { rt::karac_mir_map_insert(h as *mut _, 32, kv, None, None) };
        }
        assert_eq!(
            run(g[0], h),
            vec![
                Ev::Free(keys[0]),
                Ev::Drop(1),
                Ev::Free(keys[1]),
                Ev::Drop(2)
            ]
        );

        // Set[String].
        put(h, 0, 0);
        let k = string_at(kv);
        // SAFETY: as above, with 24-byte entries.
        unsafe { rt::karac_mir_map_insert(h as *mut _, 24, kv, None, None) };
        assert_eq!(run(g[1], h), vec![Ev::Free(k)]);

        put(h, 0, 0);
        assert_eq!(run(g[0], h), vec![]);
        unsafe { libc::free(kv as *mut c_void) };
        unsafe { libc::free(h as *mut c_void) };
    }

    /// An erased function drops its captures through its `drop` and frees
    /// their block; no captures (a null env) owns nothing, and captures
    /// with no glue are only freed.
    #[test]
    fn mir_llvm_glue_drops_an_erased_fn() {
        let l = build_source(SRC).unwrap();
        let i64t = l.tys.int(crate::mir::ty::IntTy::I64);
        let f = l.tys.intern(TyKind::Fn {
            ref_captures: false,
            params: vec![i64t],
            ret: i64t,
            kind: crate::mir::ty::FnKind::Fn,
        });
        assert_eq!(layout::layout(&l.tys, f).unwrap().size, 24);
        let c = Context::create();
        let (_e, g) = jit(&c, &l, &[f]);

        let p = alloc(24);
        let env = alloc(8);
        put(env, 0, 5);
        put(p, 8, env as u64);
        put(p, 16, env_drop as *const () as u64);
        assert_eq!(run(g[0], p), vec![Ev::Drop(5), Ev::Free(env as usize)]);

        let env = alloc(8);
        put(p, 8, env as u64);
        put(p, 16, 0);
        assert_eq!(run(g[0], p), vec![Ev::Free(env as usize)]);

        put(p, 8, 0);
        assert_eq!(run(g[0], p), vec![]);
        unsafe { libc::free(p as *mut c_void) };
    }

    /// A library cell hands its handle to the runtime's free; a
    /// `OnceLock` drops its held value first, when it is set; a null handle
    /// and an `Atomic` own nothing.
    #[test]
    fn mir_llvm_glue_drops_library_cells_through_the_runtime() {
        let l = build_source(SRC).unwrap();
        let (o, fl, at) = (
            param_ty(&l, "cells", 1),
            l.tys.tcx().adt_of(param_ty(&l, "cells", 2)).unwrap().1[0],
            param_ty(&l, "cells", 3),
        );
        assert_eq!(l.tys.display(fl), "File");
        assert_eq!(layout::layout(&l.tys, fl).unwrap().size, 8);
        assert_eq!(layout::layout(&l.tys, at).unwrap().size, 8);
        let c = Context::create();
        let (_e, g) = jit(&c, &l, &[o, fl, at]);
        let (h, cell) = (alloc(8), alloc(8));
        put(h, 0, cell as u64);
        let c = cell as usize;

        // OnceLock[R], set to R { id: 7 }, then unset.
        put(cell, 0, 7);
        assert_eq!(run(g[0], h), vec![Ev::Drop(7), Ev::Cell("once_free", c)]);
        put(cell, 0, 0);
        assert_eq!(run(g[0], h), vec![Ev::Cell("once_free", c)]);
        assert_eq!(run(g[1], h), vec![Ev::Cell("close", c)]);
        assert_eq!(run(g[2], h), vec![]);
        put(h, 0, 0);
        assert_eq!(run(g[0], h), vec![]);
        assert_eq!(run(g[1], h), vec![]);
        unsafe { libc::free(cell as *mut c_void) };
        unsafe { libc::free(h as *mut c_void) };
    }

    /// A `Secret[String]` and a `Secret[Vec[i64]]` zero their buffers
    /// before freeing them; a plain `String` does not (B-2026-11-16-192).
    #[test]
    fn mir_llvm_glue_zeroizes_a_secret_buffer_before_free() {
        let src = "import std.secret.{Secret};
struct R { id: i64 }
impl Drop for R { fn drop(mut ref self) { println(f\"{self.id}\") } }
fn main() {
    let _r = R { id: 1 };
    secrets(Secret.new(String.new()), Secret.new(Vec.new()), String.new());
}
fn secrets(a: own Secret[String], b: own Secret[Vec[i64]], c: own String) {}
";
        let l = build_source(src).unwrap();
        let tys: Vec<Ty> = (1..4).map(|i| param_ty(&l, "secrets", i)).collect();
        let c = Context::create();
        let (_e, g) = jit(&c, &l, &tys);
        for (i, &glue) in g.iter().enumerate() {
            // Capacity 4: four bytes of a `String`, 32 of a `Vec[i64]`.
            let (p, buf) = (alloc(24), alloc(32));
            put(p, 0, buf as u64);
            put(p, 8, 1);
            put(p, 16, 4);
            for (k, b) in b"abcd".iter().enumerate() {
                put_u8(buf, k as u64, *b);
            }
            FREED.with(|f| f.borrow_mut().clear());
            assert_eq!(run(glue, p), vec![Ev::Free(buf as usize)]);
            let want: [u8; 4] = if i < 2 { [0; 4] } else { *b"abcd" };
            assert_eq!(FREED.with(|f| f.borrow().clone()), vec![want], "glue {i}");
            unsafe { libc::free(p as *mut c_void) };
        }
    }
}
