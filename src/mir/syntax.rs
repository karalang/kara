//! The MIR data types, as specified in `docs/spikes/mir-types.md` §2.

use crate::ids::{DefId, NodeId};
use crate::token::Span;

use super::ty::Ty;

macro_rules! index_type {
    ($(#[$m:meta])* $name:ident, $prefix:literal) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(pub u32);

        impl $name {
            pub fn index(self) -> usize {
                self.0 as usize
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, concat!($prefix, "{}"), self.0)
            }
        }
    };
}

index_type!(
    /// A local: `_0` is the return place, `_1..=arg_count` the parameters.
    Local,
    "_"
);
index_type!(
    /// A basic block; `bb0` is the entry.
    BasicBlock,
    "bb"
);
index_type!(FieldIdx, "");
index_type!(VariantIdx, "");
index_type!(
    /// A lexical scope, for names and debug info only.
    SourceScope,
    "scope"
);

impl Local {
    pub const RETURN_PLACE: Local = Local(0);
}

/// Identifies the monomorphic function instance a body implements.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InstanceId {
    pub def: DefId,
    pub args: Vec<Ty>,
    /// Display name, e.g. `eat` or `Vec[R].push`.
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MirPhase {
    Built,
    Checked,
    DropsElaborated,
    Optimized,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SourceInfo {
    pub span: Span,
    pub scope: SourceScope,
}

impl SourceInfo {
    pub fn dummy() -> Self {
        SourceInfo {
            span: Span {
                line: 0,
                column: 0,
                offset: 0,
                length: 0,
            },
            scope: SourceScope(0),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SourceScopeData {
    pub parent: Option<SourceScope>,
    pub span: Span,
}

/// What a [`ParRegion`] came from.
#[derive(Debug, Clone, PartialEq)]
pub enum ParKind {
    /// `par { a, b }` (one branch per expression) or the older
    /// `par { s1; s2; }` (one branch per statement).
    Block,
    /// `par for`, with its `limit` when it has one.
    For { limit: Option<Operand> },
}

/// The blocks of a `par` construct's branches, for the effect-conflict
/// check (C10). A `Block` region has one entry per branch; a `For` region
/// has one, the body of one iteration (the push onto the result `Vec` is
/// outside it). The blocks are those the builder opened while lowering the
/// branch, its exits included; drop elaboration adds blocks it does not
/// list.
#[derive(Debug, Clone, PartialEq)]
pub struct ParRegion {
    pub kind: ParKind,
    pub span: Span,
    pub branches: Vec<Vec<BasicBlock>>,
    /// A branch task's `mut` borrow of a whole binding (the local it is
    /// assigned to) that the task writes only at these places: the `par`
    /// check reads it as a read of the binding and a `mut` borrow of each
    /// (core semantics §11.2, B-2026-11-26-10). Empty when unknown, which
    /// is the whole `mut` borrow.
    pub narrowed: Vec<(Local, Vec<Place>)>,
}

/// A `providers { R => p } in { body }` block (core semantics §14.8): in
/// `blocks`, `resource` is bound to the provider held in `local`.
#[derive(Debug, Clone, PartialEq)]
pub struct ProvidedRegion {
    pub resource: String,
    pub local: Local,
    pub blocks: Vec<BasicBlock>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Body {
    pub instance: InstanceId,
    pub locals: Vec<LocalDecl>,
    pub arg_count: usize,
    pub blocks: Vec<BasicBlockData>,
    pub scopes: Vec<SourceScopeData>,
    pub phase: MirPhase,
    pub span: Span,
    /// The `par` regions, outer before inner (a region nested in another's
    /// branch comes after it).
    pub par_regions: Vec<ParRegion>,
    /// The loops and runs of statements that could run in parallel if
    /// nothing orders them, recorded only when the build asks (M4 item 14),
    /// in the shape of `par_regions`: a `For` per sequential `for`, its
    /// body one branch, and a `Block` per run of two or more statements,
    /// one branch each. The effect pass gives each a verdict
    /// (`effects::auto_par`).
    pub auto_par_candidates: Vec<ParRegion>,
    /// The `providers { .. } in { .. }` blocks, inner before outer. Only
    /// provider specialisation reads them, and it empties them.
    pub provided: Vec<ProvidedRegion>,
    /// The function declares `suspends`. With the calls to suspending
    /// callees, this decides which bodies the coroutine transform rewrites
    /// (`coroutine::coroutines`).
    pub suspends: bool,
    /// The drop flag elaboration made for each place it guards, so a pass
    /// after it can drop a maybe-initialized place the same way
    /// (`coroutine` does, in `drop_frame`). Empty before elaboration.
    pub drop_flags: Vec<(Place, Local)>,
    /// The locals holding a function value whose written type declares an
    /// effect clause (`run: Fn(i64) -> i64 with reads(Clock)`, core
    /// semantics §12), with the clause: each local a call's `func` operand
    /// names, and each annotated `let` binding. A call through a value with
    /// no entry has every effect, as one with no clause does: a clause the
    /// builder cannot carry (a keyed resource, a user-defined verb) leaves
    /// none (B-2026-10-27-2). Also the receiver of each call through a
    /// `dyn` value whose type writes a clause, narrowed to the method's own
    /// (design.md § `dyn Trait`). Also each parameter whose type spells its
    /// effect variable's set (`p: ref Pool[T, E, with writes(Db)]`): the
    /// function values it holds have that set.
    pub fn_value_effects: Vec<(Local, Vec<DeclaredEffect>)>,
    /// The body's declared clause names an effect variable (`fn emit(self,
    /// e: Event) with E`, design.md § Effect variables): a call through a
    /// function value it holds in a local (a handler read out of
    /// `self.handlers`) has the effects of the function values that can
    /// flow into that local, which callers resolve for the values they
    /// pass, rather than every effect.
    pub clause_names_var: bool,
    /// A closure body's captures, by environment field: the name the
    /// program wrote (`seen`, or `p.name` for a field captured apart), so
    /// a borrow error on `(*(*env).k)` names the captured variable
    /// (B-2026-11-19-137). Empty for any other body.
    pub capture_names: Vec<String>,
}

/// One effect of a function type's `with` clause, as written: the verb's
/// name (`reads`) and the resource's path joined by `.` (`Clock`, empty
/// for a verb written with none, such as `panics`). A resource is a class
/// here, never a value: a type names no value to key it by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredEffect {
    pub verb: String,
    pub resource: String,
}

impl Body {
    pub fn local(&self, l: Local) -> &LocalDecl {
        &self.locals[l.index()]
    }

    pub fn block(&self, b: BasicBlock) -> &BasicBlockData {
        &self.blocks[b.index()]
    }

    pub fn args(&self) -> impl Iterator<Item = Local> {
        (1..=self.arg_count as u32).map(Local)
    }

    pub fn return_ty(&self) -> Ty {
        self.locals[0].ty
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mutability {
    Not,
    Mut,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LocalDecl {
    pub ty: Ty,
    pub mutability: Mutability,
    pub kind: LocalKind,
    pub source_info: SourceInfo,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LocalKind {
    ReturnPlace,
    Arg {
        name: String,
        node: NodeId,
    },
    /// A `let` or pattern binding.
    User {
        name: String,
        node: NodeId,
    },
    Temp,
    /// A `bool` introduced by drop elaboration.
    DropFlag,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProjElem {
    /// A struct field or tuple element, with the field's type.
    Field(FieldIdx, Ty),
    /// View an enum place as one variant; precedes `Field`.
    Downcast(VariantIdx),
    Deref,
    /// An array or slice element at a runtime index (a `usize` local).
    Index(Local),
    /// An array element at a constant index.
    ConstIndex(u64),
    /// The elements `[from, from + len)` of an array, in place, as an
    /// `Array[T, len]`: the middle a `..mut ref rest` pattern borrows
    /// (B-2026-11-25-26). The builder only borrows it, as the last step of
    /// the borrowed place, so nothing moves out of or drops through it.
    Subarray {
        from: u64,
        len: u64,
    },
}

/// How two projection steps at the same depth of two places on one local
/// relate ([`step_overlap`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOverlap {
    /// They reach disjoint parts: the places do not overlap.
    Disjoint,
    /// They reach the same part, or might: compare the next steps.
    Continue,
    /// They overlap, and the steps after them count from different
    /// starts, so no later step can set them apart.
    Overlap,
}

/// Distinct fields, distinct variants and distinct constant indices are
/// disjoint; an element outside a sub-array, and two sub-arrays that share
/// no element, are too (B-2026-11-25-26). An element inside a sub-array, or
/// two sub-arrays that share elements from different starts, overlap
/// whatever follows, since a later index counts from each one's own start.
pub fn step_overlap(x: &ProjElem, y: &ProjElem) -> StepOverlap {
    let outside = |i: u64, from: u64, len: u64| i < from || i - from >= len;
    match (x, y) {
        (ProjElem::Field(f, _), ProjElem::Field(g, _)) if f != g => StepOverlap::Disjoint,
        (ProjElem::Downcast(v), ProjElem::Downcast(w)) if v != w => StepOverlap::Disjoint,
        (ProjElem::ConstIndex(i), ProjElem::ConstIndex(j)) if i != j => StepOverlap::Disjoint,
        (ProjElem::ConstIndex(i), ProjElem::Subarray { from, len })
        | (ProjElem::Subarray { from, len }, ProjElem::ConstIndex(i)) => {
            if outside(*i, *from, *len) {
                StepOverlap::Disjoint
            } else {
                StepOverlap::Overlap
            }
        }
        (ProjElem::Subarray { from: a, len: m }, ProjElem::Subarray { from: b, len: n }) => {
            if a == b {
                StepOverlap::Continue
            } else if a.saturating_add(*m) <= *b || b.saturating_add(*n) <= *a {
                StepOverlap::Disjoint
            } else {
                StepOverlap::Overlap
            }
        }
        (ProjElem::Subarray { .. }, _) | (_, ProjElem::Subarray { .. }) => StepOverlap::Overlap,
        _ => StepOverlap::Continue,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Place {
    pub local: Local,
    pub projection: Vec<ProjElem>,
}

impl Place {
    pub fn local(l: Local) -> Place {
        Place {
            local: l,
            projection: Vec::new(),
        }
    }

    pub fn project(&self, e: ProjElem) -> Place {
        let mut p = self.clone();
        p.projection.push(e);
        p
    }

    pub fn field(&self, f: u32, ty: Ty) -> Place {
        self.project(ProjElem::Field(FieldIdx(f), ty))
    }

    /// Does any projection forbid moving out (core semantics §3.7)?
    /// Whether a move out of `self` is refused: it reaches its value through
    /// a reference or a runtime index (core semantics §3.7). An element at a
    /// constant index of an owned array is not refused: destructuring an
    /// owned `Array[T, N]` moves elements out as a tuple pattern moves
    /// fields (design.md § Slice and array patterns, B-2026-11-17-30), and
    /// drop elaboration drops the rest one by one.
    pub fn is_move_forbidden(&self) -> bool {
        self.projection
            .iter()
            .any(|e| matches!(e, ProjElem::Deref | ProjElem::Index(_)))
    }

    /// Is `self` a prefix of `other` (equal counts)?
    pub fn is_prefix_of(&self, other: &Place) -> bool {
        self.local == other.local
            && self.projection.len() <= other.projection.len()
            && other.projection[..self.projection.len()] == self.projection[..]
    }
}

impl From<Local> for Place {
    fn from(l: Local) -> Place {
        Place::local(l)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Operand {
    /// The type is `Copy`; the source stays initialized.
    Copy(Place),
    /// The source becomes uninitialized.
    Move(Place),
    Const(Const),
}

impl Operand {
    pub fn place(&self) -> Option<&Place> {
        match self {
            Operand::Copy(p) | Operand::Move(p) => Some(p),
            Operand::Const(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Const {
    pub ty: Ty,
    pub kind: ConstKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConstKind {
    /// Integers, `bool` (0/1) and `char` (scalar value); width from `ty`.
    Scalar(u128),
    Float(u64),
    Str(String),
    Unit,
    /// A function item: the callee of a direct `Call`.
    FnDef(InstanceId),
    ZeroSized,
    /// A borrow of the static at this index in the program's statics:
    /// `ref T`, or `mut ref T` for a `let mut` binding.
    Static(u32),
    /// The method at `slot` of the `dyn` type `dyn_ty`'s tables: the
    /// callee of a call through a `dyn Trait` value, whose first argument
    /// is the receiver (a view of it, or the owned value for an `own self`
    /// method, which consumes it). See [`Vtable`].
    DynSlot {
        dyn_ty: Ty,
        slot: u32,
    },
}

/// The method table of one concrete type behind one `dyn` type (design.md
/// § `dyn Trait`): what a `CastKind::ToDyn` naming it pairs with the value.
/// `slots` are the instances of the concrete type's methods in slot order:
/// the supertraits' dispatchable methods depth-first in declaration order,
/// then the trait's own. `clone` is the concrete type's `clone` when the
/// trait has `Clone` as a supertrait. `starts`, beside `slots`, is each
/// slot's `M#dstart` when its instance suspends, which the coroutine
/// transform fills (`coroutine::DYN_SUSPENDS`).
#[derive(Debug, Clone, PartialEq)]
pub struct Vtable {
    pub dyn_ty: Ty,
    /// `dyn_ty` as the program writes it, for diagnostics.
    pub name: String,
    pub concrete: Ty,
    pub slots: Vec<String>,
    pub clone: Option<String>,
    pub starts: Vec<Option<String>>,
}

/// A module binding that lives in one global place: its value is computed
/// once, by the body named `init` (no parameters, returning `ty`), before
/// `main` runs, in declaration order.
#[derive(Debug, Clone, PartialEq)]
pub struct StaticDef {
    pub name: String,
    pub ty: Ty,
    /// `let mut`: its uses borrow it `mut ref`.
    pub mutable: bool,
    pub init: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorrowKind {
    Shared,
    Mut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    /// `p.offset(n)`: the raw pointer `n` values of its pointee past `p`
    /// (`n` an `i64`, negative going back), of `p`'s type.
    Offset,
}

impl BinOp {
    pub fn name(self) -> &'static str {
        match self {
            BinOp::Add => "Add",
            BinOp::Sub => "Sub",
            BinOp::Mul => "Mul",
            BinOp::Div => "Div",
            BinOp::Rem => "Rem",
            BinOp::BitAnd => "BitAnd",
            BinOp::BitOr => "BitOr",
            BinOp::BitXor => "BitXor",
            BinOp::Shl => "Shl",
            BinOp::Shr => "Shr",
            BinOp::Eq => "Eq",
            BinOp::Ne => "Ne",
            BinOp::Lt => "Lt",
            BinOp::Le => "Le",
            BinOp::Gt => "Gt",
            BinOp::Ge => "Ge",
            BinOp::Offset => "Offset",
        }
    }

    pub fn is_comparison(self) -> bool {
        matches!(
            self,
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
        )
    }
}

/// A query about a type, answered from its layout (`mir::layout`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NullOp {
    /// `T.size_of()`: the bytes a value of `T` takes, padding included.
    SizeOf,
    /// `T.align_of()`.
    AlignOf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Not,
    Neg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastKind {
    IntToInt,
    IntToFloat,
    FloatToInt,
    FloatToFloat,
    /// `u8 as char`: every byte is a Unicode scalar, so it cannot fail.
    /// Wider integers reach `char` through `char.try_from`.
    IntToChar,
    /// `c as u32` and other integer targets: the scalar value, wrapped to
    /// the target width.
    CharToInt,
    /// `b as i64`: 0 or 1.
    BoolToInt,
    /// A closure or function item, moved into an erased `Fn` value whose
    /// type forgets which one it is; or an `Fn` value widened to a kind
    /// that accepts it (`Fn` into `MutFn` or `OnceFn`, `MutFn` into
    /// `OnceFn`).
    Erase,
    /// `ref shared T` (or `ref weak T`) into a new `weak T` (core
    /// semantics §6.5). The operand is borrowed, so no strong count is
    /// taken and given back; copying a weak value is a downgrade of it.
    Downgrade,
    /// `ref weak T` into `Option[shared T]`: `Some` with a new handle,
    /// counted, while the object is alive, `None` after its last handle
    /// is dropped.
    Upgrade,
    /// A reference into a raw pointer to the same place (`ptr.mut(x)`,
    /// `a.as_ptr()`). The pointer holds no loan: the borrow ends here.
    RefToPtr,
    /// A raw pointer as another raw pointer (`p as *const u8`).
    PtrToPtr,
    /// A raw pointer's address (`ptr.addr(p)`), a `usize`.
    PtrToInt,
    /// An address as a raw pointer (`ptr.null()`, `ptr.from_exposed(a)`).
    IntToPtr,
    /// A value as a `dyn Trait` paired with the program's vtable at this
    /// index: an owned value moved into a new heap block (the target type
    /// is `Dyn`), or a `ref`/`mut ref` to one as a view (the target is
    /// `Ref(Dyn)` / `MutRef(Dyn)`), which allocates nothing.
    ToDyn(u32),
    /// Not a conversion: the operand's value as it is, at its own type,
    /// read with a volatile load. The operand is the place behind a raw
    /// pointer (`p.read_volatile()`, `volatile_read(p)`); a compiled
    /// backend reads it with one volatile load at the type's alignment,
    /// which the optimizer neither drops nor merges with another access.
    /// The interpreter copies it (B-2026-11-26-97).
    VolatileRead,
    /// Not a conversion either: the value as it is, and the assignment this
    /// rvalue sits in, into the place behind a raw pointer
    /// (`p.write_volatile(v)`, `volatile_write(p, v)`), is a volatile store
    /// (B-2026-11-26-97).
    VolatileWrite,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AggregateKind {
    Tuple,
    /// Element type.
    Array(Ty),
    /// A struct (variant 0) or one enum variant; `ty` is the ADT type.
    Adt {
        ty: Ty,
        variant: VariantIdx,
    },
    /// Allocates a counted box with count 1; `ty` is the shared type.
    Shared {
        ty: Ty,
        variant: VariantIdx,
    },
    /// The captures, in capture order; `ty` is the closure type.
    Closure {
        ty: Ty,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Rvalue {
    Use(Operand),
    Ref(BorrowKind, Place),
    /// A new handle to a `shared` value; count + 1.
    Retain(Place),
    BinaryOp(BinOp, Operand, Operand),
    /// Yields `(result, overflowed: bool)`.
    CheckedBinaryOp(BinOp, Operand, Operand),
    UnaryOp(UnOp, Operand),
    Cast(CastKind, Operand, Ty),
    Discriminant(Place),
    Len(Place),
    Aggregate(AggregateKind, Vec<Operand>),
    /// A `usize` fact about a type.
    NullaryOp(NullOp, Ty),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Statement {
    pub kind: StatementKind,
    pub source_info: SourceInfo,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StatementKind {
    /// Does not drop the destination's old value: the builder emits an
    /// explicit `Drop` first (core semantics §7.5).
    Assign(Place, Rvalue),
    StorageLive(Local),
    StorageDead(Local),
    SetDiscriminant(Place, VariantIdx),
    /// A run-time borrow flag on a `mut` field of a `shared` value (core
    /// semantics §6.2). Only the flag pass inserts these, after drop
    /// elaboration; the builder never does.
    BorrowFlag(FlagOp),
    /// Frees the box a compiled backend keeps a boxed field in
    /// ([`super::layout::boxed_field`]), if it still holds one. Only drop
    /// elaboration inserts these, after an opened drop has dropped what is
    /// left of the field's parts; the interpreter, which boxes nothing,
    /// does nothing.
    FreeBox(Place),
    Nop,
}

/// One borrow-flag operation. The flagged place is a `mut` field of a
/// `shared` value whose type is neither `Copy` nor a handle aggregate;
/// the flag belongs to the object, so two handles to it share one flag.
#[derive(Debug, Clone, PartialEq)]
pub enum FlagOp {
    /// Takes the flag for the loan made by the `Ref` at site `loan`:
    /// panics if `kind` is `Mut` and the flag is held at all, or if it is
    /// `Shared` and the flag is held mutably.
    Acquire {
        place: Place,
        kind: BorrowKind,
        loan: u32,
    },
    /// Gives back every flag the loan site `loan` holds in this frame, if
    /// any; the pass puts it where no local can hold the loan any more.
    Release { loan: u32 },
    /// An access that takes no borrow: a write or drop (`Mut`) panics if
    /// the flag is held at all, a read through the field (`Shared`) if it
    /// is held mutably.
    Check { place: Place, kind: BorrowKind },
}

#[derive(Debug, Clone, PartialEq)]
pub struct SwitchTargets {
    pub values: Vec<(u128, BasicBlock)>,
    pub otherwise: BasicBlock,
}

impl SwitchTargets {
    pub fn if_else(then_bb: BasicBlock, else_bb: BasicBlock) -> Self {
        // `bool` is 0/1: 0 is false.
        SwitchTargets {
            values: vec![(0, else_bb)],
            otherwise: then_bb,
        }
    }

    pub fn all_targets(&self) -> impl Iterator<Item = BasicBlock> + '_ {
        self.values
            .iter()
            .map(|(_, b)| *b)
            .chain(std::iter::once(self.otherwise))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AbortReason {
    Panic,
    Overflow,
    DivByZero,
    BoundsCheck,
    UnreachableArm,
    /// A shift amount that is negative or at least the operand's width
    /// (design.md §5, B-2026-11-04-74).
    ShiftOutOfRange,
}

/// The panic record's kinds (design.md § Panic record), each at its code:
/// the argument of the `panic_kind` native, and what the runtime's
/// `karac_mir_panic_kind` stores. Kinds are only ever added, at the end.
pub const PANIC_KINDS: [&str; 10] = [
    "explicit",
    "index_out_of_bounds",
    "overflow",
    "div_by_zero",
    "unwrap",
    "borrow_conflict",
    "assertion",
    "alloc_failure",
    "unreachable",
    "deadlock",
];

/// The code of a [`PANIC_KINDS`] kind.
pub fn panic_kind_code(kind: &str) -> u8 {
    PANIC_KINDS.iter().position(|k| *k == kind).unwrap_or(0) as u8
}

impl AbortReason {
    /// The panic record's kind of an abort for this reason, when no
    /// `panic_kind` call named a finer one.
    pub fn panic_kind(&self) -> &'static str {
        match self {
            AbortReason::Panic => "explicit",
            AbortReason::Overflow | AbortReason::ShiftOutOfRange => "overflow",
            AbortReason::DivByZero => "div_by_zero",
            AbortReason::BoundsCheck => "index_out_of_bounds",
            AbortReason::UnreachableArm => "unreachable",
        }
    }

    /// The reason as the argument of a `__panic` call
    /// ([`crate::mir::coroutine::PANIC`]).
    pub fn code(&self) -> u8 {
        match self {
            AbortReason::Panic => 0,
            AbortReason::Overflow => 1,
            AbortReason::DivByZero => 2,
            AbortReason::BoundsCheck => 3,
            AbortReason::UnreachableArm => 4,
            AbortReason::ShiftOutOfRange => 5,
        }
    }

    /// The reason a `__panic` call's argument names.
    pub fn from_code(code: i128) -> Option<AbortReason> {
        Some(match code {
            0 => AbortReason::Panic,
            1 => AbortReason::Overflow,
            2 => AbortReason::DivByZero,
            3 => AbortReason::BoundsCheck,
            4 => AbortReason::UnreachableArm,
            5 => AbortReason::ShiftOutOfRange,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Terminator {
    pub kind: TerminatorKind,
    pub source_info: SourceInfo,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TerminatorKind {
    Goto {
        target: BasicBlock,
    },
    SwitchInt {
        discr: Operand,
        targets: SwitchTargets,
    },
    Call {
        func: Operand,
        /// By-value arguments are `Move`: the callee owns them (§4.2).
        args: Vec<Operand>,
        destination: Place,
        /// `None` when the callee never returns.
        target: Option<BasicBlock>,
        /// Where a panic in the callee goes.
        unwind: UnwindAction,
    },
    Drop {
        place: Place,
        target: BasicBlock,
        /// Where a panic in the drop body goes.
        unwind: UnwindAction,
    },
    Return,
    Abort {
        reason: AbortReason,
    },
    Unreachable,
}

impl TerminatorKind {
    pub fn successors(&self) -> Vec<BasicBlock> {
        match self {
            TerminatorKind::Goto { target }
            | TerminatorKind::Drop {
                target,
                unwind: UnwindAction::Abort,
                ..
            } => vec![*target],
            TerminatorKind::SwitchInt { targets, .. } => targets.all_targets().collect(),
            TerminatorKind::Call {
                target,
                unwind: UnwindAction::Abort,
                ..
            } => target.iter().copied().collect(),
            TerminatorKind::Return | TerminatorKind::Abort { .. } | TerminatorKind::Unreachable => {
                Vec::new()
            }
        }
    }
}

/// What a panic during a `Call` or `Drop` does (`docs/spikes/mir-types.md`
/// §1). v1 has one answer: a panic aborts the process and no drops run
/// (core semantics §7). The slot exists so that task-level recovery can add
/// a cleanup edge later without changing the shape of every terminator;
/// each pass matches on it exhaustively, so a new variant is a compile error
/// at every place that has to decide what it means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnwindAction {
    #[default]
    Abort,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BasicBlockData {
    pub statements: Vec<Statement>,
    pub terminator: Terminator,
}
