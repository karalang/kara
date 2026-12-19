//! AST lowering pass: rewrites operator expressions into trait-method calls.
//!
//! Runs between typecheck and effectcheck. Consumes the typechecker's
//! `expr_types` side-table to resolve operand types, then rewrites
//! `BinOp` / `UnaryOp` nodes into `Call(Path([target_type, method]), args)`
//! shape. Downstream phases (effect, ownership, interpreter, codegen) see
//! a uniform Call shape — no special-case handling for "is this a primitive
//! op" is needed at semantic-analysis layers.
//!
//! v2 scope: arithmetic (`+ - * / %`), unary `Neg`, equality (`== !=`),
//! comparison (`< <= > >=`), bitwise (`& | ^ << >> ~`), and unary `Not` are
//! lowered. Logical `&&` / `||` stay as `BinOp` — short-circuit semantics
//! can't be faithfully expressed as a trait-method call (evaluating both
//! arms eagerly would change program meaning). Range operators stay as
//! `BinOp` too (they construct Range types, not trait calls).

use crate::ast::*;
use crate::resolver::SpanKey;
use crate::token::Span;
use crate::typechecker::{
    ConstArg, DimArg, FloatSize, IntSize, Type, TypeCheckResult, TypeChecker, UIntSize,
    VariantTypeInfo,
};
use rustc_hash::FxHashMap;

/// The set of method names this pass desugars comparison operators into.
/// Each is a relational-trait method (`PartialEq::eq`/`ne`, `Ord`/`PartialOrd`
/// `lt`/`le`/`gt`/`ge`/`cmp`/`partial_cmp`) whose canonical signature borrows
/// both operands (`ref self, other: ref Self` — see `partial_eq.kara` and
/// design.md § comparisons borrow). Ownership/RC classification uses this to
/// treat the desugared `Type.eq(a, b)` call's args as reads, not consumes:
/// the lowered call is a free-function `Call(Path([Type, method]), [recv,
/// arg])` targeting an *instance* method, so it never picks up a param-mode
/// entry from `collect_callee_param_modes` (static-methods-only) and its args
/// otherwise fall to the consume-everything default (B-2026-07-02-23).
pub fn is_relational_operator_method(name: &str) -> bool {
    matches!(
        name,
        "eq" | "ne" | "lt" | "le" | "gt" | "ge" | "cmp" | "partial_cmp"
    )
}

/// Whether `callee` is the `Path([Type, method])` produced by lowering a
/// comparison operator — i.e. a two-segment path whose final segment is a
/// relational-trait method (see [`is_relational_operator_method`]). The
/// desugared shape is always binary (`Type.eq(a, b)`), so both argument
/// positions are borrows. `false` for any other callee, including bare
/// identifiers and non-relational associated calls.
pub fn callee_is_relational_operator(callee: &Expr) -> bool {
    match &callee.kind {
        ExprKind::Path { segments, .. } => {
            segments.len() == 2 && is_relational_operator_method(&segments[1])
        }
        _ => false,
    }
}

/// Is `callee` the lowered form of a `String + String` concatenation
/// (`Call(Path(["String", "add"]), [lhs, rhs])`)?
///
/// B-2026-08-18-32 — sibling of [`callee_is_relational_operator`], and for the
/// same reason: `+` on `String` lowers to a free-call of an INSTANCE trait
/// method, which never gets a `callee_param_modes` entry (that table is
/// static-methods-only), so its receiver fell to the consume default. The
/// ownership checker then reported `let x = e + "x"; let y = e + "y";` as a
/// use-after-move and advised `e.clone()`.
///
/// Neither backend ever enforced that move — `e` is intact and correct after
/// both concatenations on interp, JIT and AOT — so the warning described a
/// rule nothing applied and its remedy was a real deep copy for a problem that
/// does not exist at runtime. design.md's signature is updated to `ref self`
/// alongside this, so spec, checker and backends now agree.
///
/// Narrower than the relational sibling on purpose: that one reads BOTH
/// operands, while concatenation borrows only the RECEIVER. The right-hand
/// operand keeps whatever mode its own position gives it, so
/// `a + consume_it(b)` still reports `b`.
pub fn callee_is_string_concat(callee: &Expr) -> bool {
    match &callee.kind {
        ExprKind::Path { segments, .. } => {
            segments.len() == 2 && segments[0] == "String" && segments[1] == "add"
        }
        _ => false,
    }
}

/// Rewrite every return-position `impl Trait` to the single concrete type the
/// typechecker proved it resolves to (B-2026-08-22-12).
///
/// A return-position `impl Trait` is an abstraction over the CALLER, and the
/// typechecker is where that abstraction is enforced: it refuses to let a
/// caller name the concrete type, read its fields, or use anything outside the
/// trait's surface, and it refuses a witness that does not implement the trait.
/// By the time this pass runs, all of that has been checked and the opacity has
/// no work left to do. What remains is a function whose return type design.md
/// guarantees is "one concrete return per monomorphization" — a single type,
/// statically known, recorded in `impl_trait_return_witnesses`.
///
/// So the whole backend problem dissolves into a substitution. Codegen had NO
/// dispatcher for an existential receiver, with or without an inline
/// associated-type binding: `make().get()` was check-green, interpreter-green
/// and build-red under both `karac run` and `karac build`. Teaching codegen to
/// carry an existential would have meant a parallel dispatch path beside every
/// name-keyed mechanism it already has — `var_type_names`, `fn_return_type_names`,
/// struct-shape lookup, the `impl` method tables. Handing it the concrete type
/// instead means there is nothing new to teach: the function returns `S`, the
/// binding is an `S`, and `S.get` dispatches through the arm that has always
/// existed.
///
/// Only an origin with an unambiguous witness is rewritten. A contested one
/// (two distinct witnesses) is already an `E_IMPL_TRAIT_MULTIPLE_WITNESSES`
/// error and is left alone, as is an origin with no concrete witness at all —
/// a TAIT, an RPITIT trait declaration, a body that only re-returns another
/// existential. Those keep codegen's pre-existing loud fall-through, which is
/// the right outcome: this pass makes the provable case work and changes
/// nothing about the unprovable ones.
fn substitute_impl_trait_returns(program: &mut Program, tc: &TypeCheckResult) {
    // The ceilings first, while the clause is still written: the rewrite
    // below replaces the node that holds it (B-2026-11-20-120).
    let mut ceilings = Vec::new();
    for item in &program.items {
        let mut note = |f: &Function| {
            if let Some(TypeExpr {
                kind:
                    TypeKind::ImplTrait {
                        use_effects: Some(list),
                        ..
                    },
                ..
            }) = &f.return_type
            {
                ceilings.push((f.span.offset, list.clone()));
            }
        };
        match item {
            Item::Function(f) => note(f),
            Item::ImplBlock(imp) => {
                for it in &imp.items {
                    if let ImplItem::Method(m) = it {
                        note(m);
                    }
                }
            }
            _ => {}
        }
    }
    program.impl_trait_ceilings.extend(ceilings);
    if tc.impl_trait_return_witnesses.is_empty() {
        return;
    }
    fn rewrite(f: &mut Function, tc: &TypeCheckResult) {
        let Some(rt) = f.return_type.as_mut() else {
            return;
        };
        // An existential may declare METHOD-USE effects on the TYPE
        // (`-> impl Iterator with reads(FileSystem)`, design.md § Effect
        // surface), and this pass erases the node that clause is written on.
        // Both kinds of clause survive it anyway, by different routes.
        //
        // CONCRETE verbs survive by being re-derived: once the return type is
        // the witness, `e.emit()` resolves to the witness's own impl method,
        // which declares its own effects, and the caller's inferred set is the
        // same or more precise. Measured: the public-fn rejection for an
        // undeclared `writes(Log)` reaching a caller is byte-identical before
        // and after the rewrite.
        //
        // An effect VARIABLE survives too, because in RETURN position nothing
        // reads it. This arm used to exclude such existentials, on the
        // rationale that `collect_effect_var_names_in_type` harvests
        // polymorphic effect params off this node "and nowhere else", so
        // erasing the node would erase the variable's declaration site. That
        // is true of the HARVESTER but not of any CONSUMER: its only caller,
        // `effectchecker::bounds::build_fn_effect_var_positions`, walks
        // `f.params` and nothing else, and its own doc says "return-position
        // `with E` slots are not tracked here — only param positions
        // participate in same-signature unification". A return-position effect
        // variable is therefore inert today, and the exclusion bought a
        // check-green / interp-green / build-RED divergence for nothing
        // (B-2026-08-22-14).
        //
        // MEASURED both ways before removing it, on the inert shape
        // (`fn make[with F]() -> impl Emit with F`) and on the param-bound one
        // (`fn wrap[with F](f: Fn() -> i64 with F) -> impl Emit with F`): the
        // public-fn "performs effects [writes(Log)] but has no effect
        // declaration" rejection is byte-identical with and without the
        // substitution, and the 437-test `effectchecker` suite is unchanged.
        //
        // FOR WHOEVER WIRES THE `impl Trait` EFFECT CEILING (Phase 8 — see the
        // `TypeKind::ImplTrait` arm in `effectchecker.rs`): harvest the clause
        // BEFORE this pass runs, because this pass erases the node. Re-adding
        // an exclusion here instead would restore the run-vs-build divergence.
        let TypeKind::ImplTrait { .. } = &rt.kind else {
            return;
        };
        // `Type::Existential::origin` is `SpanKey::from_span` of this very
        // `TypeExpr`, so the lookup is an identity match, not a heuristic.
        let key = crate::resolver::SpanKey::from_span(&rt.span);
        if let Some(witness) = tc.impl_trait_return_witnesses.get(&key) {
            // Keep the original span: diagnostics, `expr_types` and every
            // other span-keyed side table downstream are keyed on it.
            rt.kind = witness.kind.clone();
        }
    }
    for item in &mut program.items {
        match item {
            Item::Function(f) => rewrite(f, tc),
            Item::ImplBlock(imp) => {
                for it in &mut imp.items {
                    if let ImplItem::Method(m) = it {
                        rewrite(m, tc);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Rewrite operator expressions across the entire program in place.
/// B-2026-09-03-5 — strip `ref` / `mut ref` before classifying an expression's
/// type for the span-keyed Display tables below. A `ref Array[i64, 3]` param is
/// `Type::Ref(Array { .. })`, which matched none of the arms, so the array /
/// slice / tuple renderers never saw it: `f"{a}"` on a `ref Array` printed its
/// FIRST ELEMENT and `println(a)` printed a raw address, while a `ref Slice[T]`
/// and a `ref (i64, String)` failed the build outright with "Display of this
/// value is not yet supported". Peeling is sound because codegen renders a
/// place through `get_data_ptr`, which loads through a ref param and so hands
/// the renderer a pointer to the SAME aggregate the by-value spelling would.
/// The Vec/Map/Set/Option/Result tables are deliberately left unpeeled: those
/// operands reach codegen through the NAME-keyed `var_*` registries that
/// `register_var_from_type_expr` fills at the parameter binding, so they were
/// already correct once the pointer was peeled, and adding span entries for
/// them would only duplicate a working path.
fn display_peel_ref(ty: &Type) -> &Type {
    match ty {
        Type::Ref(inner) | Type::MutRef(inner) => inner,
        other => other,
    }
}

pub fn lower_program(program: &mut Program, tc: &TypeCheckResult) {
    // B-2026-09-06-37 — the declarations the owned-enum-receiver wildcard
    // rewrite reads (see `Lowerer::bind_receiver_wildcards`): every
    // non-shared user enum's variants, and the set of type names whose value
    // can carry a user `Drop` body (a non-shared user struct or enum).
    let mut value_enums: std::collections::HashMap<String, Vec<(String, VariantKind)>> =
        std::collections::HashMap::new();
    let mut body_carrying: std::collections::HashSet<String> = std::collections::HashSet::new();
    for item in &program.items {
        match item {
            Item::EnumDef(e) if !e.is_shared && !e.is_par => {
                value_enums.insert(
                    e.name.clone(),
                    e.variants
                        .iter()
                        .map(|v| (v.name.clone(), v.kind.clone()))
                        .collect(),
                );
                body_carrying.insert(e.name.clone());
            }
            Item::StructDef(sd) if !sd.is_shared && !sd.is_par => {
                body_carrying.insert(sd.name.clone());
            }
            _ => {}
        }
    }
    let mut lowerer = Lowerer {
        tc,
        type_param_bounds: std::collections::HashMap::new(),
        value_enums,
        body_carrying,
        owned_enum_self: None,
        wild_binding_types: Vec::new(),
    };
    for item in &mut program.items {
        lowerer.lower_item(item);
    }
    rename_param_shadowing_lets(program);
    let wild_binding_types = std::mem::take(&mut lowerer.wild_binding_types);
    // Collapse `let rows = t.iter_axis(0); for row in rows { … }` into the
    // direct `for row in t.iter_axis(0) { … }` — B-2026-07-29-24. Only the
    // direct form reaches codegen's fused row-buffer lowering (the for-loop
    // arm dispatches on a METHOD-CALL iterable; the bound form presents an
    // Identifier), so without this the natural spelling silently keeps
    // materializing every sub-tensor as a copy.
    //
    // Done HERE, as one AST rewrite, rather than by teaching the identifier
    // arm to chase the binding: after it there is exactly one lowering path
    // for both spellings, so the fused and unfused forms cannot drift.
    // Running after typecheck also means the moved expression keeps its span,
    // and therefore its `expr_types` / `owned_temp_drops` entries.
    inline_single_use_iter_axis_lets(program);
    // Replace each return-position `impl Trait` with the concrete type the
    // typechecker proved it resolves to — B-2026-08-22-12. See
    // `substitute_impl_trait_returns`.
    substitute_impl_trait_returns(program, tc);
    // Forward the typechecker's `?` cross-error-type conversion table onto
    // the program so codegen can read it without taking a `TypeCheckResult`.
    // Keys are `(span.offset, span.length)`; values are the target type's
    // canonical name (e.g. `"AppError"`). Codegen emits `Target.from(e)`
    // before the propagation early-return when an entry exists.
    program.question_conversions = tc
        .question_conversions
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // `?` unwrapped Ok/Some payload types — codegen rebuilds a multi-word Ok
    // payload of any shape from these, including a genuine nested Option/Result
    // payload the wrapper-guard can't distinguish. B-2026-07-13-19.
    program.question_ok_payload_types = tc
        .question_ok_payload_types
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // `with_provider`-call `let`-RHS result types — codegen's Let arm reads
    // an entry as an implicit type annotation so a heap-typed wp-result
    // binding registers its method-dispatch metadata (B-2026-07-31-20).
    program.wp_result_types = tc
        .wp_result_types
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // Every named type mentioned by ANY expression's inferred type. Codegen's
    // baked-stdlib usage gates read this to decide whether to compile a
    // module's method bodies (`program_uses_cli`), so it must be populated for
    // every program the backend can see — which is why it rides the same
    // forward as the tables above rather than being recomputed downstream.
    program.referenced_type_names = {
        let mut names = rustc_hash::FxHashSet::default();
        for ty in tc.expr_types.values() {
            collect_named_types(ty, &mut names);
        }
        names
    };
    // Forward the method-call → `Type.method` callee key table so codegen
    // can narrow the par-branch cancel check at instance method sites.
    // The typechecker populates this directly because the parser sets
    // `MethodCall.span == receiver.span`, so a generic post-hoc walk
    // against `expr_types` would race with the return-type insertion at
    // the same key. See typechecker `infer_method_call`.
    program.method_callee_types = tc
        .method_callee_types
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // B-2026-08-13-8 — the resolved impl's qualified dispatch segment for each
    // call site whose head name is not a unique identity. Keyed by
    // `((span), method)` rather than by span alone, so the chained-call span
    // aliasing that forces the sibling tables above to re-check their method
    // segment cannot cross-talk here at all.
    program.method_impl_dispatch = tc
        .method_impl_dispatch
        .iter()
        .map(|((k, m), v)| (((k.0, k.1), m.clone()), v.clone()))
        .collect();
    // Forward the Option/Result unwrap-family inner-type table so codegen's
    // `compile_method_call` arm for `unwrap`/`expect`/`is_*` knows the
    // LLVM shape of the value to reconstitute from the Option/Result
    // payload words. Sibling to `method_callee_types`; same keying.
    program.method_unwrap_inner_types = tc
        .method_unwrap_inner_types
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // `?.` lowering facts — see `OptionalChainLoweringTable`.
    program.optional_chain_lowering = tc
        .optional_chain_lowering
        .iter()
        .map(|((k, m), v)| (((k.0, k.1), m.clone()), v.clone()))
        .collect();
    // ERR (`E`) sibling — the Result forms of the absent-closure combinators
    // (`unwrap_or_else`/`map_or_else`/`or_else`) pass the `Err` value to their
    // closure, and codegen reconstructs it at this type. Same keying.
    program.method_unwrap_err_types = tc
        .method_unwrap_err_types
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // Forward the slice-3b fresh-temp `Vec`/`VecDeque` receiver element-type
    // table so codegen can materialize a non-identifier collection receiver
    // and re-dispatch element-type-aware read methods through
    // `compile_vec_method`. Sibling to `method_unwrap_inner_types`; same
    // keying (MethodCall span).
    program.temp_recv_elem_types = tc
        .temp_recv_elem_types
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // The C-like-enum discriminant surface (B-2026-08-21-10). Keyed by enum
    // NAME rather than by span — it describes a declaration, not an
    // expression — so it is a straight clone rather than a span remap.
    program.enum_discriminants = tc.enum_discriminants.clone();
    // Sibling table for `Map`/`Set` fresh-temp receivers — codegen materializes
    // the handle, registers K/V (or elem) for the redispatch, and drop-tracks
    // the handle (`FreeMapHandle`). Same keying (MethodCall span).
    program.temp_recv_mapset_types = tc
        .temp_recv_mapset_types
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // Heap-bearing element types of fresh-temp `Vec` receivers of the
    // element-agnostic terminals (`len`/`is_empty`/`count`) — codegen's
    // intercept drop-tracks the materialized receiver with a per-element walk
    // (B-2026-07-31-43). Same keying (MethodCall span).
    program.temp_recv_len_elem_types = tc
        .temp_recv_len_elem_types
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // Numeric `Iterator.sum()` / `Iterator.reduce(f)` terminal element types —
    // codegen seeds its fused-loop accumulator with a width-correct zero. Same
    // keying (MethodCall span). B-2026-07-11-19.
    program.iter_terminal_elem_types = tc
        .iter_terminal_elem_types
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // `Iterator.fold(init, f)` accumulator types — codegen annotates the
    // synthetic accumulator `let` so a heap accumulator registers as a tracked
    // String/Vec and its move-machinery fires. Same keying. B-2026-07-13-18.
    program.iter_terminal_acc_types = tc
        .iter_terminal_acc_types
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // Forward the channel-op element-type table so codegen's
    // `karac_runtime_channel_*` lowering knows the LLVM shape of `T` to size
    // the type-erased transfer + shape the recv/try_recv out slot. Sibling
    // to `method_unwrap_inner_types`; same keying (MethodCall span).
    program.channel_elem_types = tc
        .channel_elem_types
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // `Stats.<fn>` call-span -> slice element TypeExpr (i64 | f64) so the
    // codegen reduction reads the buffer at the right element type (S5).
    program.stats_elem_types = tc
        .stats_elem_types
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // `gpu.dispatch` kernel-arg span -> generated WGSL shader text, so codegen
    // can bake the constant and call the runtime GPU dispatch symbol without
    // re-walking the AST (spike slice-0c).
    program.gpu_dispatch_wgsl = tc
        .gpu_dispatch_wgsl
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // Sibling marker: which of those reductions read a RESIDENT device buffer's
    // field rather than a host `Vec` (GPU-SLIP-4b-3). Travels as the field NAME;
    // codegen owns the name -> (group, stride, offset) resolution.
    program.gpu_resident_field = tc
        .gpu_resident_field
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // Sibling hint: which of those buffers hold INTEGERS. Codegen cannot
    // re-derive it (Vec data pointers are opaque) and it selects a different
    // runtime ABI, so it travels as plain data alongside the shader text.
    program.gpu_reduce_int_elems = tc
        .gpu_reduce_int_elems
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // Forward the `TaskHandle[T].join()` result-type table so codegen sizes
    // the cross-task result transfer for a non-scalar `T` (a `Vec`/`String`/
    // struct spawn return). Sibling to `channel_elem_types`; same keying.
    program.task_join_return_types = tc
        .task_join_return_types
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // Inner type of every borrow-typed (`ref T` / `mut ref T`) expression,
    // keyed by span. A method call shares its receiver's span and the
    // call's *result* type is the last write at that key, so a borrow-
    // returning `u.name()` lands here keyed by the receiver span — exactly
    // the key the codegen let-arm looks up to bind the result as a
    // ref-local (method-ref half of B-2026-06-07-5; free-fn calls key off
    // `fn_ref_return_inner` instead, which is name-addressable).
    program.ref_return_inner_types = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| match ty {
            Type::Ref(inner) | Type::MutRef(inner) => {
                Some(((k.0, k.1), TypeChecker::type_to_type_expr(inner)))
            }
            _ => None,
        })
        .collect();
    // Forward the full `Option[T]` / `Result[T, E]` TypeExpr of every such-typed
    // expression, keyed by span, so codegen can render an Option/Result *call
    // result* (`f"{cache.get(1)}"`, `println(opt_fn())`) — which has no variable
    // name to key on — via its concrete per-payload Display fn. The variable
    // case is handled at the `let` binding (`var_option_payload_te`); this is the
    // call-result half of B-2026-07-08-9. Codegen splits the payload and applies
    // the inline-displayable guard, so recording the unfiltered type here is fine.
    program.display_option_result_types = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| match ty {
            Type::Named { name, .. } if name == "Option" || name == "Result" => {
                Some(((k.0, k.1), TypeChecker::type_to_type_expr(ty)))
            }
            _ => None,
        })
        .collect();
    // Forward the full `TypeExpr` of every GENERIC-user-enum expression, keyed
    // by span, so codegen can render a direct `println(e)` / `f"{e}"` /
    // `e.to_string()` at the enum's INSTANTIATION. The Display fn is
    // synthesized from the enum's declaration, whose payload types are bare
    // parameters for a generic enum; without the concrete arguments codegen
    // panicked with `type_name 'T' not yet supported` (B-2026-08-19-30).
    //
    // `Option` / `Result` are excluded because the table above already serves
    // them through a dedicated renderer, and non-generic enums are excluded
    // because they have nothing to substitute — keeping this table to the rows
    // that need it, and the two tables disjoint.
    program.display_generic_enum_types = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| match ty {
            Type::Named { name, args }
                if !args.is_empty()
                    && name != "Option"
                    && name != "Result"
                    && tc.enum_info.contains_key(name) =>
            {
                Some(((k.0, k.1), TypeChecker::type_to_type_expr(ty)))
            }
            _ => None,
        })
        .collect();
    // Forward the full anonymous-tuple `TypeExpr` of every tuple-typed
    // expression, keyed by span, so codegen can render a WHOLE tuple value in
    // an f-string / `println` (`f"{t}"`, `println(pair)`) via
    // `emit_tuple_display_fn` — matching the interpreter's `(a, b)` format
    // (B-2026-07-18-14). Span-keyed so a tuple variable and a tuple call-result
    // (`println(sorted.min())` → `Option[(K,V)]`'s payload) are handled
    // uniformly. Empty tuples (unit) are excluded — they have their own
    // rendering path.
    program.display_tuple_types = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| match display_peel_ref(ty) {
            // The PEELED type is forwarded, not `ty`: codegen matches this
            // entry against `TypeKind::Tuple`, and a `ref (i64, String)`
            // TypeExpr does not match it, so forwarding the unpeeled type
            // silently declines exactly the case the peel exists to admit.
            tup @ Type::Tuple(elems) if !elems.is_empty() => {
                Some(((k.0, k.1), TypeChecker::type_to_type_expr(tup)))
            }
            _ => None,
        })
        .collect();

    // Forward the ELEMENT type of every `Vec[T]`-typed expression, keyed by
    // span, so codegen can render a Vec that has no variable name to key on —
    // a fresh literal (`println(vec![1, 2])`) or a call result
    // (`println(t.shape())`). Without it those fall through to codegen's
    // value-kind arms, where a Vec's `{ptr, len, cap}` aggregate is
    // indistinguishable from a String's and prints as garbage
    // (B-2026-07-28-12). The variable case is name-addressed
    // (`var_elem_type_exprs`, set at the `let` binding); this is the
    // span-addressed sibling, mirroring `display_option_result_types`.
    program.display_vec_types = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| match ty {
            Type::Named { name, args } if name == "Vec" && args.len() == 1 => {
                Some(((k.0, k.1), TypeChecker::type_to_type_expr(&args[0])))
            }
            _ => None,
        })
        .collect();
    // B-2026-08-31-19 — the array sibling. Codegen had no depth-0 array
    // Display at all: `f"{a}"` printed the first element and `println(a)`
    // printed nothing, while the nested spellings panicked the compiler. The
    // WHOLE type is forwarded, not just the element, because an array's
    // identity includes its extent and the renderer needs the count.
    program.display_array_types = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| match display_peel_ref(ty) {
            arr @ Type::Array { .. } => Some(((k.0, k.1), TypeChecker::type_to_type_expr(arr))),
            _ => None,
        })
        .collect();
    // B-2026-08-31-25 — the slice sibling. At depth 0 a slice did not misprint
    // like an array; it FAILED THE BUILD ("Display of this value is not yet
    // supported"), while every nested spelling panicked the compiler. The
    // ELEMENT type is forwarded rather than the whole type, matching the Vec
    // table and unlike the array one: a slice's length is a runtime field, so
    // there is no extent to carry. `mutable` is ignored — a `mut Slice[T]`
    // renders identically and shares the same renderer.
    program.display_slice_types = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| match display_peel_ref(ty) {
            Type::Slice { element, .. } => {
                Some(((k.0, k.1), TypeChecker::type_to_type_expr(element)))
            }
            _ => None,
        })
        .collect();
    // B-2026-08-14-31 — the Map/Set siblings of the table above, for exactly
    // the same reason and with the same failure when absent. A non-identifier
    // Map/Set fell through to codegen's value-kind arms, where its single
    // control pointer printed AS a pointer: `f"{b.m}"` on a struct field
    // rendered `94259731420368` where the interpreter rendered `{kk: 1}`.
    // `SortedMap`/`SortedSet` are included — they share the control-block
    // layout and the same fall-through.
    program.display_map_types = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| match ty {
            Type::Named { name, args }
                if (name == "Map" || name == "SortedMap")
                    && crate::typechecker::types::element_args(name, args).len() == 2 =>
            {
                Some((
                    (k.0, k.1),
                    (
                        TypeChecker::type_to_type_expr(&args[0]),
                        TypeChecker::type_to_type_expr(&args[1]),
                    ),
                ))
            }
            _ => None,
        })
        .collect();
    program.display_set_types = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| match ty {
            Type::Named { name, args }
                if (name == "Set" || name == "SortedSet")
                    && crate::typechecker::types::element_args(name, args).len() == 1 =>
            {
                Some(((k.0, k.1), TypeChecker::type_to_type_expr(&args[0])))
            }
            _ => None,
        })
        .collect();
    // B-2026-08-14-35 — which of the two tables above are SORTED. Both
    // `filter_map`s match the sorted sibling and then keep only the type
    // arguments, so the surface name is dropped exactly where codegen needs it
    // to pick the ascending-order renderer over the hash-bucket one.
    program.display_sorted_collection_spans = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| match ty {
            Type::Named { name, args }
                if (name == "SortedMap" && args.len() == 2)
                    || (name == "SortedSet" && args.len() == 1) =>
            {
                Some((k.0, k.1))
            }
            _ => None,
        })
        .collect();
    // Inner `T` of every `Secret[T]`-typed expression, keyed by span. A
    // `.ct_eq(...)` call's result is a plain `bool`, so — unlike a borrow
    // accessor — it leaves no entry in `ref_return_inner_types` for codegen to
    // key on; this forward lets the ct_eq intercept resolve the receiver's
    // inner type (by the receiver span, which the parser shares with the
    // method-call span) and gate the constant-time compare to the
    // `Secret[String]` inner it supports in v1 (`std.secret`, phase-11).
    program.secret_inner_types = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| {
            // Peel a leading borrow: a `ref Secret[T]` argument records the
            // borrowed type at its span, and the receiver's own `Secret[T]`
            // may be shadowed at the shared method-call span by the call's
            // result type — so codegen keys off whichever span survives.
            let inner = match ty {
                Type::Ref(b) | Type::MutRef(b) => b.as_ref(),
                other => other,
            };
            match inner {
                Type::Named { name, args } if name == "Secret" && args.len() == 1 => {
                    Some(((k.0, k.1), TypeChecker::type_to_type_expr(&args[0])))
                }
                _ => None,
            }
        })
        .collect();
    // Forward the pattern-binding type table so codegen can reconstitute
    // struct payloads (single-field error wrappers, etc.) from the i64
    // word at match-arm bind sites. Without this, `Err(e) => e.field`
    // can't dispatch through the struct shape because `e` was bound as
    // i64. See `bind_pattern_values` in src/codegen.rs.
    program.pattern_binding_types = tc
        .pattern_binding_types
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // B-2026-09-06-37 — the bindings `bind_receiver_wildcards` minted in place
    // of wildcards were never seen by the typechecker, so their surface types
    // are recorded here from the variant declaration; codegen reconstitutes a
    // struct payload at a bind site from exactly this entry.
    for (key, name) in wild_binding_types {
        program.pattern_binding_types.entry(key).or_insert(name);
    }
    // PB sibling slice (2026-05-09): forward the inner element-type table
    // for `Vec[T]` / `Slice[T]` pattern bindings so codegen can populate
    // `vec_elem_types` / `slice_elem_types` keyed by the binding's variable
    // name and route direct method dispatch on the binding through the
    // right element-typed path. See `bind_pattern_values` in src/codegen.rs.
    program.pattern_binding_inner_types = tc
        .pattern_binding_inner_types
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // Forward the spans of every `Type::Str`-typed expression so codegen
    // can distinguish String values from Vec[T] / other 3-word types that
    // share the LLVM `{ptr, i64, i64}` shape. First consumer:
    // `emit_sort_by_key_inline_thunk`'s String-key dispatch arm. The set
    // is the cheaper sibling of plumbing the full `expr_types` map onto
    // Program — codegen only needs the discriminator bit, not the full
    // type representation. Add other small focused side-tables here if
    // future codegen paths need to identify other shape-sharing types.
    program.string_typed_exprs = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| {
            if matches!(ty, Type::Str) {
                Some((k.0, k.1))
            } else {
                None
            }
        })
        .collect();
    // Sibling to `string_typed_exprs`: spans of every `char`-typed expression.
    // `expr_is_char` consults this FIRST, which is what stops its recurring
    // "this syntactic form was never given an arm" gap (B-2026-08-26-20).
    program.char_typed_exprs = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| {
            if matches!(ty, Type::Char) {
                Some((k.0, k.1))
            } else {
                None
            }
        })
        .collect();
    // B-2026-09-20-34 — spans of every primitive-SCALAR-typed expression; see
    // `Program::scalar_typed_exprs`.
    program.scalar_typed_exprs = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| {
            matches!(
                ty,
                Type::Int(_)
                    | Type::UInt(_)
                    | Type::Float(_)
                    | Type::Bool
                    | Type::Char
                    | Type::Unit
                    | Type::Never
            )
            .then_some((k.0, k.1))
        })
        .collect();
    // Sibling to `string_typed_exprs`: spans of every expression typed as a
    // BORROW of a `Vec`/`VecDeque`/`Slice`. Codegen consults it to bind a
    // whole-collection re-borrow (`let ps = params`, `params: ref Vec[T]`) as
    // an alias with no scope-exit free — the container owns the buffer
    // (B-2026-07-18-4). The inner-type check mirrors the typechecker's
    // `bind_pattern_types` borrow peel so the two stay in lock-step.
    program.borrow_vec_typed_exprs = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| {
            // B-2026-09-24-1 — a SHARED `ref String` re-bind (`let t = r`)
            // is the same whole-buffer alias as a `ref Vec[T]` one: the owner
            // frees the buffer, so the alias must not. `mut ref String` stays
            // out: a `push_str` through such an alias reallocates the owner's
            // buffer behind its header, which a bit-copy alias cannot express.
            if let Type::Ref(inner) = ty {
                if matches!(inner.as_ref(), Type::Str) {
                    return Some((k.0, k.1));
                }
            }
            let inner = match ty {
                Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
                _ => return None,
            };
            let is_vec_like = matches!(
                inner,
                Type::Named { name, args }
                    if (name == "Vec" || name == "VecDeque") && args.len() == 1
            ) || matches!(inner, Type::Slice { .. });
            is_vec_like.then_some((k.0, k.1))
        })
        .collect();
    // Spans of every `mut ref T`-typed expression (B-2026-09-24-7): codegen's
    // Let arm binds `let t = r` over a `mut ref` parameter as a pointer alias.
    program.mut_ref_typed_exprs = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| matches!(ty, Type::MutRef(_)).then_some((k.0, k.1)))
        .collect();
    // Spans of every `Iterator[..]`-typed expression — the sound gate for
    // materialized iterator-let inlining (B-2026-07-11-19): codegen only
    // inlines a `let it = <chain>` when the RHS is genuinely `Iterator`-typed,
    // so an `.iter()` returning a real collection (`Column.iter()`) is skipped.
    program.iterator_typed_exprs = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| match ty {
            Type::Named { name, .. } if name == "Iterator" => Some((k.0, k.1)),
            _ => None,
        })
        .collect();
    // For every `Fn(..)` / `OnceFn(..)`-typed expression, record its `FnType`
    // TypeExpr so codegen can recover a first-class fn value's signature from
    // the expression alone — e.g. an un-annotated `let g = h.f;` reading a
    // `Fn(..)`-typed struct field — and register the binding for indirect calls
    // (B-2026-06-21-3). A borrow-wrapped fn value (`ref Fn(..)`) unwraps to the
    // same callable signature.
    program.fn_value_typed_exprs = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| {
            let core = match ty {
                Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
                other => other,
            };
            match core {
                Type::Function { .. } | Type::OnceFunction { .. } => {
                    Some(((k.0, k.1), TypeChecker::type_to_type_expr(core)))
                }
                _ => None,
            }
        })
        .collect();
    // Fold in the closure-VALUE call-callee `Fn` types the typechecker stashed
    // in a dedicated map. For a `(h.f)(x)` / `v[i](x)` / `(t.0)(x)` callee the
    // parser-shared span means `expr_types` holds the call's *result* type at
    // the callee key (so the loop above misses it); these entries carry the
    // un-overwritten callee signature so codegen can lower the env-first
    // indirect call (B-2026-06-22-4).
    // Forward each `dbg(x)` argument's static type as a `TypeExpr` so codegen
    // can synthesize its `Debug` renderer (B-2026-08-23-18). Same shape as the
    // fn-value table above, and for the same reason: codegen sees expressions,
    // not types, and cannot re-derive this on its own.
    program.dbg_arg_type_exprs = tc
        .dbg_arg_types
        .iter()
        .map(|(k, ty)| ((k.0, k.1), TypeChecker::type_to_type_expr(ty)))
        .collect();
    program.dbg_arg_type_names = tc
        .dbg_arg_types
        .iter()
        .map(|(k, ty)| ((k.0, k.1), crate::typechecker::type_display(ty)))
        .collect();
    for (k, fn_ty_expr) in &tc.fn_value_callee_types {
        program
            .fn_value_typed_exprs
            .insert((k.0, k.1), fn_ty_expr.clone());
    }
    // Forward the per-call-site generic type-arg substitution so codegen's
    // `compile_generic_call` can bind type params the LLVM-type-based
    // inference can't recover — a container element type (`ref Vec[T]`)
    // whose `{ptr,len,cap}` shape is element-erased (B-2026-07-02-41). The
    // interpreter reads `tc.call_type_subs` directly; codegen takes only
    // `Program`, so mirror the map here.
    program.call_type_subs = tc
        .call_type_subs
        .iter()
        .map(|(k, v)| {
            let inner = v.iter().map(|(a, b)| (a.clone(), b.clone())).collect();
            ((k.0, k.1), inner)
        })
        .collect();
    // Sibling of `call_type_subs`: the element-aware mono-mangle tokens
    // (B-2026-07-11-35). Codegen uses these to give a distinct mono symbol to
    // each builtin-collection whole-type-param instantiation (String / Vec[i64]
    // / Vec[String]) that would otherwise collide on the shared `{ptr,i64,i64}`
    // LLVM shape. The interpreter has no monomorphization, so it ignores this.
    program.call_type_subs_mangle = tc
        .call_type_subs_mangle
        .iter()
        .map(|(k, v)| {
            let inner = v.iter().map(|(a, b)| (a.clone(), b.clone())).collect();
            ((k.0, k.1), inner)
        })
        .collect();
    // Third sibling: the FULL resolved `TypeExpr` per type-arg
    // (B-2026-08-31-39). `call_type_subs` above is a head NAME, which loses a
    // nested generic's element and cannot spell a nameless type argument at
    // all; codegen threads this into the monomorph so a bare `T` in the body
    // resolves to its exact instantiation. The interpreter has no
    // monomorphization and ignores it.
    program.call_type_subs_te = tc
        .call_type_subs_te
        .iter()
        .map(|(k, v)| {
            let inner = v.iter().map(|(a, b)| (a.clone(), b.clone())).collect();
            ((k.0, k.1), inner)
        })
        .collect();
    // Sibling to `string_typed_exprs`: for every `Tensor[T, Shape]`-typed
    // expression whose rank is statically known (concrete `Type::Shape`,
    // no `...` splice), record the element type (as a TypeExpr, lowered
    // by codegen via `llvm_type_for_type_expr`) and the per-dim static
    // values (`Some(n)` for concrete literals, `None` for `?` / dim
    // params / unresolved dim metavars — codegen reads those from the
    // tensor value's runtime header, which is always authoritative).
    // Splice-bearing / bare-param shapes are skipped: rank unknown, and
    // the only ops the typechecker admits on them read the header.
    program.tensor_typed_exprs = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| {
            // A borrow of a tensor (`ref Tensor` / `mut ref Tensor`) is the
            // same single heap pointer as the owned value, so a ref-tensor
            // expression is just as indexable / transformable — unwrap the
            // borrow so its span lands in the side-table too. The drop
            // decision (a borrow is never freed) is taken separately at the
            // binding site via `ref_return_inner_types`.
            let core = match ty {
                Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
                other => other,
            };
            tensor_type_info_of(core).map(|ti| ((k.0, k.1), ti))
        })
        .collect();
    // B-2026-08-14-17 — the same conversion for the `Index`-RECEIVER table.
    // Separate from the map above because the two share a key at every tensor
    // index: the parser stamps a postfix expression with its receiver's span,
    // so `expr_types` (and therefore `tensor_typed_exprs`) holds the index's
    // scalar RESULT there, and the receiver's tensor type is only recoverable
    // from a table the collision cannot reach.
    program.tensor_index_recv_types = tc
        .tensor_index_recv_types
        .iter()
        .filter_map(|(k, ty)| {
            let core = match ty {
                Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
                other => other,
            };
            tensor_type_info_of(core).map(|ti| ((k.0, k.1), ti))
        })
        .collect();
    // B-2026-08-14-38 — the Vec twin of the table above: the `Vec[T]` type of
    // an `Index` receiver that is a method call, so codegen can materialize
    // the nameless temporary and lower the index through its identifier-keyed
    // Vec path. Same keying (receiver span), same collision-avoidance reason.
    program.index_recv_vec_types = tc
        .index_recv_vec_types
        .iter()
        .map(|(k, v)| ((k.0, k.1), v.clone()))
        .collect();
    // Column[T] (phase-11 data-science stdlib, Arrow commitment Q5):
    // map every `Column[T]`-typed expression's span to its element
    // `TypeExpr`. `Column` is always 1-D with a runtime length, so there
    // is no shape payload — unlike the tensor table above. A borrow of a
    // column (`ref Column` / `mut ref Column`) is the same single control
    // pointer as the owned value, so unwrap the borrow so its span lands
    // here too (the drop decision — a borrow is never freed — is taken
    // separately at the binding site).
    program.column_typed_exprs = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| {
            let core = match ty {
                Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
                other => other,
            };
            match core {
                Type::Named { name, args } if name == "Column" && args.len() == 1 => Some((
                    (k.0, k.1),
                    crate::ast::ColumnTypeInfo {
                        elem: TypeChecker::type_to_type_expr(&args[0]),
                    },
                )),
                _ => None,
            }
        })
        .collect();
    // Sibling to `string_typed_exprs`: spans of every `Vector[T, N]`-typed
    // expression whose element is an unsigned integer. The LLVM `<N x iX>`
    // lane type is signless, so codegen consults this set to pick the
    // unsigned compare predicate (`ult`/`ugt`) for SIMD `reduce_min/max`
    // (keyed by the receiver-vector span) and the slice-3 mask comparisons.
    program.unsigned_vector_exprs = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| match ty {
            Type::Vector { element, .. } if matches!(**element, Type::UInt(_)) => Some((k.0, k.1)),
            _ => None,
        })
        .collect();
    // Scalar sibling of the above (B-2026-08-14-3): spans of every
    // unsigned-integer-typed expression. Codegen's `expr_is_unsigned_int`
    // walks the expression syntactically and is blind through a generic —
    // `fn idg[T](x: T) -> T` has return-type name `T`, so `idg(200u8)`
    // sign-extended to -56 on both compiled backends. The typechecker has
    // already solved `T = u8`; this carries that across the boundary as plain
    // data, no LLVM type involved.
    program.unsigned_int_exprs = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| matches!(ty, Type::UInt(_)).then_some((k.0, k.1)))
        .collect();
    // B-2026-08-29-52: presence sibling of `unsigned_vector_exprs`, over the
    // same source table but without the element-signedness filter. Codegen's
    // f-string renderer needs to know a part is a vector before it compiles
    // it; the unsigned table answers a narrower question and misses every
    // signed and float-lane vector, which is most of them.
    program.vector_typed_exprs = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| matches!(ty, Type::Vector { .. }).then_some((k.0, k.1)))
        .collect();
    // Cast sibling (B-2026-08-14-3): the table above cannot serve a cast, whose
    // span is its operand's and whose entry is therefore the TARGET type. The
    // typechecker recorded the source's signedness at the cast itself.
    program.cast_source_unsigned = tc.cast_source_unsigned.iter().map(|k| (k.0, k.1)).collect();
    // The `expr_types` sweep alone misses method receivers: a MethodCall
    // node shares its receiver's span, and the call's *result* type is
    // the last write at that key — so `v.reduce_min()` erases `v`'s
    // `Vector[u8, N]` entry and reduce_min/max compared signed. Masked
    // until 2026-06-07 by bare-literal lanes lowering at i64 width (wide
    // positive values compare the same under either predicate); the lane
    // boundary coercion exposed it. `vector_method_receivers` records the
    // receiver vector type keyed by the call span (the same collided
    // key), so folding its unsigned hits in restores this table's
    // documented meaning for receiver positions.
    program.unsigned_vector_exprs.extend(
        tc.vector_method_receivers
            .iter()
            .filter(|(_, (elem, _))| matches!(elem, Type::UInt(_)))
            .map(|(k, _)| (k.0, k.1)),
    );
    // Presence-only sibling of the above, over the SAME source table: the span
    // of every Vector instance-method call, regardless of element signedness.
    // Codegen's vector dispatch needs it because the span-keyed
    // `method_callee_types` entry is clobbered by an outer chain link
    // (`v.reduce_sum().to_string()`), which left the inner call with no
    // dispatch key at all — B-2026-07-29-7.
    program.vector_method_call_spans = tc
        .vector_method_receivers
        .keys()
        .map(|k| (k.0, k.1))
        .collect();
    // Sibling to `string_typed_exprs`: for each expression whose Kāra
    // type is a `Named` struct, record the canonical struct name. Codegen
    // uses this in `emit_sort_by_key_inline_thunk` to dispatch struct-typed
    // keys to a field-aware lex cascade (the all-int-tuple cascade doesn't
    // cover mixed int + String fields, and the LLVM struct type alone
    // can't recover the source-level struct name to query its field types).
    program.expr_struct_type_names = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| match ty {
            Type::Named { name, .. } => Some(((k.0, k.1), name.clone())),
            _ => None,
        })
        .collect();
    // For every expression whose Kāra type is a struct (or shared
    // struct) that the user provided an `impl Ord for T` for, record
    // the canonical `"Type.cmp"` callee key. `emit_sort_by_key_inline_thunk`
    // consults this map before the field-by-field derive cascade and
    // dispatches via direct call to the user's compiled cmp — preserves
    // custom orderings (reverse, multi-key tiebreaks, partial-field)
    // the cascade can't reproduce. Gated by the typechecker change in
    // derives.rs that lets `impl Ord` count toward the Ord bound:
    // without it, no sort_by_key call would ever reach codegen with a
    // user-impl-Ord struct key.
    let ord_types: std::collections::HashSet<&str> = tc
        .trait_impls
        .iter()
        .filter(|(tr, _)| tr == "Ord")
        .map(|(_, n)| n.as_str())
        .collect();
    program.user_ord_typed_exprs = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| {
            let name = match ty {
                Type::Named { name, .. } => name,
                Type::Shared(name) => name,
                _ => return None,
            };
            if ord_types.contains(name.as_str()) {
                Some(((k.0, k.1), format!("{}.cmp", name)))
            } else {
                None
            }
        })
        .collect();
    // Forward per-leaf-binding borrow modes so codegen's
    // `bind_pattern_values` can wrap each ref/mut-ref leaf in a ref-shim
    // alloca (alloca-of-pointer-to-value-alloca, registered in
    // `ref_params`). Without this plumb, well-typed `match val { Foo
    // { name } => use_str(name) }` under `val: ref Foo` compiled the
    // arm-bound `name` as a value but then passed it where a pointer
    // (`ref String`) was expected — ABI miscompile fixed by the shim.
    program.pattern_binding_borrow_modes = tc
        .pattern_binding_borrow_modes
        .iter()
        .map(|(k, v)| ((k.0, k.1), *v))
        .collect();
    // Forward the typechecker's `impl Drop` registry so codegen's
    // `emit_user_drop_wrappers` pass can synthesize `karac_drop_<Type>`
    // wrappers for each user type with a validated drop body. Prereq.2
    // of the user-`impl Drop` dispatch slice — see
    // `docs/implementation_checklist/phase-7-codegen.md`.
    program.drop_method_keys = tc
        .drop_method_keys
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    // Surface `TypeExpr` of every expression that produces a heap-owning
    // *temporary*. Codegen's `materialize_owned_temp` keys this by span to
    // reconstruct the scope-exit cleanup an unnamed temp needs: the element
    // type that closes the `Vec` nested-heap leak, the `Map`/`Set` key/val
    // classification, or the shared-struct RC heap layout — none recoverable
    // from the LLVM value (a `Map` handle and an RC box are both plain
    // pointers). Restricted to the kinds `materialize_owned_temp` handles so
    // the table stays small; any other type is simply absent and the temp
    // path falls through to "no cleanup". Vec/String are still LLVM-type
    // detectable on their own (slice 1) — the entry only *adds* the element
    // type, so a missing entry degrades to slice-1 behavior, never a leak
    // regression. See `docs/spikes/general-owned-temp-tracking.md` (slice 2).
    // Surface `TypeExpr` for every expression typed as one of the three
    // SEQUENCE shapes — `Vec[T]` (B-2026-08-27-10), `Slice[T]` /
    // `mut Slice[T]` (B-2026-08-27-24) and `Array[T, N]` (B-2026-08-27-25) —
    // borrows peeled. Codegen's `==` / `!=` intercept reads this to route a
    // bare sequence operand to its content comparator. Without it each shape
    // fell through to a `compile_binop` arm that could not see its type: a
    // `Vec` hit the struct path, which dispatches on LLVM FIELD COUNT and so
    // compared it as a `String` (both are `{ ptr, i64, i64 }`); a `Slice`
    // arrives as a bare `ptr` and hit the "reference type" arm meant for
    // `shared` handles; an `Array` hit the non-comparable-operand arm.
    //
    // The FULL type is recorded rather than just the element because the three
    // comparators differ and, for two of the three, the LLVM value cannot
    // discriminate them (`Vec` vs `String`, `Slice` vs a `shared` handle).
    //
    // Peeling `Ref`/`MutRef` mirrors the typechecker's own `Eq` arm, which
    // calls `strip_refs_for_compare` on both operands before deciding the
    // comparison is legal — a `ref Vec[T]` is the same comparison as an owned
    // one, and was wrong in exactly the same way.
    program.seq_eq_operand_types = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| {
            let peeled = match ty {
                Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
                other => other,
            };
            // B-2026-08-27-33 — tuple operands. Unlike the three sequence
            // shapes below there is no ELEMENT to key on: the comparator
            // (`emit_cmp_fn_for_type_expr`'s `TypeKind::Tuple` arm) recurses
            // over the whole tuple, so the entry carries the tuple type itself
            // and the per-element check is only a validity gate. Every existing
            // consumer of this table (`vec_elem_te_of_operand` and its two
            // siblings) matches on a `Path`/`MutSlice` head, so a `Tuple` entry
            // is inert to all of them.
            if let Type::Tuple(elems) = peeled {
                if elems.is_empty() || elems.iter().any(|e| matches!(e, Type::Error)) {
                    return None;
                }
                return Some(((k.0, k.1), TypeChecker::type_to_type_expr(peeled)));
            }
            let elem = match peeled {
                Type::Named { name, args } if name == "Vec" && args.len() == 1 => &args[0],
                Type::Slice { element, .. } => element.as_ref(),
                // Only a LITERAL extent is comparable at codegen time: an
                // unresolved const-var / const-param leaves the comparator no
                // trip count, so those stay on the pre-existing path.
                Type::Array { element, size } if size.as_literal().is_some() => element.as_ref(),
                _ => return None,
            };
            // An `Error` element means inference already failed; emitting a
            // comparator for it would bake that in, so leave the site on the
            // pre-existing path where the real diagnostic is reported.
            if matches!(elem, Type::Error) {
                return None;
            }
            Some(((k.0, k.1), TypeChecker::type_to_type_expr(peeled)))
        })
        .collect();
    program.owned_temp_drops = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| {
            let droppable = match ty {
                Type::Shared(_) => true,
                Type::Named { name, .. } => {
                    // SortedMap/SortedSet joined for B-2026-08-02-12: the
                    // expression-position `X.new()` handle construction in
                    // `compile_call` needs their inferred K/V types too. Every
                    // downstream consumer gates on the TE head ("Map"/"Set" at
                    // `map_temp_cleanup_parts` etc.), so the extra entries are
                    // inert outside that intercept.
                    matches!(
                        name.as_str(),
                        "Vec" | "VecDeque" | "String" | "Map" | "Set" | "SortedMap" | "SortedSet"
                    )
                }
                _ => false,
            };
            droppable.then(|| ((k.0, k.1), TypeChecker::type_to_type_expr(ty)))
        })
        .collect();
    // Surface the pointee `TypeExpr` of every raw-pointer-typed expression
    // (`*const T` / `*mut T` → `Type::Pointer { inner, .. }`). Codegen's
    // unary-deref arm keys this by the *operand* span: a raw-pointer operand's
    // value IS the address, so `*p` must emit a real `load` of `inner`, whereas
    // a `ref T` / `mut ref T` operand (never `Type::Pointer`) is already the
    // inner value after `load_variable`'s two-step deref and needs no entry.
    // A missing entry degrades to the reference pass-through, which is correct
    // for references and only wrong for raw pointers — exactly what this fills.
    program.raw_pointer_pointee_types = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| match ty {
            Type::Pointer { inner, .. } => {
                Some(((k.0, k.1), TypeChecker::type_to_type_expr(inner)))
            }
            _ => None,
        })
        .collect();
    // Fold in raw-pointer instance-method receiver pointees (additive-interop
    // Slice 4 Path A). A MethodCall shares its receiver's span, so `.read` /
    // `.write` results (`T` / unit) overwrote the receiver's `*T` entry in
    // the `expr_types` sweep above; the typechecker recorded the receiver
    // pointee in a dedicated table (the `vector_method_receivers` pattern),
    // and folding it in here restores what codegen's `compile_pointer_
    // instance_method` looks up by the (receiver == call) span. `.offset` /
    // `.add` results ARE pointers with the same pointee, so overwriting is a
    // no-op; `.read` / `.write` are the entries this recovers.
    program.raw_pointer_pointee_types.extend(
        tc.pointer_method_receiver_pointees
            .iter()
            .map(|(k, te)| ((k.0, k.1), te.clone())),
    );
    // Surface the fully-instantiated `TypeExpr` of every *generic* `Named`
    // instantiation expression (`Option[String]`, `Result[i64, AllocError]`,
    // generic user enums). Codegen's heap-payload enum `==`
    // (`compile_enum_eq`) keys this by operand span to recover the concrete
    // type argument a generic enum's variant payload was instantiated with —
    // `var_type_names` only keeps the bare name (`"Option"`), losing the
    // `[String]` that decides whether `Some`'s payload compares by content
    // (String/Vec) or by word (scalar). Restricted to non-empty `args` so the
    // table stays small (concrete enums like a user `Msg { Text(String) }`
    // already route via `enum_has_heap_payload` and need no entry); a missing
    // entry degrades to the word-wise path (sound for scalar/unit enums),
    // never a miscompile. See `EnumInstTypeExprsTable`.
    program.enum_inst_type_exprs = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| match ty {
            Type::Named { args, .. } if !args.is_empty() => {
                Some(((k.0, k.1), TypeChecker::type_to_type_expr(ty)))
            }
            _ => None,
        })
        .collect();
    // Complement of the above: arg-less (concrete, non-generic) `Named` types —
    // user enums/structs — keyed by span, EXCLUDING the `Result`/`Option`
    // wrappers (a `?` NODE's span records the unwrapped Ok type — its operand's
    // span is where the wrapper lands, and since B-2026-08-18-9 those are two
    // distinct keys — but guard anyway). The `?`-Ok-payload reconstruction needs these
    // to rebuild a multi-word concrete-enum/struct payload that
    // `enum_inst_type_exprs`'s `!args.is_empty()` filter drops (B-2026-07-11-7).
    program.concrete_named_type_exprs = tc
        .expr_types
        .iter()
        .filter_map(|(k, ty)| match ty {
            Type::Named { name, args }
                if args.is_empty() && name != "Result" && name != "Option" =>
            {
                Some(((k.0, k.1), TypeChecker::type_to_type_expr(ty)))
            }
            _ => None,
        })
        .collect();

    // Inferred type of each module-level `let` binding's value expression, keyed
    // by binding name (B-2026-07-11-16). Codegen sizes the global for a COMPUTED,
    // un-annotated binding from this — the typechecker is the source of truth, so
    // codegen never re-infers the type. Collect into a temp first to avoid
    // borrowing `program.items` while assigning `program.module_binding_types`.
    let modbind_types: std::collections::HashMap<String, TypeExpr> = program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::ModuleBinding(b) => tc
                .expr_types
                .get(&SpanKey::from_span(&b.value.span))
                .map(|ty| (b.name.clone(), TypeChecker::type_to_type_expr(ty))),
            _ => None,
        })
        .collect();
    program.module_binding_types = modbind_types;
}

struct Lowerer<'a> {
    tc: &'a TypeCheckResult,
    /// Trait-bound names for the type params in scope, innermost last
    /// (`{"T": ["Ord"]}`). Seeded from the enclosing impl block's generics and
    /// then the function's own, so a method of `impl[T: Ord] PriorityQueue[T]`
    /// sees `T: Ord` (B-2026-08-26-24).
    ///
    /// Lowering runs BEFORE monomorphization, so a comparison between two `T`s
    /// has no concrete type to resolve an impl against — which is why
    /// `target_type_name` returns `None` for it and the operator survived
    /// unlowered into both backends. The bounds are what make the right
    /// desugaring emittable anyway: a METHOD call dispatches on the receiver,
    /// so `a.cmp(b).is_lt()` needs no `T` substitution at all.
    type_param_bounds: std::collections::HashMap<String, Vec<String>>,
    /// B-2026-09-06-37 — every non-shared user enum's variants, by name; the
    /// declarations `bind_receiver_wildcards` resolves a payload position's
    /// declared type from.
    value_enums: std::collections::HashMap<String, Vec<(String, VariantKind)>>,
    /// Type names whose value can carry a user `Drop` body (non-shared user
    /// structs and enums). A wildcard over any other payload is left alone.
    body_carrying: std::collections::HashSet<String>,
    /// The variants of the enum the CURRENT method receives by value as
    /// `self`, when it does; `None` everywhere else, which disables the
    /// wildcard rewrite.
    owned_enum_self: Option<Vec<(String, VariantKind)>>,
    /// `(span key, surface type name)` of each binding minted in place of a
    /// wildcard, merged into `Program::pattern_binding_types` by
    /// `lower_program`.
    wild_binding_types: Vec<((usize, usize), String)>,
}

impl<'a> Lowerer<'a> {
    fn lower_item(&mut self, item: &mut Item) {
        match item {
            Item::Function(f) => self.lower_function(f),
            Item::ImplBlock(imp) => {
                let saved = self.push_type_param_bounds(imp.generic_params.as_ref());
                // B-2026-09-06-37 — is this an impl of a non-shared user
                // enum? Its owned-`self` methods get the receiver wildcard
                // rewrite below.
                let enum_variants = match &imp.target_type.kind {
                    TypeKind::Path(tp) => tp
                        .segments
                        .last()
                        .and_then(|n| self.value_enums.get(n).cloned()),
                    _ => None,
                };
                for it in &mut imp.items {
                    if let ImplItem::Method(m) = it {
                        self.owned_enum_self = if matches!(m.self_param, Some(SelfParam::Owned)) {
                            enum_variants.clone()
                        } else {
                            None
                        };
                        self.lower_function(m);
                        self.owned_enum_self = None;
                    }
                }
                self.type_param_bounds = saved;
            }
            Item::ConstDecl(c) => self.lower_expr(&mut c.value),
            _ => {}
        }
    }

    fn lower_function(&mut self, f: &mut Function) {
        let saved = self.push_type_param_bounds(f.generic_params.as_ref());
        self.lower_block(&mut f.body);
        self.type_param_bounds = saved;
    }

    /// B-2026-09-06-37 — in a `match` / `if let` / `while let` over a bare
    /// owned ENUM `self`, bind every WILDCARD payload position whose declared
    /// type can carry a user `Drop` body to a fresh, never-read name.
    ///
    /// An owned enum receiver's payload bodies belong to the match-ARM channel
    /// on both backends (B-2026-08-01-6; B-2026-09-04-30's receiver-temp
    /// registrar is memory-only for a value enum, and the interpreter's
    /// `run_fresh_recv_temp_drop` walks structs only), and the caller's walk
    /// over a named-local receiver masks the payload at the call for the same
    /// reason. That channel fires the body of each payload the arm BINDS — so
    /// `E.A(_) => 1` ran the payload's body on no surface at all (`dE z1` for a
    /// local, `z1` for a temp), and `T.A(_, r) => r.id` ran only the bound
    /// half's. A wildcard binds nothing; a never-read binding in its place is
    /// exactly the read-only payload binding both backends already run once
    /// at the arm's end (B-2026-09-06-27), with the same memory hand-off (the
    /// position becomes a consumed one, so the source's payload words are
    /// zeroed and the binding frees them).
    ///
    /// One AST rewrite in the shared lowering pass rather than a hook in each
    /// backend, so the two cannot answer differently. Restricted to a
    /// declared payload type that is a non-shared user struct or enum
    /// (`body_carrying`): a scalar or `String` wildcard has no body to run and
    /// keeps the source's own free; `Option` / `Result` payloads keep their
    /// own trackers. The minted name carries the wildcard's span, and its
    /// surface type is recorded for codegen's payload reconstitution
    /// (`wild_binding_types`), which the typechecker never did for a `_`.
    fn bind_receiver_wildcards(&mut self, pattern: &mut Pattern) {
        let Some(variants) = self.owned_enum_self.clone() else {
            return;
        };
        match &mut pattern.kind {
            PatternKind::TupleVariant { path, patterns } => {
                let Some(vname) = path.last() else {
                    return;
                };
                let Some((_, VariantKind::Tuple(tes))) = variants.iter().find(|(n, _)| n == vname)
                else {
                    return;
                };
                for (i, sub) in patterns.iter_mut().enumerate() {
                    if !matches!(sub.kind, PatternKind::Wildcard) {
                        continue;
                    }
                    let Some(tn) = tes.get(i).and_then(|te| self.body_carrying_type_name(te))
                    else {
                        continue;
                    };
                    self.mint_wild_binding(sub, i, tn);
                }
            }
            PatternKind::Struct { path, fields, .. } => {
                let Some(vname) = path.last() else {
                    return;
                };
                let Some((_, VariantKind::Struct(fs))) = variants.iter().find(|(n, _)| n == vname)
                else {
                    return;
                };
                for (i, fp) in fields.iter_mut().enumerate() {
                    let Some(sub) = fp.pattern.as_mut() else {
                        continue;
                    };
                    if !matches!(sub.kind, PatternKind::Wildcard) {
                        continue;
                    }
                    let Some(tn) = fs
                        .iter()
                        .find(|f| f.name == fp.name)
                        .and_then(|f| self.body_carrying_type_name(&f.ty))
                    else {
                        continue;
                    };
                    self.mint_wild_binding(sub, i, tn);
                }
            }
            PatternKind::Or(alts) => {
                for alt in alts.iter_mut() {
                    self.bind_receiver_wildcards(alt);
                }
            }
            _ => {}
        }
    }

    fn mint_wild_binding(&mut self, sub: &mut Pattern, position: usize, type_name: String) {
        let name = format!("__karac_wild_{}_{}", sub.span.offset, position);
        sub.kind = PatternKind::Binding(name);
        self.wild_binding_types
            .push(((sub.span.offset, sub.span.length), type_name));
    }

    /// The declared type's name when a value of it can carry a user `Drop`
    /// body: a bare, non-generic path naming a non-shared user struct or enum.
    fn body_carrying_type_name(&self, te: &TypeExpr) -> Option<String> {
        let TypeKind::Path(p) = &te.kind else {
            return None;
        };
        if p.generic_args.is_some() {
            return None;
        }
        let n = p.segments.last()?;
        self.body_carrying.contains(n).then(|| n.clone())
    }

    /// Add `params`' bounds to the in-scope set, returning the previous map for
    /// the caller to restore. Inner params SHADOW outer ones of the same name,
    /// matching how the typechecker scopes them.
    fn push_type_param_bounds(
        &mut self,
        params: Option<&crate::ast::GenericParams>,
    ) -> std::collections::HashMap<String, Vec<String>> {
        let saved = self.type_param_bounds.clone();
        if let Some(gp) = params {
            for p in &gp.params {
                let names: Vec<String> = p
                    .bounds
                    .iter()
                    .filter_map(|b| b.path.last().cloned())
                    .collect();
                self.type_param_bounds.insert(p.name.clone(), names);
            }
        }
        saved
    }

    /// The comparator method an ordering operator between two values of type
    /// param `name` should call, or `None` when its bounds supply neither.
    ///
    /// `partial_cmp` is preferred, per design.md § Comparison Traits, but the
    /// choice is forced by the BOUND rather than by preference: supertrait
    /// methods do not re-export through the requiring trait (design.md
    /// § "Constraints and method resolution"), so `T: Ord` cannot call
    /// `partial_cmp` and `T: PartialOrd` cannot call `cmp`. Emitting the wrong
    /// one produces "no method 'partial_cmp' on type parameter 'T'".
    fn type_param_comparator(&self, name: &str) -> Option<&'static str> {
        let bounds = self.type_param_bounds.get(name)?;
        if bounds.iter().any(|b| b == "PartialOrd") {
            Some("partial_cmp")
        } else if bounds.iter().any(|b| b == "Ord") {
            Some("cmp")
        } else {
            None
        }
    }

    fn lower_block(&mut self, block: &mut Block) {
        // Loop-bound collection pre-sizing (phase-7-codegen.md § 7.3 lever #1)
        // runs here, before this block's operators are lowered, so it sees raw
        // `Binary` loop conditions / increments. Operates only on this block's
        // statement sequence; nested blocks are pre-sized by their own
        // `lower_block` calls during the recursion below.
        crate::presize::presize_block(block);
        for stmt in &mut block.stmts {
            self.lower_stmt(stmt);
        }
        if let Some(ref mut e) = block.final_expr {
            self.lower_expr(e);
        }
    }

    fn lower_stmt(&mut self, stmt: &mut Stmt) {
        match &mut stmt.kind {
            StmtKind::MultiAssign { .. } => unreachable!(
                "StmtKind::MultiAssign is removed by the desugar pass before reaching this phase"
            ),
            StmtKind::Let { value, .. } | StmtKind::LetElse { value, .. } => {
                self.lower_expr(value);
                if let StmtKind::LetElse { else_block, .. } = &mut stmt.kind {
                    self.lower_block(else_block);
                }
            }
            StmtKind::LetUninit { .. } => {}
            StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => {
                self.lower_block(body);
            }
            StmtKind::Assign { target, value } => {
                self.lower_expr(target);
                self.lower_expr(value);
            }
            StmtKind::CompoundAssign { target, value, .. } => {
                self.lower_expr(target);
                self.lower_expr(value);
            }
            StmtKind::Expr(e) => self.lower_expr(e),
        }
    }

    /// Lower an expression: recurse into children first (bottom-up), then
    /// rewrite the current node if it's a lowerable operator.
    fn lower_expr(&mut self, expr: &mut Expr) {
        // The direct-terminal desugar below keys `method_callee_types` by the
        // method-call span (== the receiver's span in this AST) — capture it
        // before the kind borrow.
        let self_span = expr.span;
        // B-2026-10-28-17 — a UFCS call, `Trait.method(x, ..)`, is the
        // receiver form `x.method(..)` the typechecker typed it as. Before
        // the default fill, which is planned for the receiver form.
        rewrite_ufcs_call(expr, &self.tc.ufcs_calls);
        // B-2026-09-01-20 — splice in the instance-method DEFAULT ARGUMENTS the
        // typechecker planned.
        //
        // This is the second half of the method default fill; the first is in
        // `method_user_impl.rs`, which is where the receiver finally has a type
        // and the impl can be picked. Applying the plan HERE — before
        // effectcheck, ownership, the interpreter and codegen all read the tree
        // — is what keeps the free-function, associated-function and method
        // spellings on ONE implementation instead of three. Without it the
        // typechecker accepts `h.g(1)` and codegen emits a call with the wrong
        // arity: measured, `Incorrect number of arguments passed to called
        // function` from the module verifier, with the interpreter meanwhile
        // answering correctly — a run-vs-build divergence rather than a
        // missing feature.
        //
        // Before the recursion, so a spliced default is lowered exactly like an
        // argument the author wrote.
        if matches!(expr.kind, ExprKind::MethodCall { .. }) {
            // The call's own list where copies of one default body share the
            // span (B-2026-11-23-8).
            if let Some(filled) = self.tc.method_default_fill(expr).map(<[_]>::to_vec) {
                if let ExprKind::MethodCall { args, .. } = &mut expr.kind {
                    // Also when no argument was left out but labeled ones
                    // were written out of declaration order (named
                    // parameters). Comparing labels rather than lengths keeps
                    // a second visit from splicing the plan over arguments
                    // already lowered.
                    let labels = |a: &[crate::ast::CallArg]| -> Vec<Option<String>> {
                        a.iter().map(|x| x.label.clone()).collect()
                    };
                    if args.len() < filled.len() || labels(args) != labels(&filled) {
                        *args = filled;
                    }
                }
            }
        }
        // Recurse into sub-expressions first.
        match &mut expr.kind {
            ExprKind::Binary { left, right, .. } => {
                self.lower_expr(left);
                self.lower_expr(right);
            }
            ExprKind::Unary { operand, .. } => self.lower_expr(operand),
            ExprKind::Question(inner) => self.lower_expr(inner),
            ExprKind::OptionalChain { object, args, .. } => {
                self.lower_expr(object);
                if let Some(args) = args {
                    for a in args {
                        self.lower_expr(&mut a.value);
                    }
                }
            }
            ExprKind::NilCoalesce { left, right } => {
                self.lower_expr(left);
                self.lower_expr(right);
            }
            ExprKind::Call { callee, args } => {
                // B-2026-08-27-1 — retarget a direct `T.from(x)` /
                // `T.try_from(x)` onto the impl its ARGUMENT selected. With two
                // `impl From[_] for T`, the group is qualified and neither
                // member owns the bare `T.from` symbol any more, so the written
                // path resolves to nothing; the typechecker recorded which impl
                // won, and this is where that choice becomes the callee.
                if let Some(seg) = self
                    .tc
                    .assoc_conversion_dispatch
                    .get(&SpanKey::from_span(&self_span))
                    .cloned()
                {
                    if let ExprKind::Path { segments, .. } = &mut callee.kind {
                        if segments.len() == 2 {
                            segments[0] = seg;
                        }
                    }
                }
                self.lower_expr(callee);
                // `collect_all` auto-thunking (design.md § Concurrency
                // Semantics — "closure wrappers optional"): wrap each
                // bare-expression branch `e` as `|| e` so the
                // typechecker-validated branches reach codegen / the
                // interpreter uniformly as zero-arg closures. Explicit
                // `|| …` branches are already closures and are left
                // untouched. `infer_collect_all` (which runs *before*
                // lowering) accepts the bare form by using the expression's
                // own type, so the synthesized closure's return type matches.
                let is_collect_all =
                    matches!(&callee.kind, ExprKind::Identifier(n) if n == "collect_all");
                for a in args.iter_mut() {
                    self.lower_expr(&mut a.value);
                    if is_collect_all && !matches!(&a.value.kind, ExprKind::Closure { .. }) {
                        let span = a.value.span;
                        let inner = std::mem::replace(
                            &mut a.value,
                            Expr {
                                id: crate::ids::NodeId::DUMMY,
                                kind: ExprKind::Tuple(Vec::new()),
                                span,
                            },
                        );
                        a.value = Expr {
                            id: crate::ids::NodeId::DUMMY,
                            kind: ExprKind::Closure {
                                params: Vec::new(),
                                capture_mode: None,
                                prefix_span: None,
                                body: Box::new(inner),
                            },
                            span,
                        };
                    }
                }
            }
            ExprKind::MethodCall {
                object,
                args,
                method,
                ..
            } => {
                self.lower_expr(object);
                for a in args {
                    self.lower_expr(&mut a.value);
                }
                // B-2026-07-16-14: canonicalize DIRECT iterator terminals on an
                // iterable collection receiver — `v.sum()` / `.product()` /
                // `.max()` / `.min()` — into the `.iter().<terminal>()` chain
                // the backends implement (the interpreter's iterator pipeline
                // and codegen's fused-chain peel both key on the `iter()` hop).
                // The typechecker already typed THIS call via
                // `infer_iterator_method` (its span-keyed terminal metadata is
                // against the outer MethodCall span, which this rewrite keeps —
                // only the receiver gains a synthetic `iter()` node). Gated on
                // the receiver's RECORDED type being an iterable collection:
                // an Iterator/Peekable/Range receiver is already canonical, and
                // an unrecorded span is left alone (codegen's loud dispatch
                // error stays the fail-closed path).
                if matches!(method.as_str(), "sum" | "product" | "max" | "min") {
                    // Ask the typechecker's routing arm directly rather than
                    // re-deriving its decision from a receiver-type name.
                    //
                    // B-2026-08-11-19: this used to read
                    // `method_callee_types[SpanKey::from_span(expr_span)]` and
                    // test for a "Vec"/"VecDeque" head. That map is keyed by
                    // the call's own span, which the parser sets equal to the
                    // RECEIVER's span — so every call in a chain collapses to
                    // one key and the last write wins. For
                    // `xs.max().unwrap().to_string()` the entry ended up
                    // `i64.to_string`, the head test failed, no `.iter()` was
                    // inserted, and both backends then reported the raw `max`
                    // as an unsupported method — blaming `max`, which was
                    // fine, for a defect in the surrounding chain. Nothing
                    // about the concat in the original report mattered; one
                    // extra chained call was enough.
                    //
                    // `direct_iter_terminals` is keyed by the closing-paren
                    // span, a leaf no outer expression aliases, and is
                    // populated at the one place that actually makes the
                    // Vec/VecDeque narrowing decision — so the two sides can
                    // no longer disagree about it.
                    let recv_is_iterable_collection = self
                        .tc
                        .direct_iter_terminals
                        .contains(&SpanKey::from_span(&object.span));
                    if recv_is_iterable_collection {
                        let recv_span = object.span;
                        let inner = std::mem::replace(
                            &mut **object,
                            Expr {
                                id: crate::ids::NodeId::DUMMY,
                                kind: ExprKind::Tuple(Vec::new()),
                                span: recv_span,
                            },
                        );
                        **object = Expr {
                            id: crate::ids::NodeId::DUMMY,
                            kind: ExprKind::MethodCall {
                                object: Box::new(inner),
                                method: "iter".to_string(),
                                turbofish: None,
                                args: Vec::new(),
                                args_close_span: recv_span,
                            },
                            span: recv_span,
                        };
                    }
                }
            }
            ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
                self.lower_expr(object);
            }
            ExprKind::Index { object, index } => {
                self.lower_expr(object);
                self.lower_expr(index);
            }
            ExprKind::Block(b) | ExprKind::Comptime(b) => self.lower_block(b),
            ExprKind::If {
                condition,
                then_block,
                else_branch,
            } => {
                self.lower_expr(condition);
                self.lower_block(then_block);
                if let Some(eb) = else_branch {
                    self.lower_expr(eb);
                }
            }
            ExprKind::IfLet {
                pattern,
                value,
                then_block,
                else_branch,
            } => {
                if matches!(value.kind, ExprKind::SelfValue) {
                    self.bind_receiver_wildcards(pattern);
                }
                self.lower_expr(value);
                self.lower_block(then_block);
                if let Some(eb) = else_branch {
                    self.lower_expr(eb);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                if matches!(scrutinee.kind, ExprKind::SelfValue) {
                    for arm in arms.iter_mut() {
                        self.bind_receiver_wildcards(&mut arm.pattern);
                    }
                }
                self.lower_expr(scrutinee);
                for arm in arms {
                    if let Some(g) = &mut arm.guard {
                        self.lower_expr(g);
                    }
                    self.lower_expr(&mut arm.body);
                }
            }
            ExprKind::While {
                condition, body, ..
            } => {
                self.lower_expr(condition);
                self.lower_block(body);
            }
            ExprKind::WhileLet {
                pattern,
                value,
                body,
                ..
            } => {
                if matches!(value.kind, ExprKind::SelfValue) {
                    self.bind_receiver_wildcards(pattern);
                }
                self.lower_expr(value);
                self.lower_block(body);
            }
            ExprKind::For { iterable, body, .. } => {
                self.lower_expr(iterable);
                self.lower_block(body);
            }
            ExprKind::Loop { body, .. } => self.lower_block(body),
            ExprKind::LabeledBlock { body, .. } => self.lower_block(body),
            ExprKind::Closure { body, .. } => self.lower_expr(body),
            ExprKind::Return(opt) => {
                if let Some(e) = opt {
                    self.lower_expr(e);
                }
            }
            ExprKind::Break { value, .. } => {
                if let Some(e) = value {
                    self.lower_expr(e);
                }
            }
            ExprKind::Continue { .. } => {}
            ExprKind::Tuple(es) => {
                for e in es {
                    self.lower_expr(e);
                }
            }
            ExprKind::ArrayLiteral(es) => {
                for e in es {
                    self.lower_expr(e);
                }
                // A bare `[e1, e2, …]` literal defaults to `Vec[T]` (the
                // typechecker's synthesis-mode rule); only an `Array[T, N]`
                // annotation makes it a fixed array. Codegen's
                // `compile_array_literal` always emits a fixed `[N x T]`
                // aggregate — correct ONLY for the Array case. For the Vec
                // default that aggregate is the wrong shape (a `{ptr,len,cap}`
                // heap Vec is needed), so a `return`/call-arg/`.push` against
                // it mismatches (LLVM verification failure or a segfault on
                // the array bytes read as a Vec header). Canonicalize the Vec
                // case to the `Vec[…]` prefix form, which codegen already
                // materializes as a real heap-backed Vec via
                // `compile_vec_prefix_literal`. The fixed-array case (typed
                // `Array[T, N]`, recorded as `Type::Array`) is left untouched.
                // Mirror-image of the `Array[…]` → ArrayLiteral
                // canonicalization in the PrefixCollectionLiteral arm.
                //
                // B-2026-09-15-22 — `VecDeque` takes this canonicalization
                // too. The gate read `name == "Vec"`, so a literal recorded as
                // `VecDeque[T]` stayed an `ArrayLiteral` and codegen emitted
                // the fixed `[N x T]` aggregate the paragraph above calls the
                // wrong shape — and the failure was exactly the one it
                // predicts, "a segfault on the array bytes read as a Vec
                // header". Measured: `let v: Array[VecDeque[i64], 1] = [[1]];`
                // wrote 8 bytes (`[1 x i64]`) into a 24-byte
                // `[1 x {ptr,len,cap}]` slot, leaving `len`/`cap`
                // uninitialized, so the scope-exit drop walked a garbage
                // length (hang at N = 1) or freed a garbage pointer (SIGSEGV
                // at N = 2) AFTER printing the correct output.
                //
                // Only a NESTED literal depended on this: an annotated `let`
                // builds the handle in its own arm, which is why
                // `let v: VecDeque[i64] = [1, 2, 3];` was always correct and
                // only an element position faulted.
                //
                // The synthesized `type_name` is "Vec", not "VecDeque", and
                // that is deliberate: the two share one `{ptr, len, cap}`
                // representation by construction (see the `Vec`/`VecDeque`
                // `new` arm in `assoc_call.rs`), this rewrite exists solely to
                // select the heap-handle construction, and
                // `compile_vec_prefix_literal` is reached from a `type_name ==
                // "Vec"` dispatch. The expression's RECORDED TYPE in
                // `expr_types` is untouched and still says `VecDeque[T]`, so
                // every type-driven decision downstream — including
                // `push_front`/`pop_front` lowering, which keys on the
                // BINDING, not on this literal — is unaffected. Emitting
                // "VecDeque" here would instead need a second dispatch arm and
                // would synthesize a prefix form the parser cannot produce
                // (B-2026-09-15-25).
                let is_vec = matches!(
                    self.tc.expr_types.get(&SpanKey::from_span(&expr.span)),
                    Some(Type::Named { name, .. }) if name == "Vec" || name == "VecDeque"
                );
                if is_vec {
                    if let ExprKind::ArrayLiteral(items) = &mut expr.kind {
                        let items = std::mem::take(items);
                        expr.kind = ExprKind::PrefixCollectionLiteral {
                            type_name: "Vec".to_string(),
                            items,
                        };
                    }
                }
            }
            ExprKind::RepeatLiteral { value, count, .. } => {
                self.lower_expr(value);
                self.lower_expr(count);
            }
            ExprKind::PrefixCollectionLiteral { items, .. } => {
                for e in items {
                    self.lower_expr(e);
                }
                // `Array[e1, e2, …]` is just the prefix-named form of the
                // bare `[e1, e2, …]` array literal — canonicalize it here so
                // codegen has a single ArrayLiteral arm to handle. Vec / Set
                // / Map prefix forms stay as PrefixCollectionLiteral; their
                // codegen paths consume the type-name marker.
                if let ExprKind::PrefixCollectionLiteral { type_name, items } = &mut expr.kind {
                    if type_name == "Array" {
                        let lowered_items = std::mem::take(items);
                        expr.kind = ExprKind::ArrayLiteral(lowered_items);
                    } else if type_name == "VecDeque" {
                        // `VecDeque[e1, e2, …]` is the `Vec` prefix form under
                        // another name: the two share one `{ptr, len, cap}`
                        // representation by construction (the `Vec`/`VecDeque`
                        // `new` arm in `assoc_call.rs`), and codegen reaches
                        // `compile_vec_prefix_literal` from a
                        // `type_name == "Vec"` dispatch. Rename rather than
                        // add a second dispatch arm — the same trade the
                        // `ArrayLiteral` canonicalization above makes for a
                        // nested `VecDeque` literal, whose comment names this
                        // row as the reason the case could not arise yet.
                        //
                        // B-2026-09-15-25 — until the parser learned the
                        // spelling, no `PrefixCollectionLiteral` could carry
                        // `VecDeque`; the moment it could, codegen met it with
                        // `no handler for expression kind
                        // PrefixCollectionLiteral` while `--interp` ran it
                        // fine, so the new syntax was born run-vs-build split.
                        // The expression's RECORDED TYPE in `expr_types` is
                        // untouched and still says `VecDeque[T]`, so
                        // `push_front` / `pop_front` lowering — which keys on
                        // the BINDING — is unaffected.
                        *type_name = "Vec".to_string();
                    }
                }
            }
            ExprKind::MapLiteral { entries: pairs, .. } => {
                for (k, v) in pairs {
                    self.lower_expr(k);
                    self.lower_expr(v);
                }
            }
            ExprKind::StructLiteral { fields, spread, .. } => {
                for f in fields {
                    self.lower_expr(&mut f.value);
                }
                if let Some(s) = spread {
                    self.lower_expr(s);
                }
            }
            ExprKind::Pipe { left, right } => {
                self.lower_expr(left);
                self.lower_expr(right);
            }
            ExprKind::Cast { expr: inner, .. } => self.lower_expr(inner),
            ExprKind::Range { start, end, .. } => {
                if let Some(s) = start {
                    self.lower_expr(s);
                }
                if let Some(e) = end {
                    self.lower_expr(e);
                }
            }
            ExprKind::Unsafe(b) | ExprKind::Try(b) | ExprKind::Seq(b) | ExprKind::Par(b) => {
                self.lower_block(b)
            }
            ExprKind::Lock { body, .. } => self.lower_block(body),
            ExprKind::Providers { bindings, body } => {
                for b in bindings {
                    self.lower_expr(&mut b.value);
                }
                self.lower_block(body);
            }
            // f-string interpolations — recurse into each interpolated
            // expression so operators inside `f"{a / b}"` are lowered to their
            // typed trait-method calls just like anywhere else. Without this the
            // parts were treated as opaque leaves, so a `u64` op inside an
            // f-string never reached the signedness-aware `u64.div`/`u64.gt`/…
            // rewrite and codegen fell back to its always-signed raw-`Binary`
            // path — a silent wrong result under `build` for unsigned-64 ops
            // (`f"{hi / 2}"` printed the signed quotient). The interpreter was
            // unaffected (it evaluates the raw `Binary` with a span-threaded
            // unsigned hint), so this closes a `run`/`build` divergence.
            // B-2026-07-04-8.
            ExprKind::InterpolatedStringLit(parts) => {
                for part in parts.iter_mut() {
                    if let ParsedInterpolationPart::Expr(e, _) = part {
                        self.lower_expr(e);
                    }
                }
            }
            // Leaf nodes — nothing to recurse into.
            ExprKind::Integer(_, _)
            | ExprKind::Float(_, _)
            | ExprKind::CharLit(_)
            | ExprKind::ByteLit(_)
            | ExprKind::ByteStringLit(_)
            | ExprKind::StringLit(_)
            | ExprKind::CStringLit { .. }
            | ExprKind::Bool(_)
            | ExprKind::Identifier(_)
            | ExprKind::Path { .. }
            | ExprKind::SelfValue
            | ExprKind::SelfType
            | ExprKind::PipePlaceholder
            | ExprKind::OffsetOf { .. }
            | ExprKind::Error => {}
        }

        // B-2026-07-12-21 / B-2026-07-12-23: a direct `match <fresh-temp>` whose
        // scrutinee is an `Option`/`Result` carrying a *shared* (RC) payload
        // LEAKS the extracted node once per match — the fresh-temp scrutinee's
        // drop is resolved from the erased generic `Option`/`Result` layout
        // (all-`None` drop-kinds), so the retained rc is never released. Both an
        // index read (`vec[i]`, B-21) and a call return (`take()`, B-23) hit
        // this: the index read deep-clones (rc-INC), and a call that rebuilds
        // its Option through a returning arm (`Some(n) => Some(n)`) hands back an
        // owned +1 the caller's match never drops. A let-bound scrutinee
        // (`let e = <expr>; match e`) is clean: the binding carries the CONCRETE
        // type, so its cleanup releases the retained rc correctly. Rewrite the
        // direct form into the proven-clean let-bound form. Gated to shared
        // payloads (String/Vec/box payloads are already balanced — the concrete
        // drop is reached through their own layouts), so no working case is
        // perturbed.
        self.bind_shared_index_match_scrutinee(expr);

        // Then rewrite this node if it's an operator we lower.
        if let Some(rewritten) = self.try_rewrite(expr) {
            expr.kind = rewritten;
        }
    }

    /// B-2026-07-12-21 / B-2026-07-12-23 rewrite: `match <fresh-temp> { arms }`
    /// where the scrutinee is a bare index-read (`vec[i]`, B-21) or a free
    /// function call (`take()`, B-23) of an `Option`/`Result` with a shared (RC)
    /// payload becomes `{ let __karac_msc_… : <ScrutTy> = <expr>; match
    /// __karac_msc_… { arms } }`. The synthetic binding carries an explicit
    /// type annotation so codegen resolves the concrete payload drop from the
    /// annotation (the typechecker never saw this binding, so there is no
    /// `expr_types` entry to key on). Semantically identical to the direct form
    /// — the scrutinee is evaluated exactly once either way — so the interpreter
    /// and both codegen paths agree.
    ///
    /// Scoped to `Index` and `Call` scrutinees: a `vec.pop()` / `pop_back` /
    /// `pop_front` MethodCall returns `Option[Option[shared]]` (heap-boxed) and
    /// is already balanced by the fresh-temp boxed-enum drop path
    /// (`track_freshtemp_boxed_enum_scrutinee`, B-2026-07-12-4), so it is left
    /// untouched here.
    fn bind_shared_index_match_scrutinee(&self, expr: &mut Expr) {
        let ExprKind::Match { scrutinee, .. } = &expr.kind else {
            return;
        };
        if !matches!(
            scrutinee.kind,
            ExprKind::Index { .. } | ExprKind::Call { .. }
        ) {
            return;
        }
        let key = SpanKey::from_span(&scrutinee.span);
        let Some(ty) = self.tc.expr_types.get(&key) else {
            return;
        };
        if !Self::is_shared_bearing_option_result(ty) {
            return;
        }
        let scrut_ty_expr = TypeChecker::type_to_type_expr(ty);

        let outer_span = expr.span;
        let ExprKind::Match { scrutinee, arms } =
            std::mem::replace(&mut expr.kind, ExprKind::Error)
        else {
            unreachable!("guarded by the match above");
        };
        let scrut_expr = *scrutinee;
        let scrut_span = scrut_expr.span;
        let binding = format!("__karac_msc_{}_{}", scrut_span.offset, scrut_span.length);

        let let_stmt = Stmt {
            id: crate::ids::NodeId::DUMMY,
            kind: StmtKind::Let {
                is_mut: false,
                pattern: Pattern {
                    id: crate::ids::NodeId::DUMMY,
                    kind: PatternKind::Binding(binding.clone()),
                    span: scrut_span,
                },
                ty: Some(scrut_ty_expr),
                value: scrut_expr,
            },
            span: scrut_span,
        };
        let inner_match = Expr {
            id: crate::ids::NodeId::DUMMY,
            kind: ExprKind::Match {
                scrutinee: Box::new(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    kind: ExprKind::Identifier(binding),
                    span: scrut_span,
                }),
                arms,
            },
            span: outer_span,
        };
        expr.kind = ExprKind::Block(Block {
            stmts: vec![let_stmt],
            final_expr: Some(Box::new(inner_match)),
            span: outer_span,
        });
    }

    /// True when `ty` is `Option[…]` / `Result[…]` and any type argument is (or
    /// recursively contains) a `shared` (RC) type — the payload shape whose
    /// erased-layout fresh-temp match scrutinee leaks (B-2026-07-12-21).
    fn is_shared_bearing_option_result(ty: &Type) -> bool {
        let Type::Named { name, args } = ty else {
            return false;
        };
        if name != "Option" && name != "Result" {
            return false;
        }
        args.iter().any(Self::type_contains_shared)
    }

    /// Whether `ty` is or transitively contains a `shared` (RC) type.
    fn type_contains_shared(ty: &Type) -> bool {
        match ty {
            Type::Shared(_) => true,
            Type::Named { args, .. } => args.iter().any(Self::type_contains_shared),
            Type::Tuple(elems) => elems.iter().any(Self::type_contains_shared),
            Type::Array { element, .. }
            | Type::Slice { element, .. }
            | Type::Ref(element)
            | Type::MutRef(element) => Self::type_contains_shared(element),
            _ => false,
        }
    }

    /// Inspect an expression and return a rewritten `ExprKind` if it's an
    /// operator that should be lowered to a trait-method call. v1: arithmetic
    /// binary ops + unary `Neg` only.
    fn try_rewrite(&self, expr: &Expr) -> Option<ExprKind> {
        match &expr.kind {
            ExprKind::Binary { op, left, right } => {
                self.rewrite_binary(op, left, right, &expr.span)
            }
            ExprKind::Unary { op, operand } => self.rewrite_unary(op, operand, &expr.span),
            ExprKind::MethodCall {
                object,
                method,
                args,
                ..
            } => self
                .rewrite_into_call(object, method, args, &expr.span)
                .or_else(|| self.rewrite_try_into_call(object, method, args, &expr.span))
                .or_else(|| self.rewrite_parse_call(object, method, args, &expr.span)),
            ExprKind::Call { callee, args } => self
                .rewrite_vec_from_iter(callee, args, &expr.span)
                .or_else(|| self.rewrite_path_call_to_method_call(callee, args, &expr.span))
                .or_else(|| self.rewrite_bare_assoc_fn_call(callee, args, &expr.span))
                .or_else(|| self.rewrite_enum_literal_method_call(callee, args, &expr.span)),
            _ => None,
        }
    }

    /// B-2026-07-13-4: a method called directly on an enum UNIT-VARIANT LITERAL
    /// — `Dir.North.code()` — parses as `Call(Path([Enum, Variant, method]))`.
    /// The typechecker accepts it, but neither backend dispatches a method whose
    /// receiver is a bare enum-literal path: codegen keys instance-method
    /// dispatch on an IDENTIFIER receiver (to resolve its type via
    /// `var_type_names`) and the interpreter has no evaluation rule for the
    /// 3-segment path-call shape. Materialize the receiver into a fresh local —
    /// `{ let __recv = Enum.Variant; __recv.method(args) }` — reducing it to the
    /// already-supported identifier-receiver method call (the same block-
    /// materialize the shared-index match-scrutinee rewrite uses). Runs after
    /// the args are lowered (bottom-up traversal), so the moved args are final.
    /// Gated to a UNIT variant of a known enum: a payload-carrying variant
    /// literal (`Opt.Yes(x).m()`) and a genuine `module.Sub.fn()` path are left
    /// untouched.
    fn rewrite_enum_literal_method_call(
        &self,
        callee: &Expr,
        args: &[CallArg],
        span: &Span,
    ) -> Option<ExprKind> {
        let ExprKind::Path {
            segments,
            generic_args: None,
        } = &callee.kind
        else {
            return None;
        };
        if segments.len() != 3 {
            return None;
        }
        let einfo = self.tc.enum_info.get(&segments[0])?;
        let is_unit_variant = einfo
            .variants
            .iter()
            .any(|(n, vi)| n == &segments[1] && matches!(vi, VariantTypeInfo::Unit));
        if !is_unit_variant {
            return None;
        }
        // Deterministic, collision-free fresh name from the call site span.
        let recv = format!("__karac_elm_{}_{}", span.offset, span.length);
        let enum_lit = Expr {
            id: crate::ids::NodeId::DUMMY,
            kind: ExprKind::Path {
                segments: vec![segments[0].clone(), segments[1].clone()],
                generic_args: None,
            },
            span: callee.span,
        };
        // Annotate the synthesized binding with the enum type so codegen —
        // which never saw this binding at type-check time — records
        // `var_type_names[__recv] = Enum` and resolves the method impl (mirrors
        // the shared-index match-scrutinee rewrite, which annotates the same
        // way). Without the annotation codegen can't type the fresh local and
        // the dispatch falls through.
        let enum_ty = TypeExpr {
            kind: TypeKind::Path(PathExpr {
                segments: vec![segments[0].clone()],
                generic_args: None,
                effect_args: None,
                span: callee.span,
            }),
            span: callee.span,
        };
        let let_stmt = Stmt {
            id: crate::ids::NodeId::DUMMY,
            kind: StmtKind::Let {
                is_mut: false,
                pattern: Pattern {
                    id: crate::ids::NodeId::DUMMY,
                    kind: PatternKind::Binding(recv.clone()),
                    span: callee.span,
                },
                ty: Some(enum_ty),
                value: enum_lit,
            },
            span: *span,
        };
        let mcall = Expr {
            id: crate::ids::NodeId::DUMMY,
            kind: ExprKind::MethodCall {
                object: Box::new(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    kind: ExprKind::Identifier(recv),
                    span: callee.span,
                }),
                method: segments[2].clone(),
                turbofish: None,
                args: args.to_vec(),
                args_close_span: *span,
            },
            span: *span,
        };
        Some(ExprKind::Block(Block {
            stmts: vec![let_stmt],
            final_expr: Some(Box::new(mcall)),
            span: *span,
        }))
    }

    /// Rewrite `Call(Path([X, method]), args)` to
    /// `MethodCall { object: Identifier(X), method, args }` when the
    /// typechecker flagged the call span in `path_call_method_dispatch`.
    /// The parser produces the `Call(Path)` shape for any uppercase-leading
    /// `X.method(args)` (see `src/parser/exprs.rs` 1298–1326); the
    /// typechecker disambiguates against the env in `infer_call`'s
    /// dispatch and routes value-binding receivers through
    /// `infer_method_call`. This rewrite collapses the AST node to the
    /// MethodCall shape downstream phases already handle, so codegen's
    /// `compile_assoc_call` (which would otherwise try to dispatch
    /// `X.method` as a Type-associated call and fall back to `const 0`)
    /// never sees the value-binding case. Tried before
    /// `rewrite_bare_assoc_fn_call` so the two patterns don't conflict
    /// for shapes that the typechecker decided are method calls.
    fn rewrite_path_call_to_method_call(
        &self,
        callee: &Expr,
        args: &[CallArg],
        span: &Span,
    ) -> Option<ExprKind> {
        if !self
            .tc
            .path_call_method_dispatch
            .contains(&SpanKey::from_span(span))
        {
            return None;
        }
        let ExprKind::Path { segments, .. } = &callee.kind else {
            return None;
        };
        if segments.len() < 2 {
            return None;
        }
        // B-2026-08-17-21: middle segments (3+-segment paths — the
        // `ORIGIN.x.to_string()` field-then-method shape) become a
        // `FieldAccess` chain on the receiver, mirroring the synthesized
        // object the typechecker routed through `infer_method_call`. Only
        // spans the typechecker flagged reach here, so Type-rooted paths
        // (`Dir.North.code()`, `Vec.new()`) are never rewritten.
        // The receiver and `)` spans the typechecker gave the call
        // (`Span::path_call_parts`).
        let (first, close) = Span::path_call_parts(span, &segments[0]);
        let mut object = Expr {
            id: crate::ids::NodeId::DUMMY,
            span: first,
            kind: ExprKind::Identifier(segments[0].clone()),
        };
        for field in &segments[1..segments.len() - 1] {
            object = Expr {
                id: crate::ids::NodeId::DUMMY,
                span: callee.span,
                kind: ExprKind::FieldAccess {
                    object: Box::new(object),
                    field: field.clone(),
                },
            };
        }
        // The path's node, which the typechecker gave the receiver it
        // synthesised (B-2026-10-24-40).
        object.id = callee.id;
        Some(ExprKind::MethodCall {
            object: Box::new(object),
            method: segments[segments.len() - 1].clone(),
            turbofish: None,
            args: args.to_vec(),
            args_close_span: close,
        })
    }

    /// B-2026-08-26-22 — `Vec.from_iter(it)` / `Vec.try_from_iter(it)` become
    /// `it.collect()`, which is the whole of their implementation.
    ///
    /// Both backends already build a `Vec` from an arbitrary iterator for
    /// `collect`, across ranges, adaptor chains and `.iter()` sources. Giving
    /// `from_iter` its own lowering would mean a second implementation to keep
    /// in step for no behavioural difference, so it gets the SAME one — the
    /// "exact alias" discipline `Vec.extend` / `extend_from_slice` already
    /// follow. The typechecker types `from_iter` by inferring this same
    /// synthetic `collect()`, so the rewrite cannot change a program's type.
    ///
    /// `try_from_iter` is NOT handled here and is not registered as a
    /// companion at all: `collect`'s codegen grows its accumulator through the
    /// panicking allocator, so a companion built on this rewrite would return
    /// `Ok` unconditionally and abort inside `collect` on real OOM. See
    /// `fallible_alloc.rs`.
    fn rewrite_vec_from_iter(
        &self,
        callee: &Expr,
        args: &[CallArg],
        span: &Span,
    ) -> Option<ExprKind> {
        let ExprKind::Path { segments, .. } = &callee.kind else {
            return None;
        };
        if segments.len() != 2 || segments[0] != "Vec" || args.len() != 1 {
            return None;
        }
        if segments[1] != "from_iter" {
            return None;
        }
        Some(ExprKind::MethodCall {
            object: Box::new(args[0].value.clone()),
            method: "collect".to_string(),
            turbofish: None,
            args: Vec::new(),
            args_close_span: *span,
        })
    }

    /// Rewrite a bare-identifier associated-function call (`name(args)`) to
    /// `Target.name(args)` when the typechecker resolved the target via
    /// expected-type inference. Backed by `bare_assoc_fn_targets` populated in
    /// `try_apply_expected_assoc_fn_inference`. The rewritten call dispatches
    /// through the existing impl table at the interpreter / codegen layer.
    fn rewrite_bare_assoc_fn_call(
        &self,
        callee: &Expr,
        args: &[CallArg],
        span: &Span,
    ) -> Option<ExprKind> {
        let name = match &callee.kind {
            ExprKind::Identifier(n) => n.clone(),
            _ => return None,
        };
        let target = self
            .tc
            .bare_assoc_fn_targets
            .get(&SpanKey::from_span(span))?
            .clone();
        let new_callee = Box::new(Expr {
            id: crate::ids::NodeId::DUMMY,
            span: callee.span,
            kind: ExprKind::Path {
                segments: vec![target, name],
                generic_args: None,
            },
        });
        Some(ExprKind::Call {
            callee: new_callee,
            args: args.to_vec(),
        })
    }

    /// Rewrite `x.into()` to `Target.from(x)` when the typechecker recorded a
    /// target type in `into_conversions`. The `Into` blanket impl is purely a
    /// lowering rewrite — no impl entries are materialized at type-check time.
    fn rewrite_into_call(
        &self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Option<ExprKind> {
        if method != "into" || !args.is_empty() {
            return None;
        }
        let target = self.tc.into_conversions.get(&SpanKey::from_span(span))?;
        // Wrapping conversions (design.md § Conversion Traits): the typechecker
        // records the bare enum name `Option` / `Result` for the
        // `From[T] for Option[T]` / `From[T] for Result[T, E]` blankets. There
        // is no `Option.from` / `Result.from` method — build the `Some(x)` /
        // `Ok(x)` variant constructor directly. Downstream this is
        // indistinguishable from a hand-written `Some(x)` / `Ok(x)`, so every
        // existing enum-construction path (interpreter + codegen) applies and
        // the `Result` `E` type resolves from the surrounding annotation.
        match target.as_str() {
            "Option" => return Some(call_ident("Some", object.clone())),
            "Result" => return Some(call_ident("Ok", object.clone())),
            _ => {}
        }
        Some(call_path(
            vec![target.clone(), "from".to_string()],
            vec![object.clone()],
        ))
    }

    /// Rewrite a string-receiver `s.parse()` to the existing type-receiver
    /// `T.parse(s)` when the typechecker recorded a target numeric type in
    /// `parse_conversions` (from an expected `Option[T]`). Purely the
    /// Rust-familiar sugar — the rewritten call reuses the `<int>.parse` /
    /// `f64.parse` interpreter + codegen paths verbatim.
    fn rewrite_parse_call(
        &self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Option<ExprKind> {
        if method != "parse" || !args.is_empty() {
            return None;
        }
        let target = self.tc.parse_conversions.get(&SpanKey::from_span(span))?;
        // Rewrite to the PATH-call form `T.parse(s)` — `Call(Path([T, parse]))`.
        // A path callee has no *receiver* for the ownership checker's MethodCall
        // consume path to fire on (a synthetic `Identifier("i64")` receiver would
        // be spuriously consumed — the String receiver's recorded self-mode
        // firing on the rewritten type receiver). Codegen already services this
        // form; the interpreter's `<numeric>.parse` path rule is added alongside.
        Some(call_path(
            vec![target.clone(), "parse".to_string()],
            vec![object.clone()],
        ))
    }

    /// Rewrite `x.try_into()` to `Target.try_from(x)` when the typechecker
    /// recorded a target type in `try_into_conversions`. Same desugar
    /// architecture as `rewrite_into_call` — `TryInto` is not materialized
    /// in the impl table; user impls `TryFrom` and the desugar routes
    /// through it.
    fn rewrite_try_into_call(
        &self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Option<ExprKind> {
        if method != "try_into" || !args.is_empty() {
            return None;
        }
        let target = self
            .tc
            .try_into_conversions
            .get(&SpanKey::from_span(span))?;
        Some(call_path(
            vec![target.clone(), "try_from".to_string()],
            vec![object.clone()],
        ))
    }

    fn rewrite_binary(
        &self,
        op: &BinOp,
        left: &Expr,
        right: &Expr,
        _span: &Span,
    ) -> Option<ExprKind> {
        let method = match op {
            BinOp::Add => "add",
            BinOp::Sub => "sub",
            BinOp::Mul => "mul",
            BinOp::Div => "div",
            BinOp::Mod => "rem",
            BinOp::Eq => "eq",
            BinOp::NotEq => "ne",
            BinOp::Lt => "lt",
            BinOp::LtEq => "le",
            BinOp::Gt => "gt",
            BinOp::GtEq => "ge",
            BinOp::BitAnd => "bitand",
            BinOp::BitOr => "bitor",
            BinOp::BitXor => "bitxor",
            BinOp::Shl => "shl",
            BinOp::Shr => "shr",
            // Defer: logical (short-circuit), range (constructs Range type).
            BinOp::And | BinOp::Or | BinOp::Range | BinOp::RangeInclusive => return None,
        };

        let lhs_ty = self.type_at(left)?;
        let rhs_ty = self.type_at(right)?;
        // Homogeneity: only lower when both operands are the same type.
        // Mixed-numeric arithmetic (`i32 + i64`) currently fails typecheck
        // — once widening is wired, this constraint can relax.
        if lhs_ty != rhs_ty {
            return None;
        }
        // A comparison between two TYPE PARAMS (`a < b` inside `fn f[T: Ord]`,
        // or `self.xs[i] > self.xs[j]` in `impl[T: Ord] PriorityQueue[T]`).
        // `target_type_name` just below resolves only CONCRETE operands, so this
        // survived unlowered into both backends and died there —
        // "operator 'Lt' is not defined for operands of type 'Struct'" and
        // "Unsupported struct binary op: Gt". `PriorityQueue` was the shipping
        // casualty: it worked for `#[derive(Ord)]`, whose ordering reaches the
        // declaration-order comparator without passing through here, and failed
        // for every hand-written impl (B-2026-08-26-24).
        //
        // A METHOD call is what makes this lowerable before monomorphization:
        // it dispatches on the receiver, so no `T` needs substituting and the
        // same emitted AST works in the tree-walk interpreter and in each
        // monomorph. Verified by hand first — `a.cmp(b).is_lt()` written
        // directly in a `T: Ord` body already ran and built correctly on both
        // backends, which is what made this the small fix rather than a
        // deferred-rewrite pass.
        if matches!(op, BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq) {
            if let Type::TypeParam(param) = &lhs_ty {
                if let Some(cmp_method) = self.type_param_comparator(param) {
                    let cmp_call = Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span: left.span,
                        kind: ExprKind::MethodCall {
                            object: Box::new(left.clone()),
                            method: cmp_method.to_string(),
                            turbofish: None,
                            args: vec![CallArg {
                                label: None,
                                mut_marker: false,
                                mut_marker_span: None,
                                span: right.span,
                                value: right.clone(),
                            }],
                            args_close_span: right.span,
                        },
                    };
                    return Some(ExprKind::MethodCall {
                        object: Box::new(cmp_call),
                        method: format!("is_{method}"),
                        turbofish: None,
                        args: Vec::new(),
                        args_close_span: right.span,
                    });
                }
            }
        }

        let target = target_type_name(lhs_ty, op, self.tc)?;

        // User impls of `Eq` conventionally provide only `eq`; mirror the
        // Rust/std convention and desugar `!=` to `!eq(a, b)` on Named
        // operand types. Primitive types always have `ne` registered in the
        // stdlib impl table, so they dispatch directly.
        if matches!(op, BinOp::NotEq) && matches!(lhs_ty, Type::Named { .. } | Type::Shared(_)) {
            let eq_call = Expr {
                id: crate::ids::NodeId::DUMMY,
                span: left.span,
                kind: call_path(
                    vec![target, "eq".to_string()],
                    vec![left.clone(), right.clone()],
                ),
            };
            return Some(ExprKind::Unary {
                op: UnaryOp::Not,
                operand: Box::new(eq_call),
            });
        }

        // Ordering operators on a user type: `trait Ord` declares only `cmp`
        // and `trait PartialOrd` only `partial_cmp`, so the direct
        // `T.lt(a, b)` form below lands on a method no idiomatic impl
        // defines. Route through the comparator the impl actually supplies
        // (B-2026-08-26-10); `ordering_dispatch_comparator` returns `None`
        // when the impl provides the direct method, leaving the legacy form.
        if matches!(op, BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq) {
            if let Some(cmp_method) = ordering_dispatch_comparator(lhs_ty, &target, self.tc) {
                let cmp_call = Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: left.span,
                    kind: call_path(vec![target, cmp_method], vec![left.clone(), right.clone()]),
                };
                return Some(ExprKind::MethodCall {
                    object: Box::new(cmp_call),
                    method: format!("is_{method}"),
                    turbofish: None,
                    args: Vec::new(),
                    // Method-call side tables key on the (call, args-close)
                    // span pair; `right.span` distinguishes the two comparisons
                    // in `a < b < c`-style chains the same way
                    // `desugar_nil_coalesce` uses its fallback's span.
                    args_close_span: right.span,
                });
            }
        }

        Some(call_path(
            vec![target, method.to_string()],
            vec![left.clone(), right.clone()],
        ))
    }

    fn rewrite_unary(&self, op: &UnaryOp, operand: &Expr, _span: &Span) -> Option<ExprKind> {
        // `*expr` (dereference) and `ref expr` (borrow) are BUILT-IN
        // reference-boundary operators, not trait dispatch — neither has a
        // method to lower to.
        if matches!(op, UnaryOp::Deref | UnaryOp::Ref | UnaryOp::MutRef) {
            return None;
        }
        let method = match op {
            UnaryOp::Neg => "neg",
            // Both `!` (logical not) and `~` (bitwise not) dispatch through
            // the `Not` trait's `not` method. The target type disambiguates:
            // `!bool` → `bool.not`, `~i32` → `i32.not`.
            UnaryOp::Not | UnaryOp::BitNot => "not",
            UnaryOp::Deref | UnaryOp::Ref | UnaryOp::MutRef => unreachable!(),
        };
        let ty = self.type_at(operand)?;
        // Gate each op to its valid operand types (mirrors typechecker rules).
        let ok = match op {
            UnaryOp::Neg => matches!(ty, Type::Int(_) | Type::Float(_)),
            UnaryOp::Not => matches!(ty, Type::Bool),
            UnaryOp::BitNot => matches!(ty, Type::Int(_) | Type::UInt(_)),
            UnaryOp::Deref | UnaryOp::Ref | UnaryOp::MutRef => unreachable!(),
        };
        if !ok {
            return None;
        }
        let target = primitive_type_name(ty)?;
        Some(call_path(
            vec![target, method.to_string()],
            vec![operand.clone()],
        ))
    }

    /// The operand's own type: copies of one trait default body share its
    /// spans, and `a + b` is `String` concatenation in one copy and a user
    /// `Add` in another (B-2026-10-28-12).
    fn type_at(&self, e: &Expr) -> Option<&Type> {
        self.tc.expr_type(e)
    }
}

/// Build a `Call(Path(segments), [args])` ExprKind with no labels.
/// Build `Name(arg)` — a `Call` on a single-`Identifier` callee. Used for the
/// Option/Result wrapping desugar (`Some(x)` / `Ok(x)`): both backends key
/// built-in variant construction on an `Identifier` callee (interpreter
/// `eval_call`'s `"Some"`/`"Ok"` arms; codegen's identifier-callee variant
/// path), so the `Identifier` shape — not a single-segment `Path` — is the one
/// that dispatches.
fn call_ident(name: &str, arg: Expr) -> ExprKind {
    ExprKind::Call {
        callee: Box::new(Expr {
            id: crate::ids::NodeId::DUMMY,
            span: arg.span,
            kind: ExprKind::Identifier(name.to_string()),
        }),
        args: vec![CallArg {
            label: None,
            mut_marker: false,
            mut_marker_span: None,
            span: arg.span,
            value: arg,
        }],
    }
}

fn call_path(segments: Vec<String>, args: Vec<Expr>) -> ExprKind {
    // The callee takes the first argument's span, which no written path callee
    // has: `effectchecker::is_lowered_builtin_operator_call` tells a lowered
    // `f64.mul(x, k)` from a written one by it (B-2026-10-29-48).
    let span = args.first().map(|a| a.span).unwrap_or_else(|| Span {
        line: 0,
        column: 0,
        offset: 0,
        length: 0,
    });
    let callee = Box::new(Expr {
        id: crate::ids::NodeId::DUMMY,
        span,
        kind: ExprKind::Path {
            segments,
            generic_args: None,
        },
    });
    let call_args = args
        .into_iter()
        .map(|e| CallArg {
            label: None,
            mut_marker: false,
            mut_marker_span: None,
            span: e.span,
            value: e,
        })
        .collect();
    ExprKind::Call {
        callee,
        args: call_args,
    }
}

/// Resolve the impl-target type name for a binary operator on operand type `ty`.
/// For primitive types, falls back to the stdlib target (`i32`, `bool`, etc.).
/// For user-defined `Type::Named`, returns the name only when a matching user
/// impl is registered — the operator-lowering pass supports user-type dispatch
/// only for the relational traits (`Eq`, `Ord`) at present; arithmetic/bitwise
/// stay primitive-only until the heterogeneous `Rhs`/`Output` design lands.
fn target_type_name(ty: &Type, op: &BinOp, tc: &TypeCheckResult) -> Option<String> {
    if let Some(name) = primitive_type_name(ty) {
        return Some(name);
    }
    // A `shared struct`/`shared enum` presents as `Type::Shared(name)` and is
    // registered in the same `structs`/`enums` tables, so it resolves like a
    // named type once it is looked at (B-2026-08-26-25). Until it was, `a < b`
    // on a shared operand passed `karac check` and reached both backends
    // unlowered.
    //
    // Equality is included, but ONLY because the `!=` rewrite above was widened
    // to match. Resolving the name here while that rewrite still tested
    // `Type::Named` alone was measured: `a != b` lowered to a `T.ne(a, b)`
    // nobody defines, the interpreter reported `path 'Node.ne' has no
    // interpreter evaluation rule`, and the compiled binary printed a raw `0`
    // instead of `true`. The two move together or not at all.
    let named = match ty {
        Type::Named { name, .. } | Type::Shared(name) => Some(name),
        _ => None,
    };
    if let Some(name) = named {
        // Ordering operators resolve through EITHER trait. design.md
        // § Comparison Traits routes them through `PartialOrd`, so that is the
        // one that matters; `Ord` stays accepted because a type may carry only
        // the direct `lt`/`le`/`gt`/`ge` methods on its `impl Ord`, the legacy
        // form `test_user_impl_ord_drives_comparison_operators` pins
        // (B-2026-08-26-10).
        let trait_names: &[&str] = match op {
            BinOp::Eq | BinOp::NotEq => &["Eq"],
            BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq => &["PartialOrd", "Ord"],
            _ => return None,
        };
        if trait_names
            .iter()
            .any(|t| tc.trait_impls.iter().any(|(tr, n)| tr == *t && n == name))
        {
            return Some(name.clone());
        }
    }
    None
}

/// Pick the comparator an ordering operator on a USER type should route
/// through, or `None` to keep the direct `T.lt(a, b)` form (B-2026-08-26-10).
///
/// `trait Ord` declares exactly one method — `cmp` — and `trait PartialOrd`
/// exactly one — `partial_cmp` (design.md § Comparison Traits). Neither
/// declares `lt`/`le`/`gt`/`ge`, so lowering `a < b` straight to `T.lt(a, b)`
/// named a body an idiomatic impl never writes: the interpreter reported
/// `path 'T.lt' has no interpreter evaluation rule` and codegen branched on a
/// raw i64. `a < b` becomes `T.cmp(a, b).is_lt()` instead.
///
/// `cmp` and NOT `partial_cmp`, even though design.md's table names the latter.
/// Both were measured; only one of them has a backend on both sides:
/// `Option[Ordering].is_lt()` is unimplemented in codegen — not merely for a
/// synthetic receiver, but for a plain `let o: Option[Ordering]` local, which
/// builds nowhere and runs fine under `--interp`. Desugaring through it would
/// convert a clean typecheck rejection into a run-vs-build divergence, which is
/// strictly worse than the rejection. `Ord: PartialOrd + Eq` is enforced at
/// impl registration, so every type carrying `impl Ord` carries `partial_cmp`
/// too and nothing is lost by preferring `cmp`; the one case this leaves out is
/// an `impl PartialOrd` with NO `impl Ord`, which keeps its typecheck rejection
/// and is named as such in the message. The `Option[Ordering]` gap is filed
/// separately.
///
/// `None` for a type whose impl really does define the direct method: that
/// form predates this and is pinned by
/// `test_user_impl_ord_drives_comparison_operators`, so an author who wrote
/// `fn lt` keeps getting their `fn lt` called.
fn ordering_dispatch_comparator(ty: &Type, target: &str, tc: &TypeCheckResult) -> Option<String> {
    // The `Shared` arm is currently UNREACHABLE, and deliberately kept anyway.
    // `target_type_name` above only resolves `Type::Named`, so a `shared struct`
    // never gets this far. It also never gets as far as the typechecker's
    // ordering gate, whose two branches both test `Type::Named` — which is why a
    // shared struct with no derive and no impl at all passes `karac check` today
    // and then fails on both backends (a pre-existing run-vs-build hole, filed
    // separately). Whoever closes that must widen `target_type_name` in the same
    // change, or accepting shared operands at the gate just moves the failure.
    if !matches!(ty, Type::Named { .. } | Type::Shared(_)) {
        return None;
    }
    let provides = |m: &str| {
        tc.trait_impl_methods
            .iter()
            .any(|(t, mm)| t == target && mm == m)
    };
    // The legacy direct form is taken only when the impl supplies ALL FOUR
    // methods. With a partial set the operators would split across two
    // comparators — `a < b` calling a hand-written `lt` while `a > b` went
    // through `partial_cmp` — so a pair that disagreed could report both `a < b`
    // and `a > b` true. Requiring the complete set keeps each program on ONE
    // comparator, and `test_user_impl_ord_drives_comparison_operators`, which
    // writes all four, is unaffected.
    if ["lt", "le", "gt", "ge"].iter().all(|m| provides(m)) {
        return None;
    }
    // `partial_cmp` FIRST — design.md § Comparison Traits specifies
    // `a < b` as `PartialOrd.partial_cmp(ref a, ref b).is_lt()` and says the
    // operators go "through `PartialOrd`, never `Ord` directly".
    //
    // This preference was inverted until B-2026-08-26-23 closed the gap that
    // made the specified form unbuildable: `Option[Ordering].is_lt()` had no
    // codegen lowering, so desugaring through it would have turned a clean
    // typecheck rejection into a run-vs-build divergence. Those five predicates
    // now compile (they moved into `ordering.kara`, which codegen compiles), so
    // the spec's form is the one emitted and `cmp` is the fallback for a type
    // carrying only `impl Ord`.
    if provides("partial_cmp") {
        return Some("partial_cmp".to_string());
    }
    provides("cmp").then(|| "cmp".to_string())
}

/// Returns the canonical name of a primitive type for impl-target lookup,
/// or None for non-primitive types we don't yet lower operators on.
fn primitive_type_name(ty: &Type) -> Option<String> {
    let name = match ty {
        Type::Int(IntSize::I8) => "i8",
        Type::Int(IntSize::I16) => "i16",
        Type::Int(IntSize::I32) => "i32",
        Type::Int(IntSize::I64) => "i64",
        Type::UInt(UIntSize::U8) => "u8",
        Type::UInt(UIntSize::U16) => "u16",
        Type::UInt(UIntSize::U32) => "u32",
        Type::UInt(UIntSize::U64) => "u64",
        Type::UInt(UIntSize::Usize) => "usize",
        Type::Int(IntSize::Isize) => "isize",
        Type::Float(FloatSize::F32) => "f32",
        Type::Float(FloatSize::F64) => "f64",
        Type::Bool => "bool",
        Type::Char => "char",
        Type::Str => "String",
        _ => return None,
    };
    Some(name.to_string())
}

// ── `iter_axis` bound-form collapse (B-2026-07-29-24) ─────────────────────
//
// `let rows = t.iter_axis(0); for row in rows { … }` is the natural way to
// write a row scan, and it is what both shipping `std.embeddings` kernels
// used. It is also the one spelling codegen's fused lowering cannot see: the
// for-loop arm that fuses dispatches on a method-call iterable, and the bound
// form presents an `Identifier`. So the direct form ran on one reused row
// buffer while the bound form materialized all N sub-tensors as copies — a 3x
// gap and 2x the peak RSS for identical source semantics.
//
// This rewrites the bound form INTO the direct form, so exactly one lowering
// path exists for both.
//
// Two conditions, both required, both syntactic:
//
//   * The `for` is a LATER statement in the same block, and no statement
//     strictly between the two mentions either the binding or the receiver's
//     root name. That is what makes moving the call to the loop's position a
//     no-op. Within a function body, mutating a tensor requires NAMING it:
//     Kāra has no `&mut` expression, `ref` / `mut ref` are parameter modes,
//     and creating a `mut ref` to it means writing `mut t` at a call site,
//     which names it. So a window that never mentions the receiver cannot
//     have changed it. (Plain adjacency would be simpler but is too weak for
//     the shape real code takes — `let rows = …; let mut out = Vec.new();
//     for row in rows`, which is what both stdlib kernels originally were.)
//   * The bound name occurs EXACTLY ONCE as an expression in the whole
//     function, which is necessarily the `for`'s iterable. Any body use, a
//     second loop over it, an assignment, or a capture pushes the count above
//     one and the rewrite is skipped.
//
// Anything else keeps the binding and the materializing path, unchanged.

use std::collections::HashMap;

fn inline_single_use_iter_axis_lets(program: &mut Program) {
    for item in &mut program.items {
        match item {
            Item::Function(f) => collapse_in_fn(f),
            Item::ImplBlock(b) => {
                for ii in &mut b.items {
                    if let ImplItem::Method(m) = ii {
                        collapse_in_fn(m);
                    }
                }
            }
            Item::TraitDef(t) => {
                for ti in &mut t.items {
                    if let TraitItem::Method(m) = ti {
                        if let Some(body) = m.body.as_mut() {
                            let mut counts = HashMap::new();
                            count_block_idents(body, &mut counts);
                            collapse_block(body, &counts);
                        }
                    }
                }
            }
            Item::TestCase(t) => {
                let mut counts = HashMap::new();
                count_block_idents(&mut t.body, &mut counts);
                collapse_block(&mut t.body, &counts);
            }
            _ => {}
        }
    }
}

fn collapse_in_fn(f: &mut Function) {
    let mut counts = HashMap::new();
    count_block_idents(&mut f.body, &mut counts);
    collapse_block(&mut f.body, &counts);
}

/// Splice adjacent `let R = <recv>.iter_axis(a);` + `for X in R` pairs in
/// `block`, then recurse into every nested block.
fn collapse_block(block: &mut Block, counts: &HashMap<String, usize>) {
    let mut i = 0;
    while i + 1 < block.stmts.len() {
        let bound = match &block.stmts[i].kind {
            StmtKind::Let { pattern, value, .. } => match (&pattern.kind, &value.kind) {
                (PatternKind::Binding(name), ExprKind::MethodCall { method, object, .. })
                    if method == "iter_axis" && counts.get(name.as_str()).copied() == Some(1) =>
                {
                    // The receiver's root name, when it has one. Without it
                    // (a chained or literal receiver) the window check below
                    // cannot be made, so only the adjacent case is taken.
                    let root = match &object.kind {
                        ExprKind::Identifier(r) => Some(r.clone()),
                        _ => None,
                    };
                    Some((name.clone(), root))
                }
                _ => None,
            },
            _ => None,
        };
        let Some((name, recv_root)) = bound else {
            i += 1;
            continue;
        };
        // Find the `for` that iterates it, scanning forward only while the
        // window stays clean.
        let mut target: Option<usize> = None;
        for j in i + 1..block.stmts.len() {
            let is_the_loop = matches!(
                &block.stmts[j].kind,
                StmtKind::Expr(e)
                    if matches!(&e.kind, ExprKind::For { iterable, .. }
                        if matches!(&iterable.kind, ExprKind::Identifier(n) if *n == name))
            );
            if is_the_loop {
                target = Some(j);
                break;
            }
            // Anything in between must touch neither the binding nor the
            // receiver. With no receiver root to check, nothing may intervene.
            let Some(root) = recv_root.clone() else { break };
            if stmt_touches(&mut block.stmts[j], &name, &root) {
                break;
            }
        }
        let Some(j) = target else {
            i += 1;
            continue;
        };
        // Move the RHS into the loop's iterable slot and drop the binding.
        let StmtKind::Let { value, .. } = &mut block.stmts[i].kind else {
            unreachable!("checked above")
        };
        let rhs = std::mem::replace(
            value,
            Expr {
                id: crate::ids::NodeId::DUMMY,
                kind: ExprKind::Error,
                span: value.span,
            },
        );
        if let StmtKind::Expr(e) = &mut block.stmts[j].kind {
            if let ExprKind::For { iterable, .. } = &mut e.kind {
                **iterable = rhs;
            }
        }
        block.stmts.remove(i);
        // Do NOT advance: the statement now at `i` may itself be a
        // collapsible `let` (chained row scans).
    }
    for stmt in &mut block.stmts {
        collapse_stmt_blocks(stmt, counts);
    }
}

/// Does `stmt` mention `binding` or `recv_root` — as a read, or as a name it
/// BINDS (which would shadow the one being moved past)?
fn stmt_touches(stmt: &mut Stmt, binding: &str, recv_root: &str) -> bool {
    let mut seen = HashMap::new();
    count_stmt_idents(stmt, &mut seen);
    if seen.contains_key(binding) || seen.contains_key(recv_root) {
        return true;
    }
    match &stmt.kind {
        StmtKind::Let { pattern, .. } | StmtKind::LetElse { pattern, .. } => pattern
            .binding_names()
            .iter()
            .any(|n| n == binding || n == recv_root),
        StmtKind::LetUninit { name, .. } => name == binding || name == recv_root,
        _ => false,
    }
}

fn collapse_stmt_blocks(stmt: &mut Stmt, counts: &HashMap<String, usize>) {
    match &mut stmt.kind {
        StmtKind::Let { value, .. } => collapse_expr_blocks(value, counts),
        StmtKind::LetElse {
            value, else_block, ..
        } => {
            collapse_expr_blocks(value, counts);
            collapse_block(else_block, counts);
        }
        StmtKind::Expr(e) => collapse_expr_blocks(e, counts),
        StmtKind::Assign { target, value, .. } | StmtKind::CompoundAssign { target, value, .. } => {
            collapse_expr_blocks(target, counts);
            collapse_expr_blocks(value, counts);
        }
        StmtKind::MultiAssign {
            targets, values, ..
        } => {
            for e in targets.iter_mut().chain(values.iter_mut()) {
                collapse_expr_blocks(e, counts);
            }
        }
        StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => collapse_block(body, counts),
        StmtKind::LetUninit { .. } => {}
    }
}

fn collapse_expr_blocks(e: &mut Expr, counts: &HashMap<String, usize>) {
    match &mut e.kind {
        ExprKind::Block(b)
        | ExprKind::Comptime(b)
        | ExprKind::Unsafe(b)
        | ExprKind::Try(b)
        | ExprKind::Seq(b)
        | ExprKind::Par(b)
        | ExprKind::Loop { body: b, .. }
        | ExprKind::LabeledBlock { body: b, .. } => collapse_block(b, counts),
        ExprKind::If {
            condition,
            then_block,
            else_branch,
        } => {
            collapse_expr_blocks(condition, counts);
            collapse_block(then_block, counts);
            if let Some(x) = else_branch {
                collapse_expr_blocks(x, counts);
            }
        }
        ExprKind::IfLet {
            value,
            then_block,
            else_branch,
            ..
        } => {
            collapse_expr_blocks(value, counts);
            collapse_block(then_block, counts);
            if let Some(x) = else_branch {
                collapse_expr_blocks(x, counts);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            collapse_expr_blocks(scrutinee, counts);
            for arm in arms.iter_mut() {
                collapse_expr_blocks(&mut arm.body, counts);
            }
        }
        ExprKind::While {
            condition, body, ..
        } => {
            collapse_expr_blocks(condition, counts);
            collapse_block(body, counts);
        }
        ExprKind::WhileLet { value, body, .. } => {
            collapse_expr_blocks(value, counts);
            collapse_block(body, counts);
        }
        ExprKind::For { iterable, body, .. } => {
            collapse_expr_blocks(iterable, counts);
            collapse_block(body, counts);
        }
        ExprKind::Lock { mutex, body, .. } => {
            collapse_expr_blocks(mutex, counts);
            collapse_block(body, counts);
        }
        ExprKind::Providers { bindings, body } => {
            for b in bindings.iter_mut() {
                collapse_expr_blocks(&mut b.value, counts);
            }
            collapse_block(body, counts);
        }
        ExprKind::Closure { body, .. } => collapse_expr_blocks(body, counts),
        _ => {}
    }
}

/// Count bare `Identifier` occurrences per name. Deliberately counts USES
/// only — a `let` pattern is a `Pattern`, not an expression — so the bound
/// form's single legitimate use (the `for` iterable) lands on exactly 1.
fn count_block_idents(block: &mut Block, out: &mut HashMap<String, usize>) {
    for stmt in &mut block.stmts {
        count_stmt_idents(stmt, out);
    }
    if let Some(e) = block.final_expr.as_mut() {
        count_expr_idents(e, out);
    }
}

fn count_stmt_idents(stmt: &mut Stmt, out: &mut HashMap<String, usize>) {
    {
        match &mut stmt.kind {
            StmtKind::Let { value, .. } => count_expr_idents(value, out),
            StmtKind::LetElse {
                value, else_block, ..
            } => {
                count_expr_idents(value, out);
                count_block_idents(else_block, out);
            }
            StmtKind::Expr(e) => count_expr_idents(e, out),
            StmtKind::Assign { target, value, .. }
            | StmtKind::CompoundAssign { target, value, .. } => {
                count_expr_idents(target, out);
                count_expr_idents(value, out);
            }
            StmtKind::MultiAssign {
                targets, values, ..
            } => {
                for e in targets.iter_mut().chain(values.iter_mut()) {
                    count_expr_idents(e, out);
                }
            }
            StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => {
                count_block_idents(body, out)
            }
            StmtKind::LetUninit { .. } => {}
        }
    }
}

/// Takes `&mut` only to share `import_alias`'s child walk rather than keep a
/// third copy of the ExprKind recursion in the tree; it mutates nothing.
///
/// The pattern-BINDING forms are enumerated here rather than delegated:
/// `walk_expr_children` deliberately omits `Match` / `IfLet` / `WhileLet` /
/// `For`, because its own caller matches those first to reach their patterns.
/// Delegating them would silently skip every loop and match body — an
/// UNDER-count, which is the unsound direction for a "used exactly once"
/// test (it would fuse a binding that is in fact read again).
fn count_expr_idents(e: &mut Expr, out: &mut HashMap<String, usize>) {
    match &mut e.kind {
        ExprKind::Identifier(n) => {
            *out.entry(n.clone()).or_insert(0) += 1;
            return;
        }
        ExprKind::Match { scrutinee, arms } => {
            count_expr_idents(scrutinee, out);
            for arm in arms.iter_mut() {
                if let Some(g) = arm.guard.as_mut() {
                    count_expr_idents(g, out);
                }
                count_expr_idents(&mut arm.body, out);
            }
            return;
        }
        ExprKind::IfLet {
            value,
            then_block,
            else_branch,
            ..
        } => {
            count_expr_idents(value, out);
            count_block_idents(then_block, out);
            if let Some(x) = else_branch.as_mut() {
                count_expr_idents(x, out);
            }
            return;
        }
        ExprKind::WhileLet { value, body, .. } => {
            count_expr_idents(value, out);
            count_block_idents(body, out);
            return;
        }
        ExprKind::For { iterable, body, .. } => {
            count_expr_idents(iterable, out);
            count_block_idents(body, out);
            return;
        }
        _ => {}
    }
    let cell = std::cell::RefCell::new(&mut *out);
    crate::import_alias::walk_expr_children(
        e,
        &mut |c| {
            let mut g = cell.borrow_mut();
            count_expr_idents(c, &mut g);
        },
        &mut |b| {
            let mut g = cell.borrow_mut();
            count_block_idents(b, &mut g);
        },
    );
}

/// B-2026-08-14-17 — `Tensor[T, Shape]` (borrow already unwrapped) to the
/// plain-data [`crate::ast::TensorTypeInfo`] codegen consumes.
///
/// Factored out of the `tensor_typed_exprs` builder so the `Index`-receiver
/// table beside it produces byte-identical entries. `None` for anything that is
/// not a tensor, and for a splice-bearing / bare-param shape whose rank is not
/// statically known — codegen reads those from the value's runtime header,
/// which is always authoritative.
fn tensor_type_info_of(ty: &Type) -> Option<crate::ast::TensorTypeInfo> {
    let Type::Named { name, args } = ty else {
        return None;
    };
    if name != "Tensor" || args.len() != 2 {
        return None;
    }
    let Type::Shape(dim_args) = &args[1] else {
        return None;
    };
    let mut dims = Vec::with_capacity(dim_args.len());
    for d in dim_args {
        match d {
            DimArg::Splice(_) | DimArg::SpliceVar(_) => return None,
            DimArg::Const(ConstArg::Literal(v)) => dims.push(Some(*v)),
            _ => dims.push(None),
        }
    }
    Some(crate::ast::TensorTypeInfo {
        elem: TypeChecker::type_to_type_expr(&args[0]),
        dims,
    })
}

/// Collect the head name of every `Named` / `Shared` type reachable from `ty`,
/// recursing through every structural variant that can carry one.
///
/// Recursion is exhaustive by construction: the match binds each composite
/// variant explicitly and ends in a `_` arm covering only the leaves that
/// carry no nested `Type` (primitives, `TypeParam`, inference variables). A
/// new composite variant added to `Type` would fall into that arm and silently
/// stop the walk, so the arm lists what it means to cover.
fn collect_named_types(ty: &Type, out: &mut rustc_hash::FxHashSet<String>) {
    match ty {
        Type::Named { name, args } => {
            out.insert(name.clone());
            for a in args {
                collect_named_types(a, out);
            }
        }
        Type::Shared(name) => {
            out.insert(name.clone());
        }
        Type::Tuple(items) => {
            for t in items {
                collect_named_types(t, out);
            }
        }
        Type::Array { element, .. }
        | Type::Vector { element, .. }
        | Type::Slice { element, .. } => collect_named_types(element, out),
        Type::Rc(inner)
        | Type::Arc(inner)
        | Type::Ref(inner)
        | Type::MutRef(inner)
        | Type::Weak(inner)
        | Type::Pointer { inner, .. } => collect_named_types(inner, out),
        Type::Function {
            params,
            return_type,
            ..
        }
        | Type::OnceFunction {
            params,
            return_type,
            ..
        } => {
            for p in params {
                collect_named_types(p, out);
            }
            collect_named_types(return_type, out);
        }
        // Leaves with no nested `Type`: Int, UInt, Float, Bool, Char, Str,
        // Unit, Never, TypeParam, TypeVar, and the remaining inference-only
        // variants.
        _ => {}
    }
}

/// B-2026-10-05-77 — give every `let` that rebinds a by-value parameter's
/// NAME a fresh name of its own, in its pattern and in every use it reaches.
///
/// `fn g3[T](s: T, o: T, c: bool) -> T { if c { return s } let s = o; s }`
/// spells two bindings `s`: the param before the `let`, `o`'s rebind after
/// it. The interpreter and codegen decide who runs a by-value param's `Drop`
/// body through predicates keyed by NAME (`fn_returns_param`,
/// `param_whole_aliases`, the conditional-return channel, the rebind walks),
/// and none of them carries positions, so the tail `s` read as the param
/// handed back and `o` as never returned: `d25 k25 d25` on both backends,
/// where `d24 k25 d25` is due. A non-generic callee was already right,
/// because the per-param fate it is settled by is position-aware and declines
/// generics (`param_fate::flip_reaches`). B-2026-10-05-29 and -45 taught two
/// of those walks the shadow by special case; this makes the names differ
/// instead, the same cure `codegen/scrutinee_shadow.rs` applies to a pattern
/// binding that shadows its own scrutinee (B-2026-09-29-41).
///
/// Here, after typecheck and before ownership, effect and concurrency
/// analysis, rather than in codegen: both backends read the same predicates,
/// every table those later passes publish by name is computed on the renamed
/// tree, and the typechecker's tables are keyed by span, which a rename
/// keeps. The fresh name is the original plus a suffix, which the ownership
/// checker strips from its diagnostics (`binding_rename::display_names`), so
/// a message still names the binding the user wrote.
fn rename_param_shadowing_lets(program: &mut Program) {
    let counter = std::cell::Cell::new(0usize);
    for item in program.items.iter_mut() {
        match item {
            Item::Function(f) => rename_param_shadows_in_fn(f, &counter),
            Item::ImplBlock(b) => {
                for ii in b.items.iter_mut() {
                    if let ImplItem::Method(f) = ii {
                        rename_param_shadows_in_fn(f, &counter);
                    }
                }
            }
            _ => {}
        }
    }
}

fn rename_param_shadows_in_fn(f: &mut Function, counter: &std::cell::Cell<usize>) {
    let names: Vec<String> = f
        .params
        .iter()
        .filter(|p| !matches!(p.ty.kind, TypeKind::Ref(_) | TypeKind::MutRef(_)))
        .filter_map(|p| p.name().map(str::to_string))
        .collect();
    for n in &names {
        rename_shadows_in_block(&mut f.body, n, counter);
    }
}

fn rename_shadows_in_block(b: &mut Block, n: &str, counter: &std::cell::Cell<usize>) {
    use crate::binding_rename::{pattern_binds, rename_pattern_binding, rename_uses_block};
    let mut i = 0;
    while i < b.stmts.len() {
        rename_shadows_in_stmt(&mut b.stmts[i], n, counter);
        if let StmtKind::Let { pattern, .. } | StmtKind::LetElse { pattern, .. } =
            &mut b.stmts[i].kind
        {
            if pattern_binds(pattern, n) {
                counter.set(counter.get() + 1);
                let to = format!(
                    "{n}{}{}",
                    crate::binding_rename::PARAM_SHADOW_SUFFIX,
                    counter.get()
                );
                rename_pattern_binding(pattern, n, &to);
                // The binding's scope is the REST of the block; an inner
                // `let` of the same name stops the rename there and is
                // renamed in its own turn.
                let mut rest = Block {
                    stmts: b.stmts.split_off(i + 1),
                    final_expr: b.final_expr.take(),
                    span: b.span,
                };
                rename_uses_block(&mut rest, n, &to);
                b.stmts.append(&mut rest.stmts);
                b.final_expr = rest.final_expr;
            }
        }
        i += 1;
    }
    if let Some(fe) = b.final_expr.as_mut() {
        rename_shadows_in_expr(fe, n, counter);
    }
}

fn rename_shadows_in_stmt(s: &mut Stmt, n: &str, counter: &std::cell::Cell<usize>) {
    match &mut s.kind {
        StmtKind::Let { value, .. } => rename_shadows_in_expr(value, n, counter),
        StmtKind::LetUninit { .. } => {}
        StmtKind::LetElse {
            value, else_block, ..
        } => {
            rename_shadows_in_expr(value, n, counter);
            rename_shadows_in_block(else_block, n, counter);
        }
        StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => {
            rename_shadows_in_block(body, n, counter)
        }
        StmtKind::Assign { target, value } | StmtKind::CompoundAssign { target, value, .. } => {
            rename_shadows_in_expr(target, n, counter);
            rename_shadows_in_expr(value, n, counter);
        }
        StmtKind::MultiAssign { targets, values } => {
            for e in targets.iter_mut().chain(values.iter_mut()) {
                rename_shadows_in_expr(e, n, counter);
            }
        }
        StmtKind::Expr(e) => rename_shadows_in_expr(e, n, counter),
    }
}

fn rename_shadows_in_expr(e: &mut Expr, n: &str, counter: &std::cell::Cell<usize>) {
    crate::import_alias::walk_expr_children(
        e,
        &mut |c| rename_shadows_in_expr(c, n, counter),
        &mut |b| rename_shadows_in_block(b, n, counter),
    );
}

/// B-2026-10-28-17 — rewrite a UFCS call, `Trait.method(x, ..)` or
/// `Type.method(x, ..)` of a method that takes `self`, into the receiver
/// form `x.method(..)` the typechecker typed it as (`ufcs`, keyed by the
/// call's span). The call keeps its span and id, so every table the checker
/// keyed by them describes the rewritten call.
pub fn rewrite_ufcs_call(expr: &mut Expr, ufcs: &FxHashMap<SpanKey, String>) {
    let self_span = expr.span;
    if let Some(name) = ufcs.get(&SpanKey::from_span(&self_span)) {
        match &mut expr.kind {
            // `Conv[String].conv(n)` names its trait with arguments
            // (B-2026-11-08-77).
            ExprKind::MethodCall { object, args, .. }
                if (matches!(&object.kind, ExprKind::Identifier(n) if n == name)
                    || matches!(&object.kind, ExprKind::Path { segments, generic_args: Some(_) }
                        if matches!(segments.as_slice(), [n] if n == name)))
                    && !args.is_empty() =>
            {
                let mut recv = args.remove(0);
                pin_ufcs_literal_receiver(name, &mut recv.value);
                **object = recv.value;
            }
            ExprKind::Call { callee, args } if !args.is_empty() => {
                if let ExprKind::Path {
                    segments,
                    generic_args: None,
                } = &callee.kind
                {
                    if let [n, method] = segments.as_slice() {
                        if n == name {
                            let method = method.clone();
                            let mut args = std::mem::take(args);
                            let mut recv = args.remove(0);
                            pin_ufcs_literal_receiver(name, &mut recv.value);
                            let close = Span {
                                offset: (self_span.offset + self_span.length).saturating_sub(1),
                                length: 1,
                                ..self_span
                            };
                            expr.kind = ExprKind::MethodCall {
                                object: Box::new(recv.value),
                                method,
                                turbofish: None,
                                args,
                                args_close_span: close,
                            };
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// `i32.wrapping_add(1, 2)`: a bare number literal receiver of a built-in
/// number type's UFCS call is that type's, as `1i32` (B-2026-11-25-40). The
/// checker types the call through the same rewrite, so both read the
/// literal the same way. `true` when the literal was pinned.
pub fn pin_ufcs_literal_receiver(type_name: &str, e: &mut Expr) -> bool {
    use crate::token::{FloatSuffix, IntSuffix};
    let int = match type_name {
        "i8" => Some(IntSuffix::I8),
        "i16" => Some(IntSuffix::I16),
        "i32" => Some(IntSuffix::I32),
        // `i64` and `f64` are what a bare literal already is: a suffix there
        // would only draw the redundant-suffix lint.
        "i128" => Some(IntSuffix::I128),
        "u8" => Some(IntSuffix::U8),
        "u16" => Some(IntSuffix::U16),
        "u32" => Some(IntSuffix::U32),
        "u64" => Some(IntSuffix::U64),
        "u128" => Some(IntSuffix::U128),
        "usize" => Some(IntSuffix::Usize),
        "isize" => Some(IntSuffix::Isize),
        _ => None,
    };
    let float = match type_name {
        "f32" => Some(FloatSuffix::F32),
        _ => None,
    };
    let lit = match &mut e.kind {
        ExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => &mut operand.kind,
        k => k,
    };
    match lit {
        ExprKind::Integer(_, s @ None) if int.is_some() => {
            *s = int;
            true
        }
        ExprKind::Float(_, s @ None) if float.is_some() => {
            *s = float;
            true
        }
        _ => false,
    }
}

/// [`rewrite_ufcs_call`] over a whole program.
pub fn rewrite_ufcs(program: &mut Program, ufcs: &FxHashMap<SpanKey, String>) {
    struct Ufcs<'u>(&'u FxHashMap<SpanKey, String>);
    impl crate::span_visitor::MutVisitor for Ufcs<'_> {
        fn span(&mut self, _span: &mut Span) {}
        fn expr(&mut self, e: &mut Expr) {
            rewrite_ufcs_call(e, self.0);
        }
    }
    if ufcs.is_empty() {
        return;
    }
    for item in program.items.iter_mut() {
        crate::span_visitor::walk_item_mut_with(item, &mut Ufcs(ufcs));
    }
}
