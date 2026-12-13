//! Leaf type definitions for the typechecker.
//!
//! Holds the `Type` enum and its primitive-size sub-enums
//! (`IntSize`, `UIntSize`, `FloatSize`), the `TypeVarId` / `ConstVarId`
//! metavariable ids, the `ConstArg` / `SubstValue` payloads consumed by
//! the inference solver, the `ScrutineeMode` match-arm classifier, and
//! the `VariantTypeInfo` descriptor used by exhaustiveness and ownership.
//!
//! Pure type predicates and display helpers will land here in
//! subsequent extractions; for now they remain alongside the
//! `TypeChecker` impl in `super`.

// ── Internal Type Representation ────────────────────────────────

/// The `with` clause written on a `dyn` type (design.md § `dyn Trait`,
/// Effects): it bounds the effects of every call through a stored value.
/// It is not part of the type's identity, so two `dyn` types that differ
/// only in their clause compare equal; whether a value fits a clause is the
/// effect checker's question, asked at the coercion. `None` when no clause
/// is written.
#[derive(Debug, Clone, Default)]
pub struct DynClause(pub Option<crate::ast::EffectList>);

impl PartialEq for DynClause {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// Whether a function type is written `+ CrossTask` (core semantics §6.3).
/// Like [`DynClause`], it takes no part in type equality: unification sees
/// one function type, and the cross-task checks read the marker
/// (`cross_task_safe.rs`), so a marked value is usable where an unmarked one
/// is expected, and a value is checked where it is coerced into a marked
/// slot (`fn_env_cross_task.rs`).
#[derive(Debug, Clone, Copy, Default)]
pub struct CrossTaskMark(pub bool, pub bool);

impl PartialEq for CrossTaskMark {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Type {
    Int(IntSize),
    UInt(UIntSize),
    Float(FloatSize),
    Bool,
    Char,
    Str,
    Unit,
    Never,

    Tuple(Vec<Type>),
    Array {
        element: Box<Type>,
        /// Const generics slice 3 (fork G4): `size` widened from `usize`
        /// to `ConstArg` so the Type carries the const-arg shape through
        /// inference. Literal sizes flow through `ConstArg::Literal(n)`;
        /// const-param references flow through `ConstArg::ConstParam(name)`;
        /// the call-site solver mints `ConstArg::ConstVar(id)` and resolves
        /// to one of the other variants. Codegen and interpreter consumers
        /// reach for the literal via `ConstArg::as_literal`.
        size: ConstArg,
    },
    /// `Vector[T: Numeric, const N: i64]` — the portable-SIMD lane vector
    /// (design.md § Portable SIMD — `Vector[T, N]`). Distinct from
    /// `Type::Array` because the two have different physical layout and
    /// operation surfaces: `Array` lowers to LLVM `[N x T]` (aggregate),
    /// `Vector` lowers to `<N x T>` (`repr(simd)`) and supports element-wise
    /// arithmetic / lane access that arrays do not. `element` is restricted
    /// to primitive numeric `T` (enforced structurally at lowering until the
    /// first-class `Numeric` trait lands — see phase-7 line 289 sub-slices);
    /// `lanes` carries the const-arg shape exactly like `Array::size`.
    Vector {
        element: Box<Type>,
        lanes: ConstArg,
    },
    Slice {
        element: Box<Type>,
        mutable: bool,
    },

    /// A user-defined struct or enum, referenced by name.
    Named {
        name: String,
        args: Vec<Type>,
    },

    /// A `shared struct S { ... }` value type — RC-tracked struct with
    /// reference semantics. Carries the struct name only; shared structs
    /// are non-generic at v1 (no `shared struct S[T]`) per design.md
    /// § Part 5: Shared Types. Distinct from `Type::Named { name: "S" }`
    /// so consumers can match shared-ness off the type directly without
    /// consulting `StructDef.is_shared` in the item table.
    Shared(String),

    /// `Rc[T]` — explicit reference-counted wrapper, single-task only.
    /// Not assignable to `Arc[T]`; the `Rc → Arc` migration story is
    /// manual (per design.md § RC integration). The auto-promotion in
    /// `OwnershipChecker::promote_rc_to_arc` rewrites the value site,
    /// not the type, so the typechecker compat rule and the
    /// ownership-checker's promotion are orthogonal.
    Rc(Box<Type>),

    /// `Arc[T]` — atomically-reference-counted wrapper, cross-task safe.
    /// Not assignable to `Rc[T]`; see `Type::Rc` for the migration note.
    Arc(Box<Type>),

    Function {
        params: Vec<Type>,
        return_type: Box<Type>,
        /// `Fn(..) -> R + CrossTask` (core semantics §6.3).
        cross_task: CrossTaskMark,
    },

    /// A once-callable closure type: a closure that consumes a captured
    /// owned non-Copy value and therefore can only be invoked one time.
    /// Distinct from `Function` because `OnceFunction` cannot substitute
    /// into a `Function` slot (or a `ref Function` slot) — the slot would
    /// permit multiple invocations, which the once-callable contract
    /// forbids. Identity-compatible with itself only at this stage; later
    /// rounds may add a `Function ⇒ OnceFunction` widening at slot
    /// boundaries.
    OnceFunction {
        params: Vec<Type>,
        return_type: Box<Type>,
        /// `OnceFn(..) -> R + CrossTask` (core semantics §6.3).
        cross_task: CrossTaskMark,
    },

    Ref(Box<Type>),
    MutRef(Box<Type>),
    Weak(Box<Type>),
    Pointer {
        is_mut: bool,
        inner: Box<Type>,
    },

    TypeParam(String),
    TypeVar(TypeVarId),

    /// A Shape-kinded generic argument — the lowered form of a shape
    /// literal `[3, 4, ?]` (or a bound shape-variadic param's dim list).
    /// Lives inside `Named.args` next to ordinary type args, so the
    /// existing recursion over generic args (substitution, unification,
    /// compatibility, display) reaches it without new plumbing. See
    /// design.md § Numerical Types > "Shape is a new generic-parameter
    /// kind".
    Shape(Vec<DimArg>),

    /// `T.Item` — an associated type projection. `param` is the generic type
    /// parameter name (e.g. `"I"`); after `substitute_type_params` has run
    /// it carries the resolved receiver's bare type name (e.g. `"Wrapper"`
    /// for a `Wrapper[String]` receiver). `assoc` is the associated type
    /// name (e.g. `"Item"`). `args` carries the projection's own type
    /// arguments for a generic associated type (GAT) like `F.Mapped[i64]`
    /// (slice 4 of the GAT epic) — empty for the non-generic form `F.Item`.
    /// `receiver_args` carries the resolved receiver's own type arguments
    /// (e.g. `[String]` for `Wrapper[String]`) once `substitute_type_params`
    /// has solved the receiver — empty pre-substitution and for receivers
    /// that aren't generic (slice 5 addition). The split between `param`
    /// (base name) and `receiver_args` (the receiver's args) is what lets
    /// `resolve_assoc_projections` look up the impl entry by bare name AND
    /// substitute the impl-block's generic params, while the projection's
    /// own `args` substitute the GAT params. Slice 5 wires the two-sided
    /// substitution. `trait_name` is the trait whose `assoc` this is
    /// (design.md § Associated types, "A projection names one trait's
    /// type"; B-2026-10-27-18): `a * b` under `T: Add + Mul` is Mul's
    /// `T.Output`, never Add's. `None` where the projection was built
    /// without one, which then matches any trait's.
    AssocProjection {
        param: String,
        assoc: String,
        args: Vec<Type>,
        receiver_args: Vec<Type>,
        trait_name: Option<String>,
    },

    /// Return-position `impl Trait` — an opaque existential whose witness
    /// type is computed from the function body (slice 3 of the `impl Trait`
    /// epic; see `phase-5-diagnostics.md` line 397 and `design.md § `impl
    /// Trait` (Existential Types)`).
    ///
    /// Caller-side opacity: a value of `Type::Existential` is callable only
    /// through methods declared on `trait_name`; the typechecker rejects
    /// attempts to assign it into a slot expecting the witness's concrete
    /// type, to pattern-match past the trait surface, or otherwise to use
    /// it in a position that requires the concrete representation.
    ///
    /// Callee-side check: the function body's tail-expr type must implement
    /// `trait_name`; failure emits `error[E_IMPL_TRAIT_MISSING_BOUND]`.
    ///
    /// Fields:
    /// - `trait_name` — joined trait path (`Iterator`, `std.iter.Iterator`).
    /// - `trait_args` — POSITIONAL generic args on the trait (the `i64` of
    ///   `impl Reduce[i64]`). An inline associated-type binding is not one
    ///   of these — see `assoc_bindings`.
    /// - `assoc_bindings` — inline associated-type bindings written on the
    ///   existential: the `Item = i64` of `impl Iterator[Item = i64]`
    ///   (B-2026-08-22-4). Unlike the bound-position spelling, these cannot
    ///   be desugared away: a bound-position binding constrains a NAMED type
    ///   parameter, so it lowers to a `WhereConstraint::AssocTypeEq`, while
    ///   an existential has no name — the binding is a property of the
    ///   opaque type itself. It does two things, one per side of the
    ///   abstraction barrier:
    ///
    ///   - CALLER side, it de-opaques the projection. A trait method
    ///     declared `-> Self.Item` dispatches on an existential receiver to
    ///     `<trait>.Item`, which nothing can resolve (the receiver has no
    ///     concrete name); with a binding it resolves to the bound type, so
    ///     `make().get()` types as `i64` instead of forcing the caller to
    ///     write the annotation that was the only workaround before.
    ///   - DEFINITION side, it is an obligation: the concrete witness's own
    ///     `Item` must equal the bound type, checked at the return site in
    ///     `check_assignable` (`E_IMPL_TRAIT_ASSOC_MISMATCH`).
    /// - `origin` — `SpanKey` of the `TypeKind::ImplTrait` AST node. Two
    ///   distinct `impl Iterator` declarations (e.g., on two different
    ///   functions) yield distinct origins so the typechecker keeps their
    ///   witnesses separate even when their bounds match structurally.
    /// - `tait_alias` — `Some(alias_name)` when this existential was minted
    ///   from a `type X = impl Trait;` declaration (Type Alias `impl
    ///   Trait`, TAIT — slice 6 of the `impl Trait` epic). The TAIT
    ///   marker drives the slice-6 `E_TAIT_NOT_IMPLEMENTED_YET`
    ///   diagnostic at witness-required use sites (e.g., method calls
    ///   for methods not declared on the trait but defined on the
    ///   witness type). `None` for return-position existentials
    ///   (slice 3) — those have no alias name and their witness is
    ///   computed from the defining function's body, not via TAIT
    ///   witness-inference.
    Existential {
        trait_name: String,
        trait_args: Vec<Type>,
        assoc_bindings: Vec<(String, Type)>,
        origin: crate::resolver::SpanKey,
        tait_alias: Option<String>,
        /// The generic names in scope where it was declared (`T` of `fn
        /// f[T]`, `Self` in a trait), each with what it stands for at this
        /// use: the witness is written over those names, so a caller's
        /// `f[i64]()` lowers to the witness at `T := i64` (B-2026-10-20-32).
        scope: Vec<(String, Type)>,
    },

    /// `dyn Trait` (design.md § `dyn Trait`): a value of some type that
    /// implements `trait_name`, chosen at run time. `ref dyn T` and `mut ref
    /// dyn T` are `Ref(Dyn)` / `MutRef(Dyn)`. `args` are the trait's own
    /// generic arguments; `assoc` binds every associated type of the trait
    /// and its supertraits, in `dyn_assoc_names` order. `clause` is the
    /// `with` clause as written, which equality ignores ([`DynClause`]).
    Dyn {
        trait_name: String,
        args: Vec<Type>,
        assoc: Vec<(String, Type)>,
        cross_task: bool,
        clause: DynClause,
    },

    /// A refinement type `type Name = Base where <pred>` — a base type
    /// carrying a distinct *nominal* identity plus a value predicate
    /// (design.md § Refinement Types; phase-9-verification step 1).
    ///
    /// The predicate itself is **not** embedded here — it lives in
    /// `TypeEnv.refinement_predicates` keyed by `name`, so `Type` never
    /// holds an `Expr` and stays cheap to `Clone` / `PartialEq`. The
    /// `base` is embedded inline (rather than looked up) so the pure
    /// `types_compatible` / `strip_refinement` helpers can normalize a
    /// refinement to its base without a `&TypeChecker` / env handle.
    ///
    /// Equality is **nominal**: two refinements are equal iff their
    /// `name` *and* `base` match (the derived `PartialEq`). Distinct
    /// refinements over the same base (`Positive` vs `NonZero`, both
    /// `i64`) are unequal and must widen to the shared base to compare —
    /// see `types_compatible` and design.md § LUB rule 4.
    Refinement {
        name: String,
        base: Box<Type>,
    },

    Error,
}

/// Normalize a refinement type to its underlying base, leaving every
/// other `Type` untouched. Pure (no `&TypeChecker`) so it can be called
/// from `types_compatible`, `unify_types`, the binary-op synthesis arm,
/// and the ~80 other `Type` match sites that treat a refinement
/// transparently. A single unwrap is sufficient — `Type::Refinement`'s
/// `base` is never itself a refinement (the env-build lowering wraps a
/// fully-resolved base exactly once), but the loop costs nothing and
/// keeps the helper correct if that invariant ever loosens.
pub(super) fn strip_refinement(ty: &Type) -> &Type {
    let mut cur = ty;
    while let Type::Refinement { base, .. } = cur {
        cur = base;
    }
    cur
}

/// `strip_refinement`, also through one borrow: a bare parameter of a
/// refinement is a `ref` of it, and is indexed, iterated and called on as
/// a `ref` of its base (B-2026-10-31-14).
pub(super) fn strip_refinement_through_ref(ty: &Type) -> Type {
    match ty {
        Type::Ref(inner) if matches!(**inner, Type::Refinement { .. }) => {
            Type::Ref(Box::new(strip_refinement(inner).clone()))
        }
        Type::MutRef(inner) if matches!(**inner, Type::Refinement { .. }) => {
            Type::MutRef(Box::new(strip_refinement(inner).clone()))
        }
        _ => strip_refinement(ty).clone(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntSize {
    I8,
    I16,
    I32,
    I64,
    I128,
    /// Signed pointer-width. The mirror of `UIntSize::Usize`, and like it 64
    /// bits natively and 32 on wasm32 (B-2026-11-16-324). design.md
    /// pairs the two everywhere it names them (§ 2178 method families, § 4000
    /// `as`-cast rule, § 5356 arithmetic traits, § 13104 the FFI table's
    /// `size_t` / `ptrdiff_t` row), so a `usize` arm without an `Isize` arm is
    /// almost always an oversight rather than a decision.
    Isize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UIntSize {
    U8,
    U16,
    U32,
    U64,
    U128,
    Usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FloatSize {
    /// IEEE 754-2008 half precision (LLVM `half`).
    F16,
    /// bfloat16 — 8-bit exponent, 7-bit mantissa (LLVM `bfloat`).
    BF16,
    F32,
    F64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TypeVarId(pub u32);

/// Const-arg metavariable id (const generics slice 3 — fork G1). Mirrors
/// `TypeVarId` but for const-arg unification at call sites. Minted by
/// `instantiate_signature_with_fresh_vars` per unique const-param name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConstVarId(pub u32);

/// Const-generic argument carried inside a `Type` (currently `Type::Array.size`;
/// slice 3 ships this surface for `Type::Array` only — `Type::Named.args`
/// const-arg representation is the deferred-F carve-out per phase-5).
///
/// At type lowering time the parser's `GenericArg::Const(Expr)` payload
/// becomes either `Literal(i64)` (when the const-arg is a literal /
/// fold-through-evaluator) or `ConstParam(name)` (when the const-arg
/// references a const-generic param in scope). The inference solver
/// substitutes `ConstParam → ConstVar(id)` at signature instantiation;
/// `resolve_type_vars` walks back through the const_substitutions map
/// to swap `ConstVar` for its bound value.
#[derive(Debug, Clone, PartialEq)]
pub enum ConstArg {
    Literal(i64),
    ConstParam(String),
    ConstVar(ConstVarId),
    /// A dim metavariable bound from a `?` dynamic dim at a call site
    /// (Phase 11 Q1). A *weak* binding — mirrors the Never-as-bottom
    /// rule for type metavars: a concrete sibling constraint upgrades
    /// it, and it never demotes a concrete binding. Resolves to
    /// `DimArg::Dynamic` in shape positions (design.md § Dynamic-dim
    /// unification); never constructed in `Array`/`Vector` size
    /// positions.
    DynamicDim,
}

/// One dim of a `Type::Shape`. Dim params are integer-valued at compile
/// time, exactly like const params — so the `Const` case reuses the
/// whole `ConstArg` machinery (param naming, call-site `ConstVar`
/// minting, `unify_const_args` binding, `resolve_const_arg`
/// resolution). The extra variants are shape-specific:
/// `Dynamic` is the `?` marker (unifies with any dim and degrades the
/// result position to `?` — design.md § Dynamic-dim unification);
/// `Splice`/`SpliceVar` carry a `...S` variadic splice through
/// declaration and call-site instantiation respectively.
#[derive(Debug, Clone, PartialEq)]
pub enum DimArg {
    Const(ConstArg),
    Dynamic,
    /// `...S` in a declared shape literal, pre-instantiation.
    Splice(String),
    /// `...S` after call-site instantiation: the splice binds the
    /// matched dim sub-list as `Type::Shape` into the ordinary type
    /// substitution map under this fresh `TypeVarId`.
    SpliceVar(TypeVarId),
}

impl ConstArg {
    /// Extract the integer literal value if this is a `Literal` variant.
    /// Returns `None` for `ConstParam` / `ConstVar` (which carry
    /// unresolved or symbolic references). Used by codegen / interpreter
    /// / typechecker consumers that care about concrete sizes.
    pub fn as_literal(&self) -> Option<i64> {
        match self {
            ConstArg::Literal(n) => Some(*n),
            _ => None,
        }
    }

    /// Extract the integer literal value as a `usize`. Returns `None`
    /// for negative literals or non-literal variants. Used at places
    /// where the legacy `Type::Array.size: usize` representation was
    /// consumed directly (length checks, repeat-literal arity checks).
    pub fn as_usize(&self) -> Option<usize> {
        match self {
            ConstArg::Literal(n) if *n >= 0 => usize::try_from(*n).ok(),
            _ => None,
        }
    }
}

/// Borrow form of a match scrutinee, captured once at match entry and
/// propagated transitively into every sub-pattern via
/// `check_pattern_against`. The classifier strips a single outer
/// `ref` / `mut ref` so variant / struct / tuple dispatch keeps matching
/// the unwrapped shape; each leaf binding's type is then re-wrapped
/// through `wrap_binding_ty` so the bindings carry the borrow back —
/// design.md § Match Arm Binding Modes.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum ScrutineeMode {
    Owned,
    Ref,
    MutRef,
}

impl ScrutineeMode {
    /// Classify `scrut_ty` into `(mode, dispatch_ty)`. A single layer of
    /// `Type::Ref` / `Type::MutRef` is stripped — deeper nesting is rare
    /// (Kāra has no `&&T`-style syntax; `ref ref T` only arises from
    /// generic instantiation) and the outer-most borrow already governs
    /// what arm bindings may do, so the simpler shallow strip suffices.
    pub(crate) fn classify(scrut_ty: &Type) -> (Self, &Type) {
        match scrut_ty {
            Type::Ref(inner) => (ScrutineeMode::Ref, inner.as_ref()),
            Type::MutRef(inner) => (ScrutineeMode::MutRef, inner.as_ref()),
            _ => (ScrutineeMode::Owned, scrut_ty),
        }
    }

    /// Wrap a leaf binding's declared type with the appropriate borrow
    /// form for this mode. `Owned` is the identity. Types that are
    /// **already** a borrow shape (`Ref`, `MutRef`, `Slice` /
    /// `mut Slice`) are left alone so a `ref Foo` field through a
    /// `ref Container` scrutinee stays `ref Foo` instead of becoming
    /// `ref ref Foo`, and a struct field declared `Slice[T]`
    /// (immutable) is not silently elevated to `mut Slice[T]` by a
    /// `mut ref Container` scrutinee — the field's declared mutability
    /// is its own ceiling. Mutability propagation for **slice rest
    /// bindings** (Array[T, K] / Slice[T] freshly synthesized from a
    /// `mut ref Vec[T]` scrutinee per design.md § Slice patterns —
    /// Mutability propagation) is handled at the Slice arm of
    /// `check_pattern_against`, not here.
    pub(crate) fn wrap_binding_ty(self, ty: Type) -> Type {
        match self {
            ScrutineeMode::Owned => ty,
            ScrutineeMode::Ref => match ty {
                Type::Ref(_) | Type::MutRef(_) | Type::Slice { .. } => ty,
                _ => Type::Ref(Box::new(ty)),
            },
            ScrutineeMode::MutRef => match ty {
                Type::Ref(_) | Type::MutRef(_) | Type::Slice { .. } => ty,
                _ => Type::MutRef(Box::new(ty)),
            },
        }
    }
}

/// A `const` generic argument of a struct or enum, carried among
/// `Type::Named`'s arguments as a `()` array whose length is the value,
/// which is how MIR carries an instance's const argument too
/// (B-2026-11-13-80). `Buf[3]` is `Named { "Buf", [Array[(), 3]] }`.
pub fn const_arg_type(c: ConstArg) -> Type {
    Type::Array {
        element: Box::new(Type::Unit),
        size: c,
    }
}

/// The value a [`const_arg_type`] argument carries.
pub fn const_arg_of(t: &Type) -> Option<&ConstArg> {
    match t {
        Type::Array { element, size } if **element == Type::Unit => Some(size),
        _ => None,
    }
}

/// An argument of a `Named` type as written: a const argument by its value.
pub(crate) fn named_arg_display(t: &Type) -> String {
    match const_arg_of(t) {
        Some(c) => const_arg_display(c),
        None => type_display(t),
    }
}

/// User-facing rendering of a `ConstArg` for diagnostic messages.
/// `Literal(4)` → `"4"`; `ConstParam(N)` → `"N"`; `ConstVar(id)` →
/// `"?C{id}"` (parallel to `?M{id}` for type metavars).
pub fn const_arg_display(arg: &ConstArg) -> String {
    match arg {
        ConstArg::Literal(n) => n.to_string(),
        ConstArg::ConstParam(name) => name.clone(),
        ConstArg::ConstVar(id) => format!("?C{}", id.0),
        ConstArg::DynamicDim => "?".to_string(),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum VariantTypeInfo {
    Unit,
    Tuple(Vec<Type>),
    Struct(Vec<(String, Type)>),
}

/// Generic-substitution payload (F1 — Const generics slice 1). A single
/// `HashMap<String, SubstValue>` carries both type and const substitutions
/// so the typechecker's structural substitution and the call-site solver
/// can flow type-args and literal const-args through the same context.
/// Slice 2's const-expression evaluator and slice 4's codegen consume the
/// `Const` variant; slice 1 binds only literal const-args via step (e).
#[derive(Debug, Clone)]
pub enum SubstValue {
    Type(Type),
    Const(crate::prelude::ConstValue),
}

impl SubstValue {
    /// Extract the inner `Type` if this is a `Type` substitution; `None`
    /// for `Const`. Used by structural type substitution paths that should
    /// ignore const-arg bindings (e.g. `substitute_type_params` walking a
    /// `Type::TypeParam(name)`).
    pub fn as_type(&self) -> Option<&Type> {
        match self {
            SubstValue::Type(t) => Some(t),
            SubstValue::Const(_) => None,
        }
    }
}

// ── Type Operations ─────────────────────────────────────────────

// ── Type Display ────────────────────────────────────────────────

/// Reduce a `Type` to a single textual head name suitable for runtime
/// dispatch — the concrete struct/enum name for `Type::Named`, the textual
/// name for `Type::TypeParam` (caller will resolve it transitively against
/// the runtime substitution stack), or one of the primitive lowercase names
/// (`"i32"`, `"bool"`, ...). Returns `None` for compound shapes (tuples,
/// arrays, references, function values) — those don't dispatch through
/// `Type.method` impl entries.
pub fn type_to_concrete_or_param_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Named { name, .. } => Some(name.clone()),
        Type::TypeParam(name) => Some(name.clone()),
        Type::Int(_) | Type::UInt(_) | Type::Float(_) | Type::Bool | Type::Char | Type::Str => {
            Some(type_display(ty))
        }
        _ => None,
    }
}

/// A monomorphization-mangle token for a concrete type — the ELEMENT-AWARE
/// sibling of `type_to_concrete_or_param_name` (which is head-only). Recurses
/// into generic args and tuple/collection element types so two instantiations
/// that differ only in an element (`Vec[i64]` vs `Vec[String]`) produce
/// distinct tokens (`Vec_i64` vs `Vec_String`). `String` maps to `String`,
/// scalars to their spelling. Codegen uses this to disambiguate a generic
/// function's mono symbol for a WHOLE builtin-collection type param
/// (`fn echo[T](x: T) -> T`, T = String vs Vec[i64] vs Vec[String]) — those
/// all lower to the same opaque `{ptr,i64,i64}` LLVM shape and so collided on
/// one `$struct` symbol, sharing one (element-erased) body (B-2026-07-11-35
/// return-owned-param leg exposed this via the element-typed return copy).
/// Returns `None` for types with no stable collection identity (functions,
/// type vars, etc.) — codegen leaves those on the existing mangle.
pub fn type_to_mono_mangle_token(ty: &Type) -> Option<String> {
    match ty {
        Type::Str => Some("String".to_string()),
        Type::Int(_) | Type::UInt(_) | Type::Float(_) | Type::Bool | Type::Char => {
            Some(type_display(ty))
        }
        Type::Named { name, args } => {
            if args.is_empty() {
                Some(name.clone())
            } else {
                let parts: Vec<String> = args
                    .iter()
                    .map(|a| type_to_mono_mangle_token(a).unwrap_or_else(|| "x".to_string()))
                    .collect();
                Some(format!("{name}_{}", parts.join("_")))
            }
        }
        Type::Shared(name) => Some(format!("sh_{name}")),
        Type::Tuple(elems) => {
            let parts: Vec<String> = elems
                .iter()
                .map(|e| type_to_mono_mangle_token(e).unwrap_or_else(|| "x".to_string()))
                .collect();
            Some(format!("tup_{}", parts.join("_")))
        }
        Type::Array { element, size } => {
            let elem = type_to_mono_mangle_token(element)?;
            size.as_literal().map(|n| format!("Array_{elem}_{n}"))
        }
        Type::Vector { element, lanes } => {
            let elem = type_to_mono_mangle_token(element)?;
            lanes.as_literal().map(|n| format!("Vector_{elem}_{n}"))
        }
        Type::Slice { element, mutable } => {
            let elem = type_to_mono_mangle_token(element)?;
            let m = if *mutable { "mut" } else { "s" };
            Some(format!("Slice_{m}_{elem}"))
        }
        Type::Ref(inner) | Type::MutRef(inner) => type_to_mono_mangle_token(inner),
        _ => None,
    }
}

/// Head name + type-argument vector suitable for `env.impls` lookup.
/// Primitives are keyed under their stringified name (`"i32"`, `"f64"`,
/// `"bool"`, …) by `register_stdlib_impls` with empty args. Named types
/// return their nominal head name and the recursive argument list.
/// Returns `None` for type variables, function types, slices, tuples,
/// etc. — none of which can satisfy a nominal trait bound today. Strips
/// outer `ref` / `mut ref` so a borrowed receiver discharges against
/// the same impls as its inner type.
pub(super) fn impl_table_key(ty: &Type) -> Option<(String, Vec<Type>)> {
    match ty {
        Type::Int(s) => Some((
            match s {
                IntSize::I8 => "i8",
                IntSize::I16 => "i16",
                IntSize::I32 => "i32",
                IntSize::I64 => "i64",
                IntSize::I128 => "i128",
                IntSize::Isize => "isize",
            }
            .to_string(),
            Vec::new(),
        )),
        Type::UInt(s) => Some((
            match s {
                UIntSize::U8 => "u8",
                UIntSize::U16 => "u16",
                UIntSize::U32 => "u32",
                UIntSize::U64 => "u64",
                UIntSize::U128 => "u128",
                UIntSize::Usize => "usize",
            }
            .to_string(),
            Vec::new(),
        )),
        Type::Float(s) => Some((
            match s {
                FloatSize::F16 => "f16",
                FloatSize::BF16 => "bf16",
                FloatSize::F32 => "f32",
                FloatSize::F64 => "f64",
            }
            .to_string(),
            Vec::new(),
        )),
        Type::Bool => Some(("bool".to_string(), Vec::new())),
        Type::Char => Some(("char".to_string(), Vec::new())),
        Type::Str => Some(("String".to_string(), Vec::new())),
        // B-2026-08-13-7. Unlike the scalars above, a slice carries an element
        // type, so it keys like `Named` rather than like `Str`: the args vector
        // holds the element so `impl Zero for Slice[i64]` does not answer for a
        // `Slice[String]` receiver. `env_add_impl` stores the same shape (and
        // stores empty args for a generic `Slice[T]` impl, which
        // `impl_args_match` then treats as generic-on-name).
        //
        // `Array` keys the same way, as `env_add_impl` registers it: the
        // element alone (the length is not part of the key), and a generic
        // `impl[T, const N: i64] .. for Array[T, N]` with empty args
        // (B-2026-11-26-68). `Vector` is still absent.
        Type::Slice { element, .. } => Some(("Slice".to_string(), vec![(**element).clone()])),
        Type::Array { element, .. } => Some(("Array".to_string(), vec![(**element).clone()])),
        Type::Named { name, args } => Some((name.clone(), args.clone())),
        // A refinement keys its own inherent / trait impls under its
        // nominal name (`impl Positive { ... }`), distinct from the base's
        // impls. Method resolution consults this first, then the base
        // (phase-9 step 2, §1C). Non-generic at v1, so no args.
        Type::Refinement { name, .. } => Some((name.clone(), Vec::new())),
        // B-2026-08-19-14. A `shared struct S` / `sync struct S` value carries
        // `Type::Shared(S)`, not `Type::Named { name: "S" }` — the two render
        // identically but are deliberately distinct so consumers can match
        // shared-ness off the type. Without this arm the key is `None` and
        // `type_satisfies_bound` answers `false` for EVERY trait, so no
        // shared/sync struct could satisfy any bound anywhere — while
        // `receiver_for_method_lookup` (below) already collapsed the same
        // wrapper for method calls, so `s.go()` resolved and `run[T: Doer](s)`
        // did not. Shared structs are non-generic at v1, so there are no args
        // to carry (see `Type::Shared`'s own doc).
        Type::Shared(name) => Some((name.clone(), Vec::new())),
        // A tuple keys under `Tuple` with its elements, as a slice keys
        // under `Slice` with its element: `impl Show for (i64, i64)` answers
        // for that tuple only (B-2026-11-21-30).
        Type::Tuple(elems) => Some(("Tuple".to_string(), elems.clone())),
        // A raw pointer keys under `*mut` / `*const` with its pointee:
        // `impl Show for *mut i64` answers for that pointer only
        // (B-2026-11-21-81).
        Type::Pointer { inner, is_mut } => Some((
            if *is_mut { "*mut" } else { "*const" }.to_string(),
            vec![(**inner).clone()],
        )),
        Type::Ref(inner) | Type::MutRef(inner) => impl_table_key(inner),
        _ => None,
    }
}

/// Match rule for the Theme-4 impl-table key shape: a stored impl's
/// `target_args` matches a call-site args vector iff the stored args
/// are empty (impl is generic-on-name and applies to any instantiation)
/// OR the two args vectors are equal. Length mismatch when the stored
/// args are non-empty is a non-match.
pub(super) fn impl_args_match(stored: &[Type], call_site: &[Type]) -> bool {
    stored.is_empty() || stored == call_site
}

/// Strip the outer wrapper from a method-call receiver type to surface
/// the named receiver for impl-table lookup. Per design.md § Method
/// Resolution Step 1, the autoref candidates `T`, `ref T`, `mut ref T`
/// collapse to the same name lookup. Sub-item 3a of the
/// `Type::Shared` / `Type::Rc` / `Type::Arc` representation work
/// extends this with three more wrappers — shared structs lower their
/// outer `Type::Shared(name)` to `Type::Named { name, args: [] }`
/// (matches the user-defined-struct lookup path verbatim);
/// `Rc(inner)` / `Arc(inner)` deref to the inner type so the
/// wrapped-type's methods become reachable.
pub(super) fn receiver_for_method_lookup(obj_ty: &Type) -> Type {
    match obj_ty {
        // A borrowed handle of a `shared` type looks up its methods as the
        // handle does (B-2026-10-15-33).
        Type::Ref(inner) | Type::MutRef(inner) if matches!(**inner, Type::Shared(_)) => {
            receiver_for_method_lookup(inner)
        }
        Type::Ref(inner) | Type::MutRef(inner) => (**inner).clone(),
        Type::Shared(name) => Type::Named {
            name: name.clone(),
            args: vec![],
        },
        Type::Rc(inner) | Type::Arc(inner) => (**inner).clone(),
        other => other.clone(),
    }
}

/// `true` iff every `TypeParam` / `TypeVar` / `AssocProjection` is
/// absent from the type recursively. Used by `env_add_impl` to decide
/// whether an impl's target args should be stored as specialized
/// (fully concrete → keep) or treated as generic-on-name (any
/// non-concrete piece → drop the args, store empty).
pub(super) fn type_is_fully_concrete(ty: &Type) -> bool {
    match ty {
        Type::TypeParam(_) | Type::TypeVar(_) | Type::AssocProjection { .. } => false,
        // `impl Trait` existentials are opaque to impl-table specialization
        // — an impl block can never name an existential as its target, so
        // treat as non-concrete to keep them out of the specialized lane.
        Type::Existential { .. } => false,
        Type::Dyn { args, assoc, .. } => {
            args.iter().all(type_is_fully_concrete)
                && assoc.iter().all(|(_, t)| type_is_fully_concrete(t))
        }
        Type::Named { args, .. } => args.iter().all(type_is_fully_concrete),
        // A shape is concrete iff no dim references an unresolved
        // param/var. `?` is concrete — it is a committed runtime dim,
        // not an unsolved metavariable.
        Type::Shape(dims) => dims
            .iter()
            .all(|d| matches!(d, DimArg::Const(ConstArg::Literal(_)) | DimArg::Dynamic)),
        // A refinement is concrete iff its base is — a generic refinement
        // (`NonEmpty[T]`) carries the type param inside `base`.
        Type::Refinement { base, .. } => type_is_fully_concrete(base),
        Type::Tuple(types) => types.iter().all(type_is_fully_concrete),
        // A length that names a `const` parameter is one per instance, as a
        // user type's `const` argument is (B-2026-11-13-80).
        Type::Array { element, size } => {
            type_is_fully_concrete(element) && matches!(size, ConstArg::Literal(_))
        }
        Type::Vector { element, lanes } => {
            type_is_fully_concrete(element) && matches!(lanes, ConstArg::Literal(_))
        }
        Type::Slice { element, .. } => type_is_fully_concrete(element),
        Type::Ref(inner) | Type::MutRef(inner) | Type::Weak(inner) => type_is_fully_concrete(inner),
        Type::Rc(inner) | Type::Arc(inner) => type_is_fully_concrete(inner),
        Type::Pointer { inner, .. } => type_is_fully_concrete(inner),
        Type::Function {
            params,
            return_type,
            ..
        }
        | Type::OnceFunction {
            params,
            return_type,
            ..
        } => params.iter().all(type_is_fully_concrete) && type_is_fully_concrete(return_type),
        Type::Int(_)
        | Type::UInt(_)
        | Type::Float(_)
        | Type::Bool
        | Type::Char
        | Type::Str
        | Type::Unit
        | Type::Never
        | Type::Shared(_)
        | Type::Error => true,
    }
}

/// The hasher a `Map` / `Set` type names when it names none:
/// `SipHash13BuildHasher` (collections.md § Hashing, `H =
/// SipHash13BuildHasher`).
pub fn default_hasher() -> Type {
    Type::Named {
        name: "SipHash13BuildHasher".to_string(),
        args: Vec::new(),
    }
}

/// How many type arguments `name` takes before its hasher: 2 for `Map`, 1
/// for `Set`, `None` for any other type.
pub fn hasher_slot(name: &str) -> Option<usize> {
    match name {
        "Map" => Some(2),
        "Set" => Some(1),
        _ => None,
    }
}

/// `Map` / `Set` argument lists with the hasher written out on both sides,
/// when exactly one of them leaves it off. A type that names no hasher
/// has the default one, so `Map[K, V]` and `Map[K, V, SipHash13BuildHasher]`
/// are one type, and `Map[K, V]` against `Map[K, V, H]` binds `H` to the
/// default (B-2026-10-25-31). `None` when the lists need no padding.
pub fn hasher_padded(name: &str, a: &[Type], b: &[Type]) -> Option<(Vec<Type>, Vec<Type>)> {
    let base = hasher_slot(name)?;
    let pad = |x: &[Type]| {
        let mut x = x.to_vec();
        x.push(default_hasher());
        x
    };
    match (a.len(), b.len()) {
        (n, m) if n == base && m == base + 1 => Some((pad(a), b.to_vec())),
        (n, m) if n == base + 1 && m == base => Some((a.to_vec(), pad(b))),
        _ => None,
    }
}

/// `args` of the type `name` without the hasher a `Map` / `Set` may name
/// last: its element types.
pub fn element_args<'a>(name: &str, args: &'a [Type]) -> &'a [Type] {
    match hasher_slot(name) {
        Some(base) if args.len() == base + 1 => &args[..base],
        _ => args,
    }
}

/// `args` of the type `name` without a last hasher argument that is the
/// default or was never inferred: the arguments of the same type written
/// without one.
pub fn without_default_hasher<'a>(name: &str, args: &'a [Type]) -> &'a [Type] {
    match hasher_slot(name) {
        Some(base) if args.len() == base + 1 && hidden_hasher(&args[base]) => &args[..base],
        _ => args,
    }
}

/// Whether `t` is the default hasher, or a hasher not yet inferred, which
/// a type's display leaves off.
fn hidden_hasher(t: &Type) -> bool {
    matches!(t, Type::TypeVar(_)) || *t == default_hasher()
}

/// `t` with every `Map` / `Set` hasher its display leaves off dropped, at
/// any depth: `Set[i64, ?H]` from `Set.new()` and a written `Set[i64]`
/// compare equal, as they read.
pub fn without_hidden_hashers(t: &Type) -> Type {
    match t {
        Type::Named { name, args } => Type::Named {
            name: name.clone(),
            args: without_default_hasher(name, args)
                .iter()
                .map(without_hidden_hashers)
                .collect(),
        },
        Type::Ref(inner) => Type::Ref(Box::new(without_hidden_hashers(inner))),
        Type::MutRef(inner) => Type::MutRef(Box::new(without_hidden_hashers(inner))),
        Type::Tuple(items) => Type::Tuple(items.iter().map(without_hidden_hashers).collect()),
        other => other.clone(),
    }
}

/// A function type's parameter as the language spells it (D5,
/// design.md § Function types and kinds): a bare argument type borrows,
/// `own T` owns, and `mut ref T` and the slice forms are as they are. A
/// parameter's type holds the mode the other way round, a borrow as
/// `Ref(T)` and an owned one bare, so each is turned back here. A type
/// a borrow reads as a copy of (a scalar, `Str`, a slice, an `Option` of
/// one, ...) stays bare when owned, as D5 leaves it, and keeps a written
/// `ref` (B-2026-12-03-98).
fn fn_param_display(t: &Type) -> String {
    match t {
        Type::Ref(inner) if !reads_as_copy(inner) => type_display(inner),
        Type::Ref(_) | Type::MutRef(_) | Type::Slice { .. } => type_display(t),
        t if reads_as_copy(t) => type_display(t),
        t => format!("own {}", type_display(t)),
    }
}

/// Whether D5 leaves a bare parameter of type `t` bare: a scalar, `Str`,
/// a slice, a counted handle, a function value, or a tuple, array,
/// `Option` or `Result` of those. A `Copy` struct is not known here and
/// prints `own`, which D5 reads as the same type.
fn reads_as_copy(t: &Type) -> bool {
    match t {
        Type::Int(_)
        | Type::UInt(_)
        | Type::Float(_)
        | Type::Bool
        | Type::Char
        | Type::Unit
        | Type::Never
        | Type::Slice { .. }
        | Type::Shared(_)
        | Type::Pointer { .. }
        | Type::TypeVar(_)
        | Type::Function { .. }
        | Type::OnceFunction { .. } => true,
        Type::Named { name, args } => match name.as_str() {
            "Str" | "StringSlice" | "Slice" => true,
            "Option" | "Result" => !args.is_empty() && args.iter().all(reads_as_copy),
            _ => false,
        },
        Type::Tuple(ts) => ts.iter().all(reads_as_copy),
        Type::Array { element, .. } => reads_as_copy(element),
        _ => false,
    }
}

pub fn type_display(ty: &Type) -> String {
    match ty {
        Type::Shape(dims) => {
            let rendered: Vec<String> = dims
                .iter()
                .map(|d| match d {
                    DimArg::Const(ConstArg::Literal(n)) => n.to_string(),
                    DimArg::Const(ConstArg::ConstParam(name)) => name.clone(),
                    DimArg::Const(ConstArg::ConstVar(_)) => "_".to_string(),
                    DimArg::Const(ConstArg::DynamicDim) => "?".to_string(),
                    DimArg::Dynamic => "?".to_string(),
                    DimArg::Splice(name) => format!("...{}", name),
                    DimArg::SpliceVar(_) => "..._".to_string(),
                })
                .collect();
            format!("[{}]", rendered.join(", "))
        }
        Type::Int(s) => match s {
            IntSize::I8 => "i8",
            IntSize::I16 => "i16",
            IntSize::I32 => "i32",
            IntSize::I64 => "i64",
            IntSize::I128 => "i128",
            IntSize::Isize => "isize",
        }
        .to_string(),
        Type::UInt(s) => match s {
            UIntSize::U8 => "u8",
            UIntSize::U16 => "u16",
            UIntSize::U32 => "u32",
            UIntSize::U64 => "u64",
            UIntSize::U128 => "u128",
            UIntSize::Usize => "usize",
        }
        .to_string(),
        Type::Float(s) => match s {
            FloatSize::F16 => "f16",
            FloatSize::BF16 => "bf16",
            FloatSize::F32 => "f32",
            FloatSize::F64 => "f64",
        }
        .to_string(),
        Type::Bool => "bool".to_string(),
        Type::Char => "char".to_string(),
        Type::Str => "String".to_string(),
        Type::Unit => "()".to_string(),
        Type::Never => "Never".to_string(),
        Type::Tuple(types) => {
            let inner: Vec<String> = types.iter().map(type_display).collect();
            // A one-element tuple prints as it is written, `(T,)`.
            if inner.len() == 1 {
                format!("({},)", inner[0])
            } else {
                format!("({})", inner.join(", "))
            }
        }
        Type::Array { element, size } => format!(
            "Array[{}, {}]",
            type_display(element),
            const_arg_display(size)
        ),
        Type::Vector { element, lanes } => format!(
            "Vector[{}, {}]",
            type_display(element),
            const_arg_display(lanes)
        ),
        Type::Slice { element, mutable } => {
            if *mutable {
                format!("mut Slice[{}]", type_display(element))
            } else {
                format!("Slice[{}]", type_display(element))
            }
        }
        Type::Named { name, args } if args.is_empty() => name.clone(),
        Type::Named { name, args } => {
            // Kāra spells generics `[T]`, never `<T>` (design.md; CLAUDE.md's
            // first language rule). Diagnostics are the AI-first wedge's main
            // output, and an author who copies `Vec<i64>` out of one writes a
            // parse error the compiler taught them — so this arm must render
            // what the LANGUAGE accepts, like its Slice/Rc/Arc siblings
            // already did (B-2026-08-17-15).
            // A `Map` / `Set` that names the default hasher displays as
            // the one that names none, which is the same type.
            let inner: Vec<String> = without_default_hasher(name, args)
                .iter()
                .map(named_arg_display)
                .collect();
            format!("{}[{}]", name, inner.join(", "))
        }
        Type::Shared(name) => name.clone(),
        Type::Rc(inner) => format!("Rc[{}]", type_display(inner)),
        Type::Arc(inner) => format!("Arc[{}]", type_display(inner)),
        Type::Function {
            params,
            return_type,
            cross_task,
        } => {
            let p: Vec<String> = params.iter().map(fn_param_display).collect();
            let mark = if cross_task.0 { " + CrossTask" } else { "" };
            if **return_type == Type::Unit {
                format!("Fn({}){mark}", p.join(", "))
            } else {
                format!(
                    "Fn({}) -> {}{mark}",
                    p.join(", "),
                    type_display(return_type)
                )
            }
        }
        Type::OnceFunction {
            params,
            return_type,
            cross_task,
        } => {
            let p: Vec<String> = params.iter().map(fn_param_display).collect();
            let mark = if cross_task.0 { " + CrossTask" } else { "" };
            if **return_type == Type::Unit {
                format!("OnceFn({}){mark}", p.join(", "))
            } else {
                format!(
                    "OnceFn({}) -> {}{mark}",
                    p.join(", "),
                    type_display(return_type)
                )
            }
        }
        Type::Ref(inner) => format!("ref {}", type_display(inner)),
        Type::MutRef(inner) => format!("mut ref {}", type_display(inner)),
        Type::Weak(inner) => format!("weak {}", type_display(inner)),
        Type::Pointer { is_mut, inner } => {
            if *is_mut {
                format!("*mut {}", type_display(inner))
            } else {
                format!("*const {}", type_display(inner))
            }
        }
        Type::TypeParam(name) => name.clone(),
        // An open literal reads as the type it defaults to, as it was
        // typed before literals were variables (B-2026-11-07-3).
        Type::TypeVar(id) => match super::inference::literal_var_kind(*id) {
            Some(super::inference::LiteralKind::Int) => "i64".to_string(),
            Some(super::inference::LiteralKind::Float) => "f64".to_string(),
            None => format!("?T{}", id.0),
        },
        Type::AssocProjection {
            param,
            assoc,
            args,
            receiver_args,
            ..
        } => {
            let recv_str = if receiver_args.is_empty() {
                param.clone()
            } else {
                // Same rule as the `Named` arm (B-2026-08-17-15) — and this
                // one was inconsistent with ITSELF: the projection's own
                // `args` two lines down always rendered `[...]`.
                let inner: Vec<String> = receiver_args.iter().map(type_display).collect();
                format!("{}[{}]", param, inner.join(", "))
            };
            if args.is_empty() {
                format!("{}.{}", recv_str, assoc)
            } else {
                let inner: Vec<String> = args.iter().map(type_display).collect();
                format!("{}.{}[{}]", recv_str, assoc, inner.join(", "))
            }
        }
        Type::Existential {
            trait_name,
            trait_args,
            assoc_bindings,
            ..
        } => {
            // Render the bracket list the user wrote: positional args first,
            // then inline bindings, so a diagnostic names the declared type
            // rather than a truncated `impl Iterator` that matches nothing in
            // the source.
            let mut inner: Vec<String> = trait_args.iter().map(type_display).collect();
            inner.extend(
                assoc_bindings
                    .iter()
                    .map(|(name, ty)| format!("{} = {}", name, type_display(ty))),
            );
            if inner.is_empty() {
                format!("impl {}", trait_name)
            } else {
                format!("impl {}[{}]", trait_name, inner.join(", "))
            }
        }
        Type::Dyn {
            trait_name,
            args,
            assoc,
            cross_task,
            ..
        } => {
            let mut inner: Vec<String> = args.iter().map(type_display).collect();
            inner.extend(
                assoc
                    .iter()
                    .map(|(name, ty)| format!("{} = {}", name, type_display(ty))),
            );
            let mut out = format!("dyn {trait_name}");
            if !inner.is_empty() {
                out.push_str(&format!("[{}]", inner.join(", ")));
            }
            if *cross_task {
                out.push_str(" + CrossTask");
            }
            out
        }
        // Bespoke: print the refinement's nominal name (`Positive`), not
        // the base (`i64`), so diagnostics name the type the user wrote.
        Type::Refinement { name, .. } => name.clone(),
        Type::Error => "<error>".to_string(),
    }
}

/// Replace every `AssocProjection { param: <trait_name>, assoc }` in `ty` with
/// the type an existential's inline binding names for `assoc`.
///
/// The projection reaches this shape from `dispatch_trait_assoc_fn`, which
/// substitutes `Self -> TypeParam(target)` on a trait method's declared
/// return type; for an existential receiver `target` is the TRAIT's name, so
/// the projection reads `Src.Item` and nothing downstream can resolve it (a
/// trait is not a type, so there is no `impl_assoc_types` entry to find).
/// `impl Src[Item = i64]` supplies exactly the missing fact.
///
/// A projection whose `param` is some other name, or whose `assoc` the
/// existential does not bind, is left untouched — the pre-binding behaviour,
/// where the caller must annotate.
///
/// GAT projections (`args` non-empty) are NOT substituted: an inline binding
/// spells one type, not a type constructor, so `Src[Mapped = X]` cannot
/// answer `Src.Mapped[U]`. Those keep their projection and fall through to
/// the existing diagnostics.
pub(super) fn substitute_existential_assoc_bindings(
    ty: &Type,
    trait_name: &str,
    bindings: &[(String, Type)],
) -> Type {
    substitute_assoc_bindings_of(ty, trait_name, None, bindings)
}

/// [`substitute_existential_assoc_bindings`] for the bindings of one trait,
/// `of_trait`: a projection that names another trait's associated type is
/// left alone (`Mul`'s `T.Output` under `T: Add[Output = T]`;
/// B-2026-10-27-18). `None` takes any.
pub(super) fn substitute_assoc_bindings_of(
    ty: &Type,
    trait_name: &str,
    of_trait: Option<&str>,
    bindings: &[(String, Type)],
) -> Type {
    if bindings.is_empty() {
        return ty.clone();
    }
    let go = |t: &Type| substitute_assoc_bindings_of(t, trait_name, of_trait, bindings);
    match ty {
        Type::AssocProjection {
            param,
            assoc,
            args,
            receiver_args,
            trait_name: of,
        } => {
            let same_trait = match (of_trait, of) {
                (Some(want), Some(of)) => want == of,
                _ => true,
            };
            if param == trait_name && args.is_empty() && same_trait {
                if let Some((_, bound)) = bindings.iter().find(|(n, _)| n == assoc) {
                    return bound.clone();
                }
            }
            Type::AssocProjection {
                param: param.clone(),
                assoc: assoc.clone(),
                args: args.iter().map(&go).collect(),
                receiver_args: receiver_args.iter().map(&go).collect(),
                trait_name: of.clone(),
            }
        }
        Type::Tuple(elems) => Type::Tuple(elems.iter().map(&go).collect()),
        Type::Array { element, size } => Type::Array {
            element: Box::new(go(element)),
            size: size.clone(),
        },
        Type::Vector { element, lanes } => Type::Vector {
            element: Box::new(go(element)),
            lanes: lanes.clone(),
        },
        Type::Slice { element, mutable } => Type::Slice {
            element: Box::new(go(element)),
            mutable: *mutable,
        },
        Type::Named { name, args } => Type::Named {
            name: name.clone(),
            args: args.iter().map(&go).collect(),
        },
        Type::Rc(inner) => Type::Rc(Box::new(go(inner))),
        Type::Arc(inner) => Type::Arc(Box::new(go(inner))),
        Type::Ref(inner) => Type::Ref(Box::new(go(inner))),
        Type::MutRef(inner) => Type::MutRef(Box::new(go(inner))),
        Type::Weak(inner) => Type::Weak(Box::new(go(inner))),
        Type::Pointer { is_mut, inner } => Type::Pointer {
            is_mut: *is_mut,
            inner: Box::new(go(inner)),
        },
        Type::Function {
            params,
            return_type,
            cross_task,
        } => Type::Function {
            cross_task: crate::typechecker::types::CrossTaskMark(cross_task.0, cross_task.1),
            params: params.iter().map(&go).collect(),
            return_type: Box::new(go(return_type)),
        },
        Type::OnceFunction {
            params,
            return_type,
            cross_task,
        } => Type::OnceFunction {
            cross_task: crate::typechecker::types::CrossTaskMark(cross_task.0, cross_task.1),
            params: params.iter().map(&go).collect(),
            return_type: Box::new(go(return_type)),
        },
        Type::Refinement { name, base } => Type::Refinement {
            name: name.clone(),
            base: Box::new(go(base)),
        },
        // A NESTED existential carries its own bindings and its own trait, so
        // an outer one's bindings must not reach inside it. Everything else
        // is a leaf with no `Type` children.
        _ => ty.clone(),
    }
}

// ── Type Compatibility ──────────────────────────────────────────

/// True iff `name` is a primitive / prelude type or stdlib module name
/// reachable at scope-0 — used by `resolve_identifier_type`'s variant
/// fallback to skip name-shadow cases like `Json.String(String)` where
/// the variant name collides with the primitive type name. See the
/// comment block at the variant-fallback site.
pub(super) fn is_prelude_type_or_module_name(name: &str) -> bool {
    // A set rather than a scan of the two lists: the typechecker asks this
    // for nearly every identifier and type name it meets.
    static NAMES: std::sync::OnceLock<rustc_hash::FxHashSet<&'static str>> =
        std::sync::OnceLock::new();
    NAMES
        .get_or_init(|| {
            crate::prelude::PRELUDE_PRIMITIVES
                .iter()
                .chain(crate::prelude::PRELUDE_TYPES)
                .copied()
                .collect()
        })
        .contains(name)
}

pub(super) fn is_numeric(ty: &Type) -> bool {
    matches!(ty, Type::Int(_) | Type::UInt(_) | Type::Float(_))
}

/// True for operands `String + String` accepts: a `String` value or a
/// borrow of one (`ref String` / `mut ref String`). Borrows are stripped
/// because both backends materialize the underlying String value for the
/// concat — the interpreter holds a plain `Value::String` for a borrowed
/// param, and codegen auto-loads the pointee before the binop.
pub(super) fn is_string_concat_operand(ty: &Type) -> bool {
    match ty {
        Type::Str => true,
        Type::Ref(inner) | Type::MutRef(inner) => matches!(inner.as_ref(), Type::Str),
        _ => false,
    }
}

pub(super) fn is_integer(ty: &Type) -> bool {
    matches!(ty, Type::Int(_) | Type::UInt(_))
}

/// Width (in bits) and signedness of an integer scalar type, covering the
/// full 8/16/32/64/128 range plus `usize` (modeled at 64, matching the
/// codegen target). `None` for anything that is not a concrete integer.
/// Used by the B-2026-07-09-7 implicit-widening gate, which needs the sign,
/// and by the `char as` cast rule.
pub(super) fn int_signed_width(ty: &Type) -> Option<(u32, bool)> {
    match ty {
        Type::Int(IntSize::I8) => Some((8, true)),
        Type::Int(IntSize::I16) => Some((16, true)),
        Type::Int(IntSize::I32) => Some((32, true)),
        Type::Int(IntSize::I64) => Some((64, true)),
        Type::Int(IntSize::I128) => Some((128, true)),
        Type::UInt(UIntSize::U8) => Some((8, false)),
        Type::UInt(UIntSize::U16) => Some((16, false)),
        Type::UInt(UIntSize::U32) => Some((32, false)),
        Type::UInt(UIntSize::U64) => Some((64, false)),
        Type::UInt(UIntSize::U128) => Some((128, false)),
        Type::UInt(UIntSize::Usize) => Some((64, false)),
        // Pointer-width signed, the mirror of `Usize` above. Without this arm
        // the whole helper answers `None` for `isize`, so
        // `int_coercion_is_widening` says "not widening" and the check-mode
        // gate demands an `as i64` on a coercion that is the identity in both
        // width and signedness — while `usize` -> `u64` passes silently
        // (B-2026-08-21-31).
        Type::Int(IntSize::Isize) => Some((64, true)),
        _ => None,
    }
}

/// Is coercing a value of integer type `from` into integer slot `to`
/// value-preserving for EVERY representable value (i.e. implicit-widening,
/// no `as` required)? The B-2026-07-09-7 rule (design decision (B)):
///   - signed→signed / unsigned→unsigned: widen iff `to` is at least as wide;
///   - unsigned→signed: widen iff `to` is strictly wider (`u8`→`i16` fits,
///     `u8`→`i8` does not — the sign bit steals a value);
///   - signed→unsigned: NEVER implicit (negative values change meaning).
///
/// Equal types are trivially fine. Non-integer types return `false` here;
/// callers gate on both sides being integers first.
///
/// `isize` and `usize` are 32 bits on some targets and 64 on others, so they
/// widen as if they were both (design.md § Mixed-width operands,
/// B-2026-11-08-48): as a source they count 64 bits (`isize` into `i64`,
/// `usize` into `u64`), as a destination 32 (`i32` and `u16` into `isize`,
/// `u32` into `usize`; `i64` and `u32` into `isize` need `as`).
pub(super) fn int_coercion_is_widening(from: &Type, to: &Type) -> bool {
    if from == to {
        return true;
    }
    let to_width = match to {
        Type::Int(IntSize::Isize) => Some((32, true)),
        Type::UInt(UIntSize::Usize) => Some((32, false)),
        other => int_signed_width(other),
    };
    let (Some((fw, fs)), Some((tw, ts))) = (int_signed_width(from), to_width) else {
        return false;
    };
    match (fs, ts) {
        (true, true) | (false, false) => tw >= fw,
        (false, true) => tw > fw,
        (true, false) => false,
    }
}

/// Does a value of numeric type `from` widen implicitly into `to`, by
/// design.md's table (§ Mixed-width operands): integer into integer as
/// [`int_coercion_is_widening`] says, a float into a wider float, and an
/// integer of at most 32 bits into `f64`.
pub(super) fn numeric_widens_into(from: &Type, to: &Type) -> bool {
    match (from, to) {
        (Type::Int(_) | Type::UInt(_), Type::Int(_) | Type::UInt(_)) => {
            int_coercion_is_widening(from, to)
        }
        (Type::Float(_), Type::Float(_)) => {
            matches!((float_width_rank(from), float_width_rank(to)), (Some(f), Some(t)) if f < t)
        }
        (Type::Int(_) | Type::UInt(_), Type::Float(FloatSize::F64)) => {
            matches!(int_signed_width(from), Some((w, _)) if w <= 32)
                && !matches!(
                    from,
                    Type::Int(IntSize::Isize) | Type::UInt(UIntSize::Usize)
                )
        }
        _ => false,
    }
}

/// B-2026-08-14-12 — precision rank of a concrete float type, or `None` for
/// anything that is not one. A STRICTLY smaller rank widens losslessly into a
/// larger one, which is design.md's implicit-widening table for floats
/// (`f16`/`bf16` -> `f32` -> `f64`).
///
/// `f16` and `bf16` share rank 0 deliberately: both widen into `f32` for free,
/// but NEITHER widens into the other — `bf16` spends four mantissa bits to buy
/// `f32`'s exponent range, so each can represent values the other cannot.
/// Sharing a rank means a coercion between them is never mistaken for a
/// widening; the caller's `source != target` guard is what admits the identity
/// case, so equal rank alone never waves a conversion through.
pub(super) fn float_width_rank(t: &Type) -> Option<u8> {
    match t {
        Type::Float(FloatSize::F16) | Type::Float(FloatSize::BF16) => Some(0),
        Type::Float(FloatSize::F32) => Some(1),
        Type::Float(FloatSize::F64) => Some(2),
        _ => None,
    }
}

/// Map a typechecked receiver type to the receiver-name segment used in the
/// `Type.method` keys of `EffectCheckResult.{inferred,declared}_effects`
/// (and therefore in `Program.callee_effectful`). Returns `None` for
/// shapes that don't carry method dispatch in v1 (function types, type
/// variables, `Type::Error`, etc.). Used by `infer_method_call` to
/// populate `method_callee_types`, which feeds the par-branch cancel-check
/// narrowing.
pub(super) fn method_callee_type_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Named { name, .. } => Some(name.clone()),
        // A `shared struct` / `shared enum` (or `par`) receiver is a real
        // `Type.method` call site — its RC-pointer value carries the same
        // inherent/impl methods a value receiver does. Without this arm the
        // `method_callee_types` side-table skips every shared-receiver call, so
        // codegen's `dispatch_key` is `None` for them — which broke fresh-temp
        // shared method dispatch (`make_shared().m()`) until this was added.
        Type::Shared(name) => Some(name.clone()),
        Type::Str => Some("String".to_string()),
        Type::Slice { .. } => Some("Slice".to_string()),
        Type::Array { .. } => Some("Array".to_string()),
        Type::Vector { .. } => Some("Vector".to_string()),
        Type::Bool => Some("bool".to_string()),
        Type::Char => Some("char".to_string()),
        Type::Int(IntSize::I8) => Some("i8".to_string()),
        Type::Int(IntSize::I16) => Some("i16".to_string()),
        Type::Int(IntSize::I32) => Some("i32".to_string()),
        Type::Int(IntSize::I64) => Some("i64".to_string()),
        // B-2026-08-19-19: the 128-bit arms were missing from this otherwise
        // per-width list, and the `_ => None` fallthrough made the omission
        // invisible to the compiler. The immediate consequence was in
        // `record_pattern_inner_type`, whose scalar arm returns early when this
        // yields `None` — so an `Option[i128]` payload binding got NO
        // `pattern_binding_types` entry, codegen could not see the binding was
        // 128 bits wide, and `Some(x) => println(x)` bound only the low word.
        Type::Int(IntSize::I128) => Some("i128".to_string()),
        Type::UInt(UIntSize::U8) => Some("u8".to_string()),
        Type::UInt(UIntSize::U16) => Some("u16".to_string()),
        Type::UInt(UIntSize::U32) => Some("u32".to_string()),
        Type::UInt(UIntSize::U64) => Some("u64".to_string()),
        Type::UInt(UIntSize::U128) => Some("u128".to_string()),
        Type::UInt(UIntSize::Usize) => Some("usize".to_string()),
        Type::Int(IntSize::Isize) => Some("isize".to_string()),
        // B-2026-08-30-25: the NARROW float arms were missing, the third
        // instance of the omission the `i128`/`u128` comment above records and
        // the second with this exact consequence. `f16`/`bf16` fell to
        // `_ => None`, the `if let Some(prim)` guard in `method_user_impl.rs`
        // skipped the whole existence check, and the receiver dropped onto the
        // silent-poison fall-through — so `karac check` printed "All checks
        // passed." for `let s: String = a.completely_bogus();` on an `f16`,
        // then the program died in the backend with a message telling the
        // author they had found a COMPILER bug. `Type::Error` is universally
        // assignable, so the same invented call also unified with `String` at
        // one use site and `Vec[i64]` at the next.
        //
        // The real float methods are unaffected: `sqrt`/`floor`/`abs`/… are
        // intercepted structurally on `Type::Float(_)` in `method_numeric.rs`
        // well before this lookup, so the name that reaches here is one nothing
        // recognises — which is exactly what should be rejected.
        Type::Float(FloatSize::F16) => Some("f16".to_string()),
        Type::Float(FloatSize::BF16) => Some("bf16".to_string()),
        Type::Float(FloatSize::F32) => Some("f32".to_string()),
        Type::Float(FloatSize::F64) => Some("f64".to_string()),
        Type::Ref(inner) | Type::MutRef(inner) | Type::Weak(inner) => {
            method_callee_type_name(inner)
        }
        _ => None,
    }
}

/// Resolve the `Item` type of an iterable receiver — the element yielded by
/// `next()` after `iter()` / `into_iter()`. Returns `None` if `ty` is not an
/// iterable collection. `Map[K, V]` yields `(K, V)` tuples per design.md
/// § Iteration; `Vec`, `Set`, `SortedSet`, `Array`, `Slice` yield `T`.
/// `ref` / `mut ref` borrows are unwrapped transparently.
pub(super) fn iterator_item_type_for(ty: &Type) -> Option<Type> {
    match ty {
        Type::Array { element, .. } => Some((**element).clone()),
        Type::Slice { element, .. } => Some((**element).clone()),
        Type::Named { name, args } => match (name.as_str(), element_args(name, args)) {
            ("Vec" | "Set" | "SortedSet" | "VecDeque", [e]) => Some(e.clone()),
            ("Map" | "SortedMap", [k, v]) => Some(Type::Tuple(vec![k.clone(), v.clone()])),
            // `Range` / `RangeInclusive` are Iterators — `(0..n).iter()` is
            // a redundant pass-through that yields the bound element type.
            ("Range" | "RangeInclusive", [e]) => Some(e.clone()),
            _ => None,
        },
        Type::Ref(inner) | Type::MutRef(inner) => iterator_item_type_for(inner),
        _ => None,
    }
}

/// Return the `Self` type for `clone()` on stdlib collection types, or
/// None if the receiver isn't a Clone-bearing collection. Used by the
/// `clone()` arm in `infer_method_call` so any `ref`/`mut ref` borrow of
/// a collection still resolves to the underlying owned type. See the
/// `Clone trait surface for collections` bullet in
/// `phase-8-stdlib-floor.md`.
///
/// Element-type `T: Clone` bound checking rides the existing trait-bound
/// machinery — primitives, `String`, and stdlib collection types satisfy
/// `Clone` trivially; user structs without `#[derive(Clone)]` would be
/// rejected at the bound-resolution layer when that lands.
pub(super) fn clone_self_type_for(ty: &Type) -> Option<Type> {
    match ty {
        Type::Str => Some(Type::Str),
        Type::Array { .. } => Some(ty.clone()),
        Type::Vector { .. } => Some(ty.clone()),
        Type::Named { name, args: _ } => match name.as_str() {
            "Vec" | "Set" | "SortedSet" | "VecDeque" | "Map" | "SortedMap" | "TreeMap" => {
                Some(ty.clone())
            }
            _ => None,
        },
        Type::Ref(inner) | Type::MutRef(inner) => clone_self_type_for(inner),
        _ => None,
    }
}

/// Walk `ty` looking for any `Type::TypeParam` or `Type::AssocProjection` node.
/// Used by `infer_call` to decide whether a callee signature needs ad-hoc
/// generic instantiation.
pub(super) fn contains_type_param(ty: &Type) -> bool {
    match ty {
        Type::TypeParam(_) | Type::AssocProjection { .. } => true,
        Type::Tuple(elems) => elems.iter().any(contains_type_param),
        // Const generics slice 3b: a `ConstArg::ConstParam` in
        // `Type::Array.size` is also a "generic dependency" — the
        // call-site inference solver needs to fire so the const-param
        // gets resolved. Pre-3b this returned false for
        // `Array[i64, ConstParam(N)]` and the generic-call path was
        // skipped entirely; post-3b we check the size too.
        Type::Array { element, size } => {
            contains_type_param(element) || matches!(size, ConstArg::ConstParam(_))
        }
        Type::Vector { element, lanes } => {
            contains_type_param(element) || matches!(lanes, ConstArg::ConstParam(_))
        }
        Type::Slice { element, .. } => contains_type_param(element),
        // Phase 11 Q1: a dim param or splice inside a shape is a generic
        // dependency exactly like Array's const-param size — the
        // call-site solver must fire so dims get resolved.
        Type::Shape(dims) => dims.iter().any(|d| {
            matches!(
                d,
                DimArg::Const(ConstArg::ConstParam(_)) | DimArg::Splice(_) | DimArg::SpliceVar(_)
            )
        }),
        Type::Ref(inner) | Type::MutRef(inner) | Type::Weak(inner) => contains_type_param(inner),
        Type::Pointer { inner, .. } => contains_type_param(inner),
        Type::Refinement { base, .. } => contains_type_param(base),
        Type::Named { args, .. } => args.iter().any(contains_type_param),
        Type::Function {
            params,
            return_type,
            ..
        }
        | Type::OnceFunction {
            params,
            return_type,
            ..
        } => params.iter().any(contains_type_param) || contains_type_param(return_type),
        Type::Dyn { args, assoc, .. } => {
            args.iter().any(contains_type_param)
                || assoc.iter().any(|(_, t)| contains_type_param(t))
        }
        _ => false,
    }
}

/// Directional subsumption: can a value of type `sub_ty` be used where
/// `super_ty` is expected? Used by `check_assignable` (item 131 sub-step 3).
///
/// Differs from `types_compatible` in two ways:
///   1. **Function-type variance** — params are contravariant
///      (`is_subtype(b_p, s_p)` per pair) and return is covariant
///      (`is_subtype(s_r, b_r)`). For Kāra v1 with no user-declared
///      subtyping, this is observationally equivalent to the symmetric
///      check on the body — the variance plumbing is foundational for
///      future subtyping (refinement narrowing, declarable trait variance).
///   2. **`Fn → OnceFn` upward subtyping** — a `Type::Function` value
///      satisfies a `Type::OnceFunction` slot (callable-once is a weaker
///      contract than repeatedly-callable). The reverse direction is
///      rejected here and produces the focused E0235 (`OnceFnIntoFnSlot`)
///      diagnostic via `check_assignable`'s `is_once_into_fn_shape` arm.
///
/// Borrow forms (`Ref`/`MutRef`) recurse through `is_subtype` so the
/// function-arm subsumption applies under references too. Everything
/// else delegates to `types_compatible`; deep variance on nested
/// compound types (`Vec[Fn(...)]` → `Vec[OnceFn(...)]`, tuple element
/// subsumption) is intentionally out of scope until Kāra introduces
/// declarable variance for user-defined generics.
///
/// Effect-set variance (the third leg of design.md § Type Inference's
/// subsumption rule) is deferred until phase-3 lands effect variables
/// on `Type::Function` — the type lacks an effect-set field today.
pub(super) fn is_subtype(super_ty: &Type, sub_ty: &Type) -> bool {
    if super_ty == sub_ty {
        return true;
    }
    match (super_ty, sub_ty) {
        (
            Type::Function {
                params: sp,
                return_type: sr,
                ..
            },
            Type::Function {
                params: bp,
                return_type: br,
                ..
            },
        )
        | (
            Type::OnceFunction {
                params: sp,
                return_type: sr,
                ..
            },
            Type::OnceFunction {
                params: bp,
                return_type: br,
                ..
            },
        )
        | (
            Type::OnceFunction {
                params: sp,
                return_type: sr,
                ..
            },
            Type::Function {
                params: bp,
                return_type: br,
                ..
            },
        ) => {
            sp.len() == bp.len()
                && sp.iter().zip(bp.iter()).all(|(s, b)| is_subtype(b, s))
                && is_subtype(sr, br)
        }
        // `ref T` target is covariant; `mut ref T` is invariant in `T`
        // (design.md § Variance — load-bearing soundness pin): the
        // refinement-base widening is rejected in both directions, so
        // the MutRef arm demands mutual subtyping.
        (Type::Ref(s), Type::Ref(b)) => is_subtype(s, b),
        // One refinement on both sides, as in `types_compatible`.
        (Type::Refinement { name: sn, base: sb }, Type::Refinement { name: bn, base: bb })
            if sn == bn =>
        {
            is_subtype(sb, bb)
        }
        // A `mut ref T` reborrows down to a read-only `ref U` view: sound and
        // covariant in the pointee *exactly like* the `Ref → Ref` arm above,
        // because the destination `ref` cannot write through the borrow — so
        // pointee widening is safe here, unlike the invariant `MutRef → MutRef`
        // arm below (which must reject refinement-base widening in both
        // directions because the callee writes through it). This is the
        // `&mut T → &T` reborrow. Without it, passing a `mut ref` binding to a
        // `ref` parameter is accepted by the interpreter (`karac run`, a
        // warning) but rejected by `karac build` — the run/build divergence
        // tracked as B-2026-06-17-4.
        (Type::Ref(s), Type::MutRef(b)) => is_subtype(s, b),
        (Type::MutRef(s), Type::MutRef(b)) => {
            is_subtype(s, b) && is_subtype(b, s) && !never_against_a_type(s, b)
        }
        // Owned-to-ref coercion: a `ref T` slot accepts an owned `T` value.
        // design.md Feature 4 Part 3 § Explicit ref for Borrow Returns — the
        // borrow source is inferred from context (function-return tail, call
        // arg, field init, let RHS) and the ownership checker handles the
        // borrow-not-consume semantics via the slot's declared mode. The
        // reverse (`ref T` → owned `T`) requires explicit deref and is not
        // accepted here.
        (Type::Ref(inner), sub) if !matches!(sub, Type::Ref(_) | Type::MutRef(_)) => {
            is_subtype(inner, sub)
        }
        // Owned-to-mut-ref coercion (slice 8ag): a `mut ref T` slot
        // accepts an owned `T` source at call boundaries. The `mut`
        // marker is enforced separately by `check_call_site_marker`;
        // is_subtype / types_compatible are type-level only, mirroring
        // the existing `mut Slice[T]` ↔ owned `Vec[T]` / `Array[T, N]`
        // coercion pattern in `types_compatible`. The `Ref` exclusion
        // blocks `ref T → mut ref T` (loss-of-mutability would be
        // wrong); the identity `MutRef → MutRef` case is handled by
        // the dedicated arm above.
        // Invariant like the MutRef↔MutRef arm: the callee writes
        // through the borrow into the caller's owned binding, so a
        // widened slot could store a refinement-violating value.
        (Type::MutRef(inner), sub) if !matches!(sub, Type::Ref(_) | Type::MutRef(_)) => {
            is_subtype(inner, sub) && is_subtype(sub, inner) && !never_against_a_type(inner, sub)
        }
        _ => types_compatible(super_ty, sub_ty),
    }
}

/// LB3 — labeled-block LUB inference helper.
///
/// Compute the labeled-block expression's type by joining the tail
/// expression's type with each `break label expr` value-type collected
/// during body inference. Rules:
/// - `Type::Never` is the unit element: a `break label expr` after which
///   control cannot fall through (or vice versa) doesn't constrain the
///   block type.
/// - `Type::Error` propagates (any error participating in the LUB poisons
///   the result so cascading errors don't fire).
/// - All non-`Never` participants must be pairwise `types_compatible`;
///   otherwise the block type collapses to `Type::Error`. Diagnosing the
///   actual mismatch is left to the surrounding context (the
///   labeled-block expression participates as an operand and the parent
///   site emits the focused diagnostic).
///
/// The helper is deliberately conservative — it does not perform unification
/// across type metavariables. The current `if`-arm joining path uses the
/// same one-shot `types_compatible` check, so this is consistent with the
/// rest of the typechecker. A more aggressive `lub_n` over metavariables
/// is a future refactor (out-of-scope for this slice).
pub(super) fn lub_block_type(tail: Type, breaks: &[Type]) -> Type {
    // Pick the first non-Never as the candidate.
    let mut candidate: Option<Type> = if tail != Type::Never {
        Some(tail.clone())
    } else {
        None
    };
    for b in breaks {
        if *b == Type::Never {
            continue;
        }
        if *b == Type::Error {
            return Type::Error;
        }
        match &candidate {
            None => candidate = Some(b.clone()),
            Some(c) => {
                if *c == Type::Error {
                    return Type::Error;
                }
                if !types_compatible(c, b) {
                    return Type::Error;
                }
            }
        }
    }
    candidate.unwrap_or(tail)
}

/// GAT slice 8c — detect the "one-sided projection vs concrete with
/// the projection still unresolvable" shape after both sides have
/// been routed through `resolve_assoc_projections`. The
/// `types_compatible_with_projections` /
/// `is_subtype_with_projections` wrappers use this as a permissive
/// short-circuit: if either side is still a projection AND the other
/// is anything else (including a structurally-different projection),
/// the wrapper returns `true` rather than firing a spurious
/// diagnostic on a generic function body's return / arg position
/// where the projection's eventual binding depends on the caller's
/// type-param choice. Two structurally identical projections fall
/// through to the regular structural check below (which accepts
/// them) — the unresolvable-fallback only triggers on the mixed
/// shape. The strict negative path fires at the call site where the
/// projection's receiver is bound to a concrete type and the
/// impl-table lookup succeeds; the resolved RHS then unifies via
/// the regular structural arm.
pub(super) fn projection_unresolvable_with(a: &Type, b: &Type) -> bool {
    match (a, b) {
        (Type::AssocProjection { .. }, Type::AssocProjection { .. }) => false,
        (Type::AssocProjection { .. }, _) | (_, Type::AssocProjection { .. }) => true,
        _ => false,
    }
}

/// The identity of a numeric type inside a compound: `(kind, bit width)`,
/// where kind is 0 for a signed integer, 1 for an unsigned one and 2 for a
/// float. `None` for anything non-numeric.
///
/// Two concrete numeric types nested in a generic argument or a tuple element
/// must be the SAME type. A width difference reinterprets the buffer
/// (`Vec[i64]` vs `Vec[u16]` differ in stride, B-2026-08-05-19), and a sign
/// difference is a conversion that can lose information, which design.md §1
/// (Type safety) allows only through `as`; the scalar narrowing gate already
/// refuses `let y: u64 = x` for `x: i64`, and the MIR builder takes
/// `Option[i64]` and `Option[u64]` for distinct types (B-2026-10-23-12).
fn numeric_layout_key(t: &Type) -> Option<(u8, u16)> {
    match t {
        Type::Int(s) => Some((
            0,
            match s {
                IntSize::I8 => 8,
                IntSize::I16 => 16,
                IntSize::I32 => 32,
                IntSize::I64 => 64,
                IntSize::I128 => 128,
                // Pointer-width, a width of its own (see `Usize` below).
                IntSize::Isize => 1,
            },
        )),
        Type::UInt(s) => Some((
            1,
            match s {
                UIntSize::U8 => 8,
                UIntSize::U16 => 16,
                UIntSize::U32 => 32,
                UIntSize::U64 => 64,
                UIntSize::U128 => 128,
                // Pointer-width; treated as its own key so `Vec[usize]` is not
                // silently interchangeable with `Vec[u64]` on a 64-bit target
                // (they are the same width there, but the equivalence is
                // target-dependent and this table is not).
                UIntSize::Usize => 1,
            },
        )),
        Type::Float(s) => Some((
            2,
            match s {
                FloatSize::F16 => 16,
                FloatSize::BF16 => 17, // distinct key: same width as f16, different layout
                FloatSize::F32 => 32,
                FloatSize::F64 => 64,
            },
        )),
        _ => None,
    }
}

/// False when `a` and `b` are both concrete numeric types and not the same
/// one: the rule for a generic argument or a tuple element. A tuple or an
/// array holds its parts in place too, so the rule reaches into them:
/// `Vec[(i64, i64)]` is not a `Vec[(i64, u64)]` (B-2026-11-08-89).
pub(super) fn numeric_args_agree(a: &Type, b: &Type) -> bool {
    match (a, b) {
        (Type::Tuple(xs), Type::Tuple(ys)) if xs.len() == ys.len() => {
            xs.iter().zip(ys).all(|(x, y)| numeric_args_agree(x, y))
        }
        (Type::Array { element: x, .. }, Type::Array { element: y, .. }) => {
            numeric_args_agree(x, y)
        }
        _ => match (numeric_layout_key(a), numeric_layout_key(b)) {
            (Some(ka), Some(kb)) => ka == kb,
            _ => true,
        },
    }
}

/// Generic-argument compatibility under a slot's declared variance
/// (design.md § Variance > per-type variance). The invariant form is
/// *mutual* compatibility rather than structural equality so the
/// symmetric permissive arms of `types_compatible` (TypeParam
/// wildcards, integer-width compat, Never/Error) keep working during
/// inference, while one-directional widenings (refined→base) are
/// rejected.
pub(super) fn generic_arg_compatible(variance: crate::ast::Variance, a: &Type, b: &Type) -> bool {
    // B-2026-08-05-19 — two CONCRETE numeric arguments are INVARIANT, whatever
    // the slot's declared variance says. `types_compatible` deliberately treats
    // any int/uint/float pair as compatible, which is the right rule for a
    // VALUE flowing into a slot (an `i64` into an `f64` parameter). In generic
    // ARGUMENT position it is unsound: `Vec[i64]` and `Vec[u16]` have different
    // physical layouts, so accepting one for the other hands the callee a
    // buffer it reinterprets — `sum_u16(x)` over a `Vec[i64]` read the four
    // little-endian u16 lanes of the first element and returned 1 instead of
    // 10, with `karac check` reporting no diagnostic at all. The reverse
    // direction (`Vec[u16]` into `ref Vec[i64]`) reads 4x PAST the allocation.
    //
    // Sited here rather than in `types_compatible` so the value-level rule is
    // untouched, and above the variance match so a covariant slot cannot let it
    // through either. Uninstantiated type parameters are NOT numeric, so the
    // permissive `TypeParam` arm this function relies on for generic library
    // code (`fn last[T](v: Vec[T]) -> Option[T]`) keeps working unchanged.
    if !numeric_args_agree(a, b) {
        return false;
    }
    match variance {
        crate::ast::Variance::Covariant => types_compatible(a, b),
        crate::ast::Variance::Contravariant => types_compatible(b, a),
        crate::ast::Variance::Invariant => {
            types_compatible(a, b) && types_compatible(b, a) && !never_against_a_type(a, b)
        }
    }
}

/// Whether `a` and `b` hold `Never` in one place where the other holds a
/// type (B-2026-11-19-67). `Never ≤ T` is a rule about a VALUE: it holds at
/// the top of a covariant position, never under an invariant one, so a
/// `Vec[Never]` is not a `Vec[i64]` and an `Option[Never]` is not the
/// `Option[i64]` a `mut ref` parameter writes through (design.md § Subtyping
/// and variance). `types_compatible`'s symmetric `Never` arm cannot tell the
/// two apart; this walk is the invariant slot's half. An unsolved part (a
/// type variable or parameter) and `Error` decide nothing.
fn never_against_a_type(a: &Type, b: &Type) -> bool {
    let open = |t: &Type| {
        matches!(
            t,
            Type::Never | Type::Error | Type::TypeVar(_) | Type::TypeParam(_)
        )
    };
    match (a, b) {
        (Type::Never, t) | (t, Type::Never) => !open(t),
        (Type::Named { name: x, args: xs }, Type::Named { name: y, args: ys }) => {
            x == y
                && xs.len() == ys.len()
                && xs.iter().zip(ys).any(|(x, y)| never_against_a_type(x, y))
        }
        (Type::Tuple(xs), Type::Tuple(ys)) => {
            xs.len() == ys.len() && xs.iter().zip(ys).any(|(x, y)| never_against_a_type(x, y))
        }
        (Type::Array { element: x, .. }, Type::Array { element: y, .. })
        | (Type::Slice { element: x, .. }, Type::Slice { element: y, .. })
        | (Type::Ref(x), Type::Ref(y))
        | (Type::MutRef(x), Type::MutRef(y))
        | (Type::Rc(x), Type::Rc(y))
        | (Type::Arc(x), Type::Arc(y)) => never_against_a_type(x, y),
        _ => false,
    }
}

pub(super) fn types_compatible(a: &Type, b: &Type) -> bool {
    if a == b {
        return true;
    }
    match (a, b) {
        (Type::Error, _) | (_, Type::Error) => true,
        (Type::Never, _) | (_, Type::Never) => true,
        // `impl Trait` slice 3 — two existentials unify only when they
        // come from the same declaration site (matched `origin` SpanKey).
        // Same-origin guarantees same witness; different origins are two
        // independent existentials even when the named trait matches. A
        // one-sided existential against a non-existential is rejected
        // here as the structural rule — the trait-surface compatibility
        // (concrete witness satisfies the trait bound) lives in
        // `check_assignable` / `type_satisfies_bound`, where the impl
        // table is reachable through `&TypeChecker`.
        (
            Type::Existential {
                origin: a_origin, ..
            },
            Type::Existential {
                origin: b_origin, ..
            },
        ) => a_origin == b_origin,
        // A type parameter is as permissive toward an existential as toward
        // any other type (the wildcard below): a closure returning an
        // `impl Iterator` fills `flat_map`'s `OutV` (B-2026-10-20-35).
        (Type::TypeParam(_), Type::Existential { .. })
        | (Type::Existential { .. }, Type::TypeParam(_)) => true,
        (Type::Existential { .. }, _) | (_, Type::Existential { .. }) => false,
        // Two `dyn` types of one trait agree part by part. A coercion into a
        // `dyn` type is `check_assignable`'s (`dyn_coercion`), never this
        // structural rule's.
        (
            Type::Dyn {
                trait_name: at,
                args: aa,
                assoc: ab,
                cross_task: ac,
                ..
            },
            Type::Dyn {
                trait_name: bt,
                args: ba,
                assoc: bb,
                cross_task: bc,
                ..
            },
        ) => {
            at == bt
                && ac == bc
                && aa.len() == ba.len()
                && ab.len() == bb.len()
                && aa.iter().zip(ba).all(|(x, y)| types_compatible(x, y))
                && ab
                    .iter()
                    .zip(bb)
                    .all(|((n, x), (m, y))| n == m && types_compatible(x, y))
        }
        (Type::TypeParam(_), Type::Dyn { .. }) | (Type::Dyn { .. }, Type::TypeParam(_)) => true,
        (Type::Dyn { .. }, _) | (_, Type::Dyn { .. }) => false,
        // A borrow of a type param (`ref T` / `mut ref T`) is NOT the owned
        // type param it stands for — the permissive TypeParam wildcard below
        // must not equate them. Without this, a generic `.first()` / `.last()`
        // / `.get()` accessor (typed `Option[ref T]`, design.md Feature 4
        // Part 3) satisfies a declared owned `Option[T]` return, so a generic
        // `fn last[T](v: Vec[T]) -> Option[T] { v.last() }` typechecks — while
        // its concrete `Option[ref String]` vs `Option[String]` twin is already
        // correctly rejected (neither side is a TypeParam) — and then
        // miscompiles: codegen returns the element BORROW aliasing the owned
        // container, which the container's scope-exit drop and the returned
        // `Option` both free (double-free, masked at -O2 but live under
        // `karac run` / -O0). B-2026-07-18-31. Restricted to a param-WRAPPING
        // borrow (`ref <param>`) so a genuinely-concrete `ref String` unifying
        // with an unconstrained arg param (`fn f[U](x: U)`) is unaffected.
        (Type::Ref(inner), Type::TypeParam(_)) | (Type::MutRef(inner), Type::TypeParam(_))
            if matches!(inner.as_ref(), Type::TypeParam(_)) =>
        {
            false
        }
        (Type::TypeParam(_), Type::Ref(inner)) | (Type::TypeParam(_), Type::MutRef(inner))
            if matches!(inner.as_ref(), Type::TypeParam(_)) =>
        {
            false
        }
        // Unresolved type parameters and associated type projections are
        // treated as permissive — they appear when a generic enum constructor
        // leaves an argument unconstrained (e.g. `let x: Option[i64] = None`
        // — the `None` arm has no value from which to solve `T`). Equivalent
        // to the `TypeVar` handling below.
        (Type::TypeParam(_), _) | (_, Type::TypeParam(_)) => true,
        // GAT slice 8c — `AssocProjection` arm tightened to structural
        // equality only. Pre-slice-8c the arm was wildcard-permissive
        // (`(AssocProjection, _) | (_, AssocProjection) => true`), so
        // an unresolved projection would unify with any RHS — masking
        // legitimate mismatches whenever a projection survived the
        // resolution step. The slice 8c rule:
        //   - Two `AssocProjection` nodes match iff their `param`,
        //     `assoc`, `args`, and `receiver_args` all structurally
        //     match (component-wise `types_compatible`).
        //   - A one-sided projection against any non-projection /
        //     non-error / non-never type falls through to `false`.
        // Callers with access to `&TypeChecker` should route through
        // `types_compatible_with_projections` (in `typechecker.rs`) to
        // get the projection-aware resolution behaviour before this
        // structural check fires — that wrapper resolves projections
        // through `impl_assoc_types` first, then falls through here.
        // This function stays pure (no `&TypeChecker`) so it can be
        // Phase 11 Q1: shape-vs-shape compatibility. `?` matches any
        // dim (committed-at-runtime); unresolved dim params / vars and
        // splices are permissive (mirroring the TypeParam wildcard rule
        // above) — concrete-vs-concrete dims must agree.
        (Type::Shape(xd), Type::Shape(yd)) => {
            let has_splice = |dims: &[DimArg]| {
                dims.iter()
                    .any(|d| matches!(d, DimArg::Splice(_) | DimArg::SpliceVar(_)))
            };
            if has_splice(xd) || has_splice(yd) {
                // Splices bind arbitrary-length middles — defer to the
                // unifier's split; structurally permissive here.
                true
            } else {
                xd.len() == yd.len()
                    && xd.iter().zip(yd.iter()).all(|(x, y)| match (x, y) {
                        (DimArg::Dynamic, _) | (_, DimArg::Dynamic) => true,
                        (DimArg::Const(cx), DimArg::Const(cy)) => match (cx, cy) {
                            (ConstArg::Literal(a), ConstArg::Literal(b)) => a == b,
                            // Unresolved params / metavars are wildcards
                            // at the compatibility layer.
                            _ => true,
                        },
                        _ => true,
                    })
            }
        }
        // called from `inference.rs::unify_types`, `lub_block_type`,
        // and the slice/array coercion arms below.
        (
            Type::AssocProjection {
                param: ap,
                assoc: aa,
                args: aas,
                receiver_args: ar,
                trait_name: at,
            },
            Type::AssocProjection {
                param: bp,
                assoc: ba,
                args: bas,
                receiver_args: br,
                trait_name: bt,
            },
        ) => {
            ap == bp
                && aa == ba
                && (at.is_none() || bt.is_none() || at == bt)
                && aas.len() == bas.len()
                && aas
                    .iter()
                    .zip(bas.iter())
                    .all(|(x, y)| types_compatible(x, y))
                && ar.len() == br.len()
                && ar
                    .iter()
                    .zip(br.iter())
                    .all(|(x, y)| types_compatible(x, y))
        }
        (Type::AssocProjection { .. }, _) | (_, Type::AssocProjection { .. }) => false,
        // Pragmatic: integer literals (i64) compatible with any int/uint
        (Type::Int(_), Type::Int(_)) => true,
        (Type::UInt(_), Type::UInt(_)) => true,
        (Type::Int(_), Type::UInt(_)) | (Type::UInt(_), Type::Int(_)) => true,
        (Type::Float(_), Type::Float(_)) => true,
        // Implicit widening: int/uint ↔ float (pragmatic, bidirectional for compatibility checks)
        (Type::Int(_), Type::Float(_)) | (Type::Float(_), Type::Int(_)) => true,
        (Type::UInt(_), Type::Float(_)) | (Type::Float(_), Type::UInt(_)) => true,
        (Type::Tuple(a_types), Type::Tuple(b_types)) => {
            a_types.len() == b_types.len()
                && a_types
                    .iter()
                    .zip(b_types.iter())
                    .all(|(a, b)| types_compatible(a, b))
        }
        // Named types: generic-argument compatibility is governed by
        // the type's per-slot variance declaration (design.md §
        // Variance; `prelude::STDLIB_VARIANCE`). `+T` slots accept the
        // refinement-to-base widening directionally (`Iterator[Positive]`
        // → `Iterator[i32]`); `=T` slots — every parameter of every
        // user type, and the conservative stdlib default — demand
        // mutual compatibility, which rejects one-directional widening
        // (`Vec[Positive]` does NOT widen to `Vec[i32]`) while keeping
        // the symmetric permissive arms (TypeParam wildcards, integer
        // compat, Never/Error) intact; `-T` slots flip the direction.
        (
            Type::Named {
                name: a_name,
                args: a_args,
            },
            Type::Named {
                name: b_name,
                args: b_args,
            },
        ) => {
            let variances = crate::prelude::stdlib_variance(a_name);
            let padded = (a_name == b_name)
                .then(|| hasher_padded(a_name, a_args, b_args))
                .flatten();
            let (a_args, b_args) = match &padded {
                Some((a, b)) => (a, b),
                None => (a_args, b_args),
            };
            a_name == b_name
                && a_args.len() == b_args.len()
                && a_args
                    .iter()
                    .zip(b_args.iter())
                    .enumerate()
                    .all(|(i, (a, b))| {
                        let slot = variances
                            .and_then(|v| v.get(i).copied())
                            .unwrap_or(crate::ast::Variance::Invariant);
                        // EVERY generic, with no carve-out. `Box[i32]` and
                        // `Box[i64]` differ in layout exactly as `Vec` does, and
                        // the reported hole explicitly included a user generic
                        // struct (`Holder[u16] <- Holder[i64]`), so an allowlist
                        // could never have closed it. The two exemptions this
                        // arm used to carry are both gone: user generics work
                        // now that a generic call seeds its params from the
                        // expected type (B-2026-08-05-19), and `Tensor` works
                        // now that `Tensor.from` adopts its element type from
                        // the expectation instead of from its first literal leaf
                        // (B-2026-08-05-26).
                        generic_arg_compatible(slot, a, b)
                    })
        }
        // `ref T` target is covariant; `mut ref T` is invariant in `T`
        // — the load-bearing soundness pin (design.md § Variance):
        // refinement-base widening (`mut ref Positive` → `mut ref i32`)
        // is rejected in both directions.
        (Type::Ref(a), Type::Ref(b)) => types_compatible(a, b),
        (Type::MutRef(a), Type::MutRef(b)) => {
            generic_arg_compatible(crate::ast::Variance::Invariant, a, b)
        }
        // Owned-to-mut-ref coercion (slice 8ag): a `mut ref T` slot
        // accepts an owned source at call boundaries. The `mut` marker
        // is enforced separately by `check_call_site_marker`;
        // types_compatible is type-level only, mirroring the existing
        // `mut Slice[T]` ↔ owned `Vec[T]` / `Array[T, N]` coercion
        // pattern below. The `Ref`/`MutRef` exclusion blocks the cross-
        // mutability case (`ref T` → `mut ref T`). Invariant like the
        // MutRef↔MutRef arm above: the callee writes through the borrow
        // into the caller's owned binding, so refinement-base widening
        // (owned `Positive` source → `mut ref i64` slot) would let the
        // callee store a refinement-violating value.
        (Type::MutRef(a), sub) if !matches!(sub, Type::Ref(_) | Type::MutRef(_)) => {
            generic_arg_compatible(crate::ast::Variance::Invariant, a, sub)
        }
        // Raw pointers — sibling to the `Ref`/`MutRef` arms above.
        // Constness is part of the shape; cross-constness compatibility
        // is the user's responsibility (the strict-provenance APIs at
        // line 511 provide `ptr.with_addr` / `ptr.with_addr_mut` for the
        // explicit conversion path).
        (
            Type::Pointer {
                is_mut: a_mut,
                inner: a_inner,
            },
            Type::Pointer {
                is_mut: b_mut,
                inner: b_inner,
            },
        ) if a_mut == b_mut => {
            // `*const T` is a read-only view — covariant; `*mut T` is
            // a write window — invariant (same lemma as `mut ref T`).
            if *a_mut {
                generic_arg_compatible(crate::ast::Variance::Invariant, a_inner, b_inner)
            } else {
                types_compatible(a_inner, b_inner)
            }
        }
        (
            Type::Array {
                element: a_el,
                size: a_sz,
            },
            Type::Array {
                element: b_el,
                size: b_sz,
            },
        ) => {
            // `Array[=T, const N]` — invariant element per the stdlib
            // variance audit (mutable through `mut ref`).
            a_sz == b_sz && generic_arg_compatible(crate::ast::Variance::Invariant, a_el, b_el)
        }
        // Slice[T] → Slice[T] with compatible elements (identity case is
        // covered above by `a == b`; this arm handles e.g. integer
        // compatibility on the element type).
        (
            Type::Slice {
                element: a_el,
                mutable: a_mut,
            },
            Type::Slice {
                element: b_el,
                mutable: b_mut,
            },
        ) => {
            // Read-only slot accepts mutable source (reborrow as read-only).
            // Mutable slot rejects read-only source. Elements are
            // invariant per the stdlib variance audit (`Slice[=T]` —
            // the type name is shared between read-only and mut views).
            let mut_ok = !*a_mut || *b_mut;
            mut_ok && generic_arg_compatible(crate::ast::Variance::Invariant, a_el, b_el)
        }
        // Coercion at call boundaries: `Slice[T]` accepts `Vec[T]` / `Array[T, N]`,
        // and their `ref` and `mut ref` borrows (a place reached through a
        // `mut ref` is still a `Vec` place, read here; B-2026-10-25-47).
        // One-directional — the reverse is not compatible. See design.md § Slices.
        (
            Type::Slice {
                element: slice_el,
                mutable: false,
            },
            Type::Array {
                element: arr_el, ..
            },
        ) => generic_arg_compatible(crate::ast::Variance::Invariant, slice_el, arr_el),
        (
            Type::Slice {
                element: slice_el,
                mutable: false,
            },
            Type::Named { name, args },
        ) if name == "Vec" && args.len() == 1 => {
            generic_arg_compatible(crate::ast::Variance::Invariant, slice_el, &args[0])
        }
        (
            Type::Slice {
                element: slice_el,
                mutable: false,
            },
            Type::Ref(inner) | Type::MutRef(inner),
        ) => match inner.as_ref() {
            Type::Named { name, args } if name == "Vec" && args.len() == 1 => {
                generic_arg_compatible(crate::ast::Variance::Invariant, slice_el, &args[0])
            }
            Type::Array {
                element: arr_el, ..
            } => generic_arg_compatible(crate::ast::Variance::Invariant, slice_el, arr_el),
            Type::Slice {
                element: inner_el, ..
            } => generic_arg_compatible(crate::ast::Variance::Invariant, slice_el, inner_el),
            _ => false,
        },
        // `mut Slice[T]` at the slot — accepts `mut ref Vec[T]` / `mut ref Array[T, N]`
        // / `mut Slice[T]` itself (already covered by the generic Slice→Slice arm),
        // and also owned `Vec[T]` / `Array[T, N]` at call boundaries. The owned-source
        // case requires a `mut` marker at the call site (enforced separately by
        // `check_call_site_marker`); check_assignable is type-level only.
        // Read-only sources (`ref Vec`, `Slice{mutable:false}`) do not upgrade.
        (
            Type::Slice {
                element: slice_el,
                mutable: true,
            },
            Type::MutRef(inner),
        ) => match inner.as_ref() {
            Type::Named { name, args } if name == "Vec" && args.len() == 1 => {
                generic_arg_compatible(crate::ast::Variance::Invariant, slice_el, &args[0])
            }
            Type::Array {
                element: arr_el, ..
            } => generic_arg_compatible(crate::ast::Variance::Invariant, slice_el, arr_el),
            Type::Slice {
                element: inner_el,
                mutable: true,
            } => generic_arg_compatible(crate::ast::Variance::Invariant, slice_el, inner_el),
            _ => false,
        },
        (
            Type::Slice {
                element: slice_el,
                mutable: true,
            },
            Type::Array {
                element: arr_el, ..
            },
        ) => generic_arg_compatible(crate::ast::Variance::Invariant, slice_el, arr_el),
        (
            Type::Slice {
                element: slice_el,
                mutable: true,
            },
            Type::Named { name, args },
        ) if name == "Vec" && args.len() == 1 => {
            generic_arg_compatible(crate::ast::Variance::Invariant, slice_el, &args[0])
        }
        (
            Type::Function {
                params: a_p,
                return_type: a_r,
                ..
            },
            Type::Function {
                params: b_p,
                return_type: b_r,
                ..
            },
        )
        | (
            Type::OnceFunction {
                params: a_p,
                return_type: a_r,
                ..
            },
            Type::OnceFunction {
                params: b_p,
                return_type: b_r,
                ..
            },
        ) => {
            // Position-based variance (design.md § Variance table):
            // function arguments are contravariant — a source fn that
            // accepts the *wider* type serves a slot demanding the
            // narrower one — and the return type is covariant. The
            // pre-variance implementation checked arguments
            // covariantly, which let `Fn(Positive)` flow into a
            // `Fn(i64)` slot (unsound) while rejecting the sound
            // direction.
            a_p.len() == b_p.len()
                && a_p
                    .iter()
                    .zip(b_p.iter())
                    .all(|(a, b)| types_compatible(b, a))
                && types_compatible(a_r, b_r)
        }
        // Refinement types — one-directional refined→base widening
        // (design.md § Refinement Types). `types_compatible(target, source)`
        // here treats `a` as the slot/target and `b` as the value/source.
        //
        // Target is a refinement (`a`): only an *identical* refinement is
        // accepted, and that already short-circuited via the `a == b` fast
        // path at the top. A bare base value — or a *different* refinement
        // over the same base — must narrow explicitly through
        // `try_from` / `as`, so it falls through to `false` here (no
        // implicit narrowing into a refined slot).
        // The same refinement on both sides: its bases agree part by part. A
        // generic refinement's `try_from` hands back the refinement over the
        // declared base (`NonEmpty` over `Vec[T]`), which a `NonEmpty[i64]`
        // slot accepts as it accepts the `Vec[T]` (B-2026-10-31-14).
        (Type::Refinement { name: an, base: ab }, Type::Refinement { name: bn, base: bb })
            if an == bn =>
        {
            types_compatible(ab, bb)
        }
        (Type::Refinement { .. }, _) => false,
        // Source is a refinement (`b`) against a non-refinement target:
        // widen by stripping to the base and re-checking. This is the
        // refined→base direction — a `Positive` value is accepted wherever
        // an `i64` is expected, and (via the `Named`/`Tuple`/etc. arms
        // recursing into element positions) `Vec[Positive]` against a
        // `Vec[i64]` slot.
        (_, Type::Refinement { .. }) => types_compatible(a, strip_refinement(b)),
        (Type::Shared(a_name), Type::Shared(b_name)) => a_name == b_name,
        // `Rc[=T]` / `Arc[=T]` — invariant per the stdlib variance
        // audit (consuming the handle yields a `T`; widening would
        // violate move-out semantics).
        (Type::Rc(a_inner), Type::Rc(b_inner)) => {
            generic_arg_compatible(crate::ast::Variance::Invariant, a_inner, b_inner)
        }
        (Type::Arc(a_inner), Type::Arc(b_inner)) => {
            generic_arg_compatible(crate::ast::Variance::Invariant, a_inner, b_inner)
        }
        // No (Rc, Arc) / (Arc, Rc) cross arms: `Rc[T]` is not assignable
        // to `Arc[T]` and vice versa per design.md § RC integration. The
        // value-site auto-promotion in `OwnershipChecker::promote_rc_to_arc`
        // is the only path that crosses the boundary, and it rewrites the
        // value's representation, not the type — so type-level compat
        // stays strict.
        _ => false,
    }
}

/// Does `ty` contain an `AssocProjection` whose receiver is the type parameter
/// `name` — i.e. an unresolved `Self.Assoc` on an existential's trait?
///
/// B-2026-08-22-15 guard. `substitute_type_params` rewrites an
/// `AssocProjection`'s `param` whenever the substitution map has an entry for
/// it, so substituting the receiver existential back in for `Self` would also
/// retarget any projection that `substitute_existential_assoc_bindings` could
/// not resolve. Those belong to B-2026-08-22-4's inline-binding channel; this
/// predicate lets the `-> Self` fix step aside and leave them exactly as they
/// were.
pub(super) fn type_mentions_assoc_projection_on(ty: &Type, name: &str) -> bool {
    let go = |t: &Type| type_mentions_assoc_projection_on(t, name);
    match ty {
        Type::AssocProjection {
            param,
            args,
            receiver_args,
            ..
        } => param == name || args.iter().any(&go) || receiver_args.iter().any(&go),
        Type::Tuple(elems) => elems.iter().any(&go),
        Type::Array { element, .. } => go(element),
        Type::Vector { element, .. } => go(element),
        Type::Slice { element, .. } => go(element),
        Type::Named { args, .. } => args.iter().any(&go),
        Type::Rc(inner)
        | Type::Arc(inner)
        | Type::Ref(inner)
        | Type::MutRef(inner)
        | Type::Weak(inner) => go(inner),
        Type::Pointer { inner, .. } => go(inner),
        Type::Function {
            params,
            return_type,
            ..
        }
        | Type::OnceFunction {
            params,
            return_type,
            ..
        } => params.iter().any(&go) || go(return_type),
        Type::Refinement { base, .. } => go(base),
        // A NESTED existential owns its own trait surface; an outer trait's
        // `Self` never reaches inside it. Everything else is a leaf.
        _ => false,
    }
}

// ── Local Type Scope ────────────────────────────────────────────

#[cfg(test)]
mod refinement_tests {
    use super::*;

    fn refinement(name: &str, base: Type) -> Type {
        Type::Refinement {
            name: name.to_string(),
            base: Box::new(base),
        }
    }

    #[test]
    fn strip_refinement_unwraps_to_base() {
        let pos = refinement("Positive", Type::Int(IntSize::I64));
        assert_eq!(strip_refinement(&pos), &Type::Int(IntSize::I64));
        // Non-refinement types pass through untouched.
        assert_eq!(strip_refinement(&Type::Bool), &Type::Bool);
        // Nested refinement (defensive — base is normally non-refined) is
        // peeled all the way to the leaf base.
        let nested = refinement("Outer", refinement("Inner", Type::Str));
        assert_eq!(strip_refinement(&nested), &Type::Str);
    }

    #[test]
    fn type_display_uses_nominal_name() {
        let pos = refinement("Positive", Type::Int(IntSize::I64));
        // Bespoke arm: the refinement name, not the base `i64`.
        assert_eq!(type_display(&pos), "Positive");
    }

    #[test]
    fn refined_widens_to_base_but_not_the_reverse() {
        let pos = refinement("Positive", Type::Int(IntSize::I64));
        let base = Type::Int(IntSize::I64);
        // `types_compatible(target, source)`: a refined *source* widens
        // into a base *target* (refined→base) ...
        assert!(types_compatible(&base, &pos));
        // ... but a bare base value does NOT implicitly narrow into a
        // refined slot — that requires explicit `try_from` / `as`.
        assert!(!types_compatible(&pos, &base));
    }

    #[test]
    fn distinct_refinements_over_same_base_do_not_implicitly_coerce() {
        // A refined target only accepts an identical refinement; a
        // *different* refinement over the same base must convert
        // explicitly (no implicit cross-refinement coercion).
        let positive = refinement("Positive", Type::Int(IntSize::I64));
        let nonzero = refinement("NonZero", Type::Int(IntSize::I64));
        assert!(!types_compatible(&positive, &nonzero));
        assert!(!types_compatible(&nonzero, &positive));
        // Both still widen to the shared base in the refined→base direction.
        let base = Type::Int(IntSize::I64);
        assert!(types_compatible(&base, &positive));
        assert!(types_compatible(&base, &nonzero));
    }

    #[test]
    fn identical_refinements_are_equal() {
        // Nominal equality: same name + base ⇒ equal via derived PartialEq,
        // short-circuiting the `a == b` fast path in `types_compatible`.
        let a = refinement("Positive", Type::Int(IntSize::I64));
        let b = refinement("Positive", Type::Int(IntSize::I64));
        assert_eq!(a, b);
        // Different name ⇒ not structurally equal (must widen to compare).
        let c = refinement("NonZero", Type::Int(IntSize::I64));
        assert_ne!(a, c);
    }
}
