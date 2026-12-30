#[cfg(test)]
mod once_function_carrier_tests {
    use super::super::*;
    use std::collections::HashMap;

    fn fn_i32_to_i32() -> Type {
        Type::Function {
            cross_task: Default::default(),
            params: vec![Type::Int(IntSize::I32)],
            return_type: Box::new(Type::Int(IntSize::I32)),
        }
    }

    fn once_fn_i32_to_i32() -> Type {
        Type::OnceFunction {
            cross_task: Default::default(),
            params: vec![Type::Int(IntSize::I32)],
            return_type: Box::new(Type::Int(IntSize::I32)),
        }
    }

    #[test]
    fn type_display_prints_oncefn() {
        assert_eq!(type_display(&once_fn_i32_to_i32()), "OnceFn(i32) -> i32");
        assert_eq!(type_display(&fn_i32_to_i32()), "Fn(i32) -> i32");
    }

    #[test]
    fn type_display_oncefn_unit_return_omits_arrow() {
        let no_arg_unit = Type::OnceFunction {
            cross_task: Default::default(),
            params: vec![],
            return_type: Box::new(Type::Unit),
        };
        assert_eq!(type_display(&no_arg_unit), "OnceFn()");
    }

    #[test]
    fn type_display_oncefn_multi_param() {
        let multi = Type::OnceFunction {
            cross_task: Default::default(),
            params: vec![Type::Int(IntSize::I32), Type::Bool],
            return_type: Box::new(Type::Float(FloatSize::F64)),
        };
        assert_eq!(type_display(&multi), "OnceFn(i32, bool) -> f64");
    }

    #[test]
    fn types_compatible_oncefn_identity() {
        assert!(types_compatible(
            &once_fn_i32_to_i32(),
            &once_fn_i32_to_i32()
        ));
    }

    #[test]
    fn types_compatible_oncefn_rejects_fn_in_either_direction() {
        assert!(!types_compatible(&once_fn_i32_to_i32(), &fn_i32_to_i32()));
        assert!(!types_compatible(&fn_i32_to_i32(), &once_fn_i32_to_i32()));
    }

    #[test]
    fn types_compatible_oncefn_param_arity_mismatch() {
        let one = once_fn_i32_to_i32();
        let two = Type::OnceFunction {
            cross_task: Default::default(),
            params: vec![Type::Int(IntSize::I32), Type::Int(IntSize::I32)],
            return_type: Box::new(Type::Int(IntSize::I32)),
        };
        assert!(!types_compatible(&one, &two));
    }

    #[test]
    fn numeric_trait_arms_reject_oncefn() {
        // The trait-bound queries (`type_supports_*`) live on `TypeChecker`, so
        // we build a minimal one against an empty parsed program. With no impls
        // registered, the function-shape arms (now extended with `OnceFunction`)
        // are the ones exercised — verifying we widened the catch-all "false"
        // patterns rather than silently letting `OnceFunction` fall through to
        // permissive arms.
        let parsed = crate::parse("");
        let resolved = crate::resolve(&parsed.program);
        let tc = TypeChecker::new(&parsed.program, &resolved);
        let oncefn = once_fn_i32_to_i32();
        assert!(!tc.type_supports_partial_eq(&oncefn));
        assert!(!tc.type_supports_eq(&oncefn));
        assert!(!tc.type_supports_hash(&oncefn));
        assert!(!tc.type_supports_ord(&oncefn));
        assert!(!tc.type_supports_display(&oncefn));
        assert!(!tc.type_supports_partial_ord(&oncefn));
    }

    #[test]
    fn substitute_type_params_preserves_once() {
        let t_to_t = Type::OnceFunction {
            cross_task: Default::default(),
            params: vec![Type::TypeParam("T".to_string())],
            return_type: Box::new(Type::TypeParam("T".to_string())),
        };
        let mut subs = HashMap::new();
        subs.insert("T".to_string(), SubstValue::Type(Type::Bool));
        let resolved = substitute_type_params(&t_to_t, &subs);
        assert_eq!(
            resolved,
            Type::OnceFunction {
                cross_task: Default::default(),
                params: vec![Type::Bool],
                return_type: Box::new(Type::Bool),
            }
        );
    }

    #[test]
    fn contains_type_param_handles_oncefn() {
        let with_param = Type::OnceFunction {
            cross_task: Default::default(),
            params: vec![Type::TypeParam("T".to_string())],
            return_type: Box::new(Type::Int(IntSize::I32)),
        };
        assert!(contains_type_param(&with_param));

        let no_param = once_fn_i32_to_i32();
        assert!(!contains_type_param(&no_param));
    }

    // ── Type::Shared / Type::Rc / Type::Arc variants ──

    #[test]
    fn test_type_display_shared_rc_arc_variants() {
        let shared = Type::Shared("S".to_string());
        assert_eq!(type_display(&shared), "S");

        let rc_i64 = Type::Rc(Box::new(Type::Int(IntSize::I64)));
        assert_eq!(type_display(&rc_i64), "Rc[i64]");

        let arc_str = Type::Arc(Box::new(Type::Str));
        assert_eq!(type_display(&arc_str), "Arc[String]");
    }

    #[test]
    fn test_types_compatible_rc_not_assignable_to_arc() {
        let rc_i64 = Type::Rc(Box::new(Type::Int(IntSize::I64)));
        let arc_i64 = Type::Arc(Box::new(Type::Int(IntSize::I64)));
        assert!(!types_compatible(&rc_i64, &arc_i64));
        assert!(!types_compatible(&arc_i64, &rc_i64));

        // The legacy structural form `Type::Named { name: "Rc", … }` is
        // a different type now — variants are distinct, even though
        // sub-item 2 hasn't yet migrated callers to construct them.
        let legacy_rc = Type::Named {
            name: "Rc".to_string(),
            args: vec![Type::Int(IntSize::I64)],
        };
        assert!(!types_compatible(&rc_i64, &legacy_rc));
        assert!(!types_compatible(&legacy_rc, &rc_i64));
    }

    #[test]
    fn test_types_compatible_shared_struct_name_match() {
        let shared_s = Type::Shared("S".to_string());
        let shared_s2 = Type::Shared("S".to_string());
        assert!(types_compatible(&shared_s, &shared_s2));

        let shared_t = Type::Shared("T".to_string());
        assert!(!types_compatible(&shared_s, &shared_t));

        // Distinct from the legacy `Type::Named { name: "S", args: [] }`.
        let legacy_s = Type::Named {
            name: "S".to_string(),
            args: vec![],
        };
        assert!(!types_compatible(&shared_s, &legacy_s));
        assert!(!types_compatible(&legacy_s, &shared_s));
    }

    // ── lower_path_type produces Rc / Arc / Shared variants (sub-item 2) ──

    fn build_typechecker(src: &str) -> TypeChecker<'static> {
        // Leak the parsed/resolved data so the TypeChecker borrow is 'static
        // for the duration of the test — fine; the lifetime ends with the
        // test process.
        let parsed: &'static _ = Box::leak(Box::new(crate::parse(src)));
        let resolved: &'static _ = Box::leak(Box::new(crate::resolve(&parsed.program)));
        let mut tc = TypeChecker::new(&parsed.program, resolved);
        tc.build_type_env();
        tc
    }

    fn path_with_args(name: &str, args: Vec<crate::ast::TypeExpr>) -> crate::ast::PathExpr {
        use crate::ast::GenericArg;
        crate::ast::PathExpr {
            segments: vec![name.to_string()],
            generic_args: if args.is_empty() {
                None
            } else {
                Some(args.into_iter().map(GenericArg::Type).collect())
            },
            effect_args: None,
            span: Span::default(),
        }
    }

    fn type_path(name: &str) -> crate::ast::TypeExpr {
        crate::ast::TypeExpr {
            kind: crate::ast::TypeKind::Path(path_with_args(name, vec![])),
            span: Span::default(),
        }
    }

    #[test]
    fn test_lower_rc_path_type_produces_rc_variant() {
        let mut tc = build_typechecker("");
        let path = path_with_args("Rc", vec![type_path("i64")]);
        let lowered = tc.lower_path_type(&path, &[]);
        assert_eq!(lowered, Type::Rc(Box::new(Type::Int(IntSize::I64))));
    }

    #[test]
    fn test_lower_arc_path_type_produces_arc_variant() {
        let mut tc = build_typechecker("");
        let path = path_with_args("Arc", vec![type_path("String")]);
        let lowered = tc.lower_path_type(&path, &[]);
        assert_eq!(lowered, Type::Arc(Box::new(Type::Str)));
    }

    #[test]
    fn test_lower_shared_struct_path_type_produces_shared_variant() {
        let mut tc = build_typechecker("shared struct S { val: i64 }");
        let path = path_with_args("S", vec![]);
        let lowered = tc.lower_path_type(&path, &[]);
        assert_eq!(lowered, Type::Shared("S".to_string()));
    }

    #[test]
    fn test_lower_nonshared_struct_path_type_stays_named() {
        // Cross-check: the shared-struct intercept must not fire for plain
        // structs — sub-item 2's behavior-preserving promise hinges on this.
        let mut tc = build_typechecker("struct P { val: i64 }");
        let path = path_with_args("P", vec![]);
        let lowered = tc.lower_path_type(&path, &[]);
        assert_eq!(
            lowered,
            Type::Named {
                name: "P".to_string(),
                args: vec![],
            }
        );
    }

    // ── Method resolution: receiver_for_method_lookup deref step (sub-item 3a) ──

    #[test]
    fn test_receiver_for_lookup_strips_ref_wrappers() {
        let foo = Type::Named {
            name: "Foo".to_string(),
            args: vec![],
        };
        // `ref Foo` and `mut ref Foo` deref to `Foo` per design.md
        // § Method Resolution Step 1 — same as before sub-item 3a.
        assert_eq!(
            receiver_for_method_lookup(&Type::Ref(Box::new(foo.clone()))),
            foo
        );
        assert_eq!(
            receiver_for_method_lookup(&Type::MutRef(Box::new(foo.clone()))),
            foo
        );
    }

    #[test]
    fn test_receiver_for_lookup_shared_lowers_to_named() {
        // `Type::Shared(S)` lowers to `Type::Named { name: "S", args: [] }`
        // so the candidate-list lookup feeds into the existing
        // user-defined-struct method-resolution path verbatim.
        let shared = Type::Shared("S".to_string());
        assert_eq!(
            receiver_for_method_lookup(&shared),
            Type::Named {
                name: "S".to_string(),
                args: vec![],
            }
        );
    }

    #[test]
    fn test_receiver_for_lookup_rc_arc_deref_to_inner() {
        // `Rc[Foo]` and `Arc[Foo]` strip the wrapper so the inner type's
        // methods become reachable. Args carry through (e.g.
        // `Rc[Vec[i64]]` → `Vec[i64]`).
        let foo = Type::Named {
            name: "Foo".to_string(),
            args: vec![],
        };
        assert_eq!(
            receiver_for_method_lookup(&Type::Rc(Box::new(foo.clone()))),
            foo
        );
        assert_eq!(
            receiver_for_method_lookup(&Type::Arc(Box::new(foo.clone()))),
            foo
        );

        let vec_i64 = Type::Named {
            name: "Vec".to_string(),
            args: vec![Type::Int(IntSize::I64)],
        };
        assert_eq!(
            receiver_for_method_lookup(&Type::Rc(Box::new(vec_i64.clone()))),
            vec_i64
        );
    }

    #[test]
    fn test_receiver_for_lookup_passthrough_for_other_types() {
        // No-op for types without an outer wrapper — TypeParam, primitive,
        // etc. — so the existing arms in `infer_method_call` (TypeParam
        // dispatch, fallthrough) still receive the original shape.
        let tp = Type::TypeParam("T".to_string());
        assert_eq!(receiver_for_method_lookup(&tp), tp);

        let prim = Type::Int(IntSize::I64);
        assert_eq!(receiver_for_method_lookup(&prim), prim);
    }
}

#[cfg(test)]
mod closure_once_callability_inference_tests {
    //! Round 12.44 (Step 2) — closure-expression once-callability
    //! inference at construction. Verifies the typechecker assigns
    //! `Type::OnceFunction` to closures whose body consumes a captured
    //! outer non-Copy binding, `Type::Function` otherwise (capture-free
    //! / read-only-capture / explicit `ref ||` / `mut ref ||` prefix).
    use super::super::*;

    /// Type-check `src`, then return the inferred type of the first
    /// `Function` or `OnceFunction` value in `expr_types` — i.e., the
    /// closure expression's recorded type. Closure expressions are the
    /// only places these variants appear in user programs (no surface
    /// `Fn(...)` / `OnceFn(...)` annotation lower path yet).
    fn first_closure_type(src: &str) -> Type {
        let parsed = crate::parse(src);
        let resolved = crate::resolve(&parsed.program);
        let tc = crate::typecheck(&parsed.program, &resolved);
        for ty in tc.expr_types.values() {
            if matches!(ty, Type::Function { .. } | Type::OnceFunction { .. }) {
                return ty.clone();
            }
        }
        panic!(
            "expected a Function/OnceFunction-typed closure expression in `expr_types`; \
             expr_types: {:?}",
            tc.expr_types
        );
    }

    #[test]
    fn closure_captures_and_consumes_infers_oncefn() {
        // `apply(cfg)`: `apply` takes owned non-Copy `Cfg`, so the
        // capture-position `cfg` is in Consuming mode → outer non-Copy
        // → closure is once-callable → `Type::OnceFunction`.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) { }\n\
                   fn make(cfg: Cfg) {\n\
                       let h = || apply(cfg);\n\
                       let _ = h;\n\
                   }";
        let ty = first_closure_type(src);
        assert!(
            matches!(ty, Type::OnceFunction { .. }),
            "expected OnceFunction; got {}",
            type_display(&ty)
        );
    }

    #[test]
    fn closure_only_reads_capture_infers_fn() {
        // `cfg.name` is a FieldAccess walked in Reading mode at the
        // closure body's top level → the `cfg` identifier-leaf inside
        // is Reading → no consume → repeatable closure → `Function`.
        let src = "struct Cfg { name: i64 }\n\
                   fn make(cfg: Cfg) -> i64 {\n\
                       let h = || cfg.name;\n\
                       cfg.name\n\
                   }";
        let ty = first_closure_type(src);
        assert!(
            matches!(ty, Type::Function { .. }),
            "expected Function; got {}",
            type_display(&ty)
        );
    }

    #[test]
    fn capture_free_closure_infers_fn() {
        // No outer references → no captures → trivially repeatable.
        let src = "fn main() {\n\
                       let h = || 42;\n\
                       let _ = h;\n\
                   }";
        let ty = first_closure_type(src);
        assert!(
            matches!(ty, Type::Function { .. }),
            "expected Function; got {}",
            type_display(&ty)
        );
    }

    #[test]
    fn explicit_ref_prefix_forces_fn_even_when_body_would_consume() {
        // `ref ||` declares the captures as borrows; the round-12.6
        // repeatable-closure rule says these are NOT once-callable
        // regardless of body shape. The body here would otherwise look
        // consume-y to the walker (call with own param slot), but the
        // explicit prefix short-circuits the walk to `Function`.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) { }\n\
                   fn make(cfg: Cfg) {\n\
                       let h = ref || apply(cfg);\n\
                       let _ = h;\n\
                   }";
        let ty = first_closure_type(src);
        assert!(
            matches!(ty, Type::Function { .. }),
            "expected Function (ref prefix forces repeatable); got {}",
            type_display(&ty)
        );
    }

    #[test]
    fn explicit_mut_ref_prefix_forces_fn_even_when_body_would_consume() {
        // `mut ref ||` declares the captures as mutable borrows; same
        // round-12.6 rule. Body shape that would otherwise infer
        // OnceFn must produce `Function` here.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) { }\n\
                   fn make(cfg: Cfg) {\n\
                       let h = mut ref || apply(cfg);\n\
                       let _ = h;\n\
                   }";
        let ty = first_closure_type(src);
        assert!(
            matches!(ty, Type::Function { .. }),
            "expected Function (mut ref prefix forces repeatable); got {}",
            type_display(&ty)
        );
    }

    #[test]
    fn closure_consuming_copy_capture_infers_fn() {
        // `apply(n)` where `n` is `i64` (Copy). Even though `n` is in
        // Consuming mode, Copy types never trigger once-callability —
        // a Copy capture is duplicated, not moved, on every invocation.
        let src = "fn apply(x: i64) { }\n\
                   fn make() {\n\
                       let n: i64 = 42;\n\
                       let h = || apply(n);\n\
                       let _ = h;\n\
                   }";
        let ty = first_closure_type(src);
        assert!(
            matches!(ty, Type::Function { .. }),
            "expected Function (Copy capture, not once-callable); got {}",
            type_display(&ty)
        );
    }

    #[test]
    fn closure_param_shadowing_outer_non_copy_does_not_capture() {
        // The closure's `cfg` parameter shadows the outer `cfg`, so
        // the body's `apply(cfg)` consumes the PARAM, not a capture.
        // No outer non-Copy is consumed → repeatable.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) { }\n\
                   fn make(cfg: Cfg) {\n\
                       let h = |cfg: Cfg| apply(cfg);\n\
                       let _ = h;\n\
                   }";
        let ty = first_closure_type(src);
        assert!(
            matches!(ty, Type::Function { .. }),
            "expected Function (param shadows outer); got {}",
            type_display(&ty)
        );
    }

    #[test]
    fn closure_body_local_let_shadows_outer_non_copy_capture() {
        // A `let cfg = ...` inside the closure body shadows the outer
        // `cfg`. Subsequent `apply(cfg)` inside the body consumes the
        // body-local, not the capture → repeatable.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) { }\n\
                   fn make(cfg: Cfg) {\n\
                       let h = || {\n\
                           let cfg = Cfg { name: 7 };\n\
                           apply(cfg)\n\
                       };\n\
                       let _ = h;\n\
                   }";
        let ty = first_closure_type(src);
        assert!(
            matches!(ty, Type::Function { .. }),
            "expected Function (body let shadows capture); got {}",
            type_display(&ty)
        );
    }
}

#[cfg(test)]
mod once_fn_slot_rejection_tests {
    //! Round 12.45 (Step 3) — caller-side rejection of `OnceFn` arguments at
    //! `Fn(...)` and `ref Fn(...)` parameter slots. The slot promises
    //! repeatable invocation; an `OnceFn` value violates that promise. The
    //! diagnostic kind is `OnceFnIntoFnSlot` (E0235); when the argument is
    //! a closure literal that the typechecker has already classified as
    //! once-callable (Step 2), the message also names the consumed capture.
    use super::super::*;

    fn typecheck_src(src: &str) -> TypeCheckResult {
        let parsed = crate::parse(src);
        let resolved = crate::resolve(&parsed.program);
        crate::typecheck(&parsed.program, &resolved)
    }

    fn errors_of_kind(result: &TypeCheckResult, kind: &TypeErrorKind) -> Vec<TypeError> {
        result
            .errors
            .iter()
            .filter(|e| std::mem::discriminant(&e.kind) == std::mem::discriminant(kind))
            .cloned()
            .collect()
    }

    #[test]
    fn own_fn_slot_rejects_oncefn_closure_literal() {
        // `take(f: Fn())`: owned `Fn()` slot — promises the callee can call
        // `f` any number of times. The closure `|| apply(cfg)` is once-
        // callable (consumes captured non-Copy `cfg`). Step 3 must reject.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) { }\n\
                   fn take(f: Fn()) { f() }\n\
                   fn main() {\n\
                       let cfg = Cfg { name: 7 };\n\
                       take(|| apply(cfg));\n\
                   }";
        let result = typecheck_src(src);
        let hits = errors_of_kind(&result, &TypeErrorKind::OnceFnIntoFnSlot);
        assert_eq!(
            hits.len(),
            1,
            "expected exactly one OnceFnIntoFnSlot error; all errors: {:?}",
            result.errors
        );
        assert!(
            hits[0].message.contains("once-callable"),
            "expected message to mention 'once-callable'; got '{}'",
            hits[0].message
        );
        assert!(
            hits[0].message.contains("'cfg'") || hits[0].message.contains("captured binding"),
            "expected message to name the consumed capture 'cfg'; got '{}'",
            hits[0].message
        );
    }

    #[test]
    fn own_fn_slot_accepts_repeatable_closure() {
        // Capture-free closure → `Type::Function` → fits an own `Fn()` slot.
        let src = "fn take(f: Fn()) { f() }\n\
                   fn main() {\n\
                       take(|| { });\n\
                   }";
        let result = typecheck_src(src);
        let hits = errors_of_kind(&result, &TypeErrorKind::OnceFnIntoFnSlot);
        assert!(
            hits.is_empty(),
            "expected no OnceFnIntoFnSlot error for repeatable closure; got: {:?}",
            hits
        );
    }

    #[test]
    fn own_fn_slot_accepts_explicit_ref_prefix_closure_via_binding() {
        // `ref ||` forces repeatable per round 12.6 even when the body
        // would otherwise look consume-y. `ref` is not legal at call
        // sites (parser rejects), so the closure must be let-bound first;
        // the binding gets `Type::Function`, which the own-Fn slot accepts.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) { }\n\
                   fn take(f: Fn()) { f() }\n\
                   fn main() {\n\
                       let cfg = Cfg { name: 7 };\n\
                       let h = ref || apply(cfg);\n\
                       take(h);\n\
                   }";
        let result = typecheck_src(src);
        let hits = errors_of_kind(&result, &TypeErrorKind::OnceFnIntoFnSlot);
        assert!(
            hits.is_empty(),
            "expected no OnceFnIntoFnSlot error for ref-prefix-bound closure; got: {:?}",
            hits
        );
    }

    #[test]
    fn ref_fn_slot_rejects_oncefn_closure_literal() {
        // `ref Fn()` slot — same once-callability constraint; the callee
        // can dispatch through the ref repeatedly, so a once-callable
        // closure value must be rejected. The closure literal types as
        // bare `OnceFn()`, the slot is `ref Fn()`; the unwrapped shape
        // (Fn vs OnceFn) flags the once-callability violation rather than
        // the ref-vs-bare regular mismatch.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) { }\n\
                   fn take(f: ref Fn()) { }\n\
                   fn main() {\n\
                       let cfg = Cfg { name: 7 };\n\
                       take(|| apply(cfg));\n\
                   }";
        let result = typecheck_src(src);
        let hits = errors_of_kind(&result, &TypeErrorKind::OnceFnIntoFnSlot);
        assert!(
            !hits.is_empty(),
            "expected OnceFnIntoFnSlot error for ref-Fn slot rejection; all errors: {:?}",
            result.errors
        );
    }

    #[test]
    fn cross_call_oncefn_through_fn_slot_rejects_at_inner_site() {
        // Inner `inner(cb: Fn())` — a Fn slot. Outer `forward(cb: Fn())`
        // forwards `cb` to inner. Caller passes a once-callable closure to
        // forward — already a Step-3 violation at the OUTER call site. The
        // test pins that the diagnostic kind fires at the user-visible
        // call site (forward(...)), regardless of how many forwarding
        // hops the typechecker would chase.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) { }\n\
                   fn inner(cb: Fn()) { cb() }\n\
                   fn forward(cb: Fn()) { inner(cb) }\n\
                   fn main() {\n\
                       let cfg = Cfg { name: 7 };\n\
                       forward(|| apply(cfg));\n\
                   }";
        let result = typecheck_src(src);
        let hits = errors_of_kind(&result, &TypeErrorKind::OnceFnIntoFnSlot);
        assert!(
            !hits.is_empty(),
            "expected at least one OnceFnIntoFnSlot error in cross-call forwarding; \
             all errors: {:?}",
            result.errors
        );
    }

    #[test]
    fn method_call_fn_slot_rejects_oncefn_closure_literal() {
        // Method-call slot rejection — the same `Fn()` rule applies to
        // method parameter slots, since the dispatch site routes through
        // `check_call_args_with_substitution` and ultimately
        // `check_assignable`.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) { }\n\
                   struct Runner { }\n\
                   impl Runner {\n\
                       fn drive(self, f: Fn()) { f() }\n\
                   }\n\
                   fn main() {\n\
                       let cfg = Cfg { name: 7 };\n\
                       let r = Runner { };\n\
                       r.drive(|| apply(cfg));\n\
                   }";
        let result = typecheck_src(src);
        let hits = errors_of_kind(&result, &TypeErrorKind::OnceFnIntoFnSlot);
        assert!(
            !hits.is_empty(),
            "expected OnceFnIntoFnSlot error for method-call Fn-slot rejection; \
             all errors: {:?}",
            result.errors
        );
    }

    #[test]
    fn no_typemismatch_double_report_when_oncefn_slot_violation_fires() {
        // The OnceFnIntoFnSlot kind replaces the generic TypeMismatch for
        // this specific shape — emitting both would double-report. The
        // single-error invariant is what makes the new diagnostic useful;
        // this test pins it.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) { }\n\
                   fn take(f: Fn()) { f() }\n\
                   fn main() {\n\
                       let cfg = Cfg { name: 7 };\n\
                       take(|| apply(cfg));\n\
                   }";
        let result = typecheck_src(src);
        let once_hits = errors_of_kind(&result, &TypeErrorKind::OnceFnIntoFnSlot);
        let mismatch_hits = errors_of_kind(&result, &TypeErrorKind::TypeMismatch);
        assert_eq!(once_hits.len(), 1);
        // The TypeMismatch kind may still appear for unrelated reasons,
        // but not for the same span as the OnceFn slot violation.
        let once_span = once_hits[0].span;
        for tm in &mismatch_hits {
            assert!(
                tm.span != once_span,
                "TypeMismatch double-reported at OnceFn slot violation span: {:?}",
                tm
            );
        }
    }

    #[test]
    fn diagnostic_offers_only_routes_that_compile() {
        // B-2026-08-15-26 — was `diagnostic_includes_three_concrete_fix_hints`,
        // which pinned "clone the captured value" as the FIRST of three
        // remedies. The clone route does not work the way that phrasing
        // implies, and this program is the proof: `Cfg` is a plain struct with
        // no `clone` method at all, so the advice the compiler printed here
        // could not even be typed out, let alone compiled.
        //
        // Measured on the shapes that still reach this diagnostic after
        // B-2026-08-15-22, cloning compiles only with FOUR things at once —
        // clone inside the body, an `own` capture prefix, `Clone` on the
        // captured type, and an `allocates` effect on the slot. The last needs
        // the declaration edited, which is the precondition the message
        // attaches to the `OnceFn` route, and that route needs none of the
        // other three. So the clone route is strictly harder than the one it
        // was printed above.
        //
        // What is pinned now: the two routes that were compiled and work, and
        // the ABSENCE of the old unqualified clone advice. The negative
        // assertion is the load-bearing one — a future edit that reinstates
        // "clone the captured value" as a bare remedy fails here.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) { }\n\
                   fn take(f: Fn()) { f() }\n\
                   fn main() {\n\
                       let cfg = Cfg { name: 7 };\n\
                       take(|| apply(cfg));\n\
                   }";
        let result = typecheck_src(src);
        let hits = errors_of_kind(&result, &TypeErrorKind::OnceFnIntoFnSlot);
        assert_eq!(hits.len(), 1, "all errors: {:?}", result.errors);
        let msg = &hits[0].message;
        assert!(
            msg.contains("invoke the closure locally"),
            "missing the invoke-locally route; got '{}'",
            msg
        );
        assert!(
            msg.contains("`OnceFn(...)`"),
            "missing the OnceFn-slot route; got '{}'",
            msg
        );
        assert!(
            !msg.contains("clone the captured value"),
            "the unqualified clone remedy is back; it does not compile for this \
             program (`Cfg` has no `clone`). Got '{}'",
            msg
        );
        // When the clone route IS mentioned, its preconditions travel with it —
        // naming it without them is the defect this row recorded.
        if msg.contains("Cloning the capture") {
            for needed in [
                "`own` capture prefix",
                "`Clone` on the captured type",
                "`allocates`",
            ] {
                assert!(
                    msg.contains(needed),
                    "clone route named without its precondition {needed}; got '{msg}'"
                );
            }
        }
    }

    /// B-2026-08-15-26 — the routes the diagnostic names must COMPILE, and the
    /// ones it declines to offer plainly must not. Prose assertions above pin
    /// the wording; these pin the claims behind it, so the text cannot drift
    /// away from what the compiler accepts without a test going red.
    #[test]
    fn the_offered_routes_actually_compile() {
        let clean = |src: &str, label: &str| {
            let result = typecheck_src(src);
            let hits = errors_of_kind(&result, &TypeErrorKind::OnceFnIntoFnSlot);
            assert!(
                hits.is_empty(),
                "{label}: expected no OnceFnIntoFnSlot; got: {:?}",
                hits
            );
        };
        let rejected = |src: &str, label: &str| {
            let result = typecheck_src(src);
            let hits = errors_of_kind(&result, &TypeErrorKind::OnceFnIntoFnSlot);
            assert_eq!(hits.len(), 1, "{label}: expected the rejection to stand");
        };

        // ROUTE: change the slot to `OnceFn(...)`. No clone, no prefix, no
        // derive — it is the smallest change of the three, which is why the
        // message now names it before the clone.
        clean(
            "struct Cfg { name: i64 }\n\
             fn apply(c: Cfg) { }\n\
             fn take(f: OnceFn()) { f() }\n\
             fn main() {\n\
                 let cfg = Cfg { name: 7 };\n\
                 take(|| apply(cfg));\n\
             }",
            "OnceFn slot",
        );

        // ROUTE: invoke locally instead of routing through a slot.
        clean(
            "struct Cfg { name: i64 }\n\
             fn apply(c: Cfg) { }\n\
             fn main() {\n\
                 let cfg = Cfg { name: 7 };\n\
                 let f = || apply(cfg);\n\
                 f();\n\
             }",
            "invoke locally",
        );

        // NOT A ROUTE: cloning OUTSIDE and capturing the clone. The clone is
        // consumed exactly as the original was, so the closure is still
        // once-callable — this is the reading of the old advice that a reader
        // is most likely to try first, and it changes nothing.
        rejected(
            "fn eat(s: String) { }\n\
             fn take(f: Fn()) { f() }\n\
             fn main() {\n\
                 let b = \"x\";\n\
                 let c = b.clone();\n\
                 take(|| eat(c));\n\
             }",
            "clone outside the body",
        );

        // NOT A ROUTE ON ITS OWN: the `own` capture prefix without a clone.
        // Pinned because the new text names `own` as one of the clone route's
        // preconditions, and a reader could mistake it for a remedy by itself.
        rejected(
            "fn eat(s: String) { }\n\
             fn take(f: Fn()) { f() }\n\
             fn main() {\n\
                 let b = \"x\";\n\
                 take(own || eat(b));\n\
             }",
            "own prefix alone",
        );
    }
}

#[cfg(test)]
mod once_fn_container_slot_tests {
    //! Round 12.46 (Step 4) — once-callability rejection at container element
    //! slots, plus surface `OnceFn(...)` annotation acceptance and for-loop
    //! iteration parity over `Vec[Fn]` and `Vec[OnceFn]`. The active rejection
    //! is at the *insert* (`.push`); iteration falls out for free because
    //! `for f in vec` types `f` as the element type, and Step 1's `Call`
    //! dispatch already accepts both `Function` and `OnceFunction` callees.
    use super::super::*;

    fn typecheck_src(src: &str) -> TypeCheckResult {
        let parsed = crate::parse(src);
        let resolved = crate::resolve(&parsed.program);
        crate::typecheck(&parsed.program, &resolved)
    }

    fn errors_of_kind(result: &TypeCheckResult, kind: &TypeErrorKind) -> Vec<TypeError> {
        result
            .errors
            .iter()
            .filter(|e| std::mem::discriminant(&e.kind) == std::mem::discriminant(kind))
            .cloned()
            .collect()
    }

    #[test]
    fn vec_fn_push_rejects_oncefn_closure_with_untyped_param_once() {
        // Kata 2059: a closure with an unannotated parameter pushed into a
        // `Vec[Fn(..)]` is checked against the element so the parameter
        // takes the element's type. That check refuses a once-callable
        // closure itself, so the slot check after it must not refuse it a
        // second time.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) -> i64 { 0 }\n\
                   fn main() {\n\
                       let cfg = Cfg { name: 7 };\n\
                       let mut v: Vec[Fn(i64) -> i64] = Vec.new();\n\
                       v.push(|x| apply(cfg) + x);\n\
                   }";
        let result = typecheck_src(src);
        let hits = errors_of_kind(&result, &TypeErrorKind::OnceFnIntoFnSlot);
        assert_eq!(
            hits.len(),
            1,
            "expected exactly one OnceFnIntoFnSlot error; all errors: {:?}",
            result.errors
        );
    }

    #[test]
    fn vec_fn_push_rejects_oncefn_closure_literal() {
        // `Vec[Fn()]` element slot — pushing a once-callable closure must
        // reject at the call site of `.push` because the slot promises
        // repeatable invocation. Routes through the new Vec.push slot
        // dispatch into `check_assignable`, which fires `OnceFnIntoFnSlot`
        // (E0235) via Step 3's logic.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) { }\n\
                   fn main() {\n\
                       let cfg = Cfg { name: 7 };\n\
                       let mut v: Vec[Fn()] = Vec.new();\n\
                       v.push(|| apply(cfg));\n\
                   }";
        let result = typecheck_src(src);
        let hits = errors_of_kind(&result, &TypeErrorKind::OnceFnIntoFnSlot);
        assert_eq!(
            hits.len(),
            1,
            "expected exactly one OnceFnIntoFnSlot error at Vec[Fn].push site; \
             all errors: {:?}",
            result.errors
        );
        assert!(
            hits[0].message.contains("once-callable"),
            "expected 'once-callable' in message; got '{}'",
            hits[0].message
        );
        assert!(
            hits[0].message.contains("'cfg'") || hits[0].message.contains("captured binding"),
            "expected consumed-capture name 'cfg' in message; got '{}'",
            hits[0].message
        );
    }

    #[test]
    fn vec_fn_push_accepts_repeatable_closure() {
        // Capture-free closure → `Type::Function` → fits `Vec[Fn()]` element.
        let src = "fn main() {\n\
                       let mut v: Vec[Fn()] = Vec.new();\n\
                       v.push(|| { });\n\
                   }";
        let result = typecheck_src(src);
        let hits = errors_of_kind(&result, &TypeErrorKind::OnceFnIntoFnSlot);
        assert!(
            hits.is_empty(),
            "expected no OnceFnIntoFnSlot for repeatable closure push; got: {:?}",
            hits
        );
        // Also confirm no TypeMismatch crept in for the push arg.
        let mismatch = errors_of_kind(&result, &TypeErrorKind::TypeMismatch);
        assert!(
            mismatch.is_empty(),
            "expected no TypeMismatch errors; got: {:?}",
            mismatch
        );
    }

    #[test]
    fn vec_oncefn_push_accepts_once_callable_closure() {
        // Surface `OnceFn(...)` annotation (round 12.46 Step 4) lets the
        // user opt into a Vec whose element slot accepts once-callable
        // closures. Pushing a closure that consumes a captured non-Copy
        // binding now fits the slot — `OnceFunction` ⇄ `OnceFunction`.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) { }\n\
                   fn main() {\n\
                       let cfg = Cfg { name: 7 };\n\
                       let mut v: Vec[OnceFn()] = Vec.new();\n\
                       v.push(|| apply(cfg));\n\
                   }";
        let result = typecheck_src(src);
        let hits = errors_of_kind(&result, &TypeErrorKind::OnceFnIntoFnSlot);
        assert!(
            hits.is_empty(),
            "expected no OnceFnIntoFnSlot for OnceFn-into-OnceFn slot; got: {:?}",
            hits
        );
        let mismatch = errors_of_kind(&result, &TypeErrorKind::TypeMismatch);
        assert!(
            mismatch.is_empty(),
            "expected no TypeMismatch for OnceFn-into-OnceFn slot; got: {:?}",
            mismatch
        );
    }

    #[test]
    fn vec_oncefn_slot_accepts_function_closure_via_subsumption() {
        // Item 131 sub-step 3 (bidirectional subsumption): a Function-typed
        // closure (repeatable) flows into a Vec[OnceFn] slot. Fn is a subtype
        // of OnceFn — a repeatable callable trivially satisfies the
        // callable-once contract. `is_subtype(OnceFunction, Function)` returns
        // true at check_assignable, so neither TypeMismatch nor
        // OnceFnIntoFnSlot fires.
        //
        // Pre-sub-step-3 this fired TypeMismatch (the old test name was
        // `vec_oncefn_annotation_lowers_to_once_function_type` — which
        // observed the rejection as a side effect of the symmetric
        // types_compatible cross-pair rejection). The annotation is still
        // correctly lowered to OnceFunction; what changed is that the upward
        // direction is now admitted at the slot.
        let src = "fn main() {\n\
                       let mut v: Vec[OnceFn() -> i64] = Vec.new();\n\
                       v.push(|| 7);\n\
                   }";
        let result = typecheck_src(src);
        let mismatch = errors_of_kind(&result, &TypeErrorKind::TypeMismatch);
        assert!(
            mismatch.is_empty(),
            "Function → OnceFn slot is admitted by sub-step 3 subsumption; \
             expected no TypeMismatch but got: {:?}",
            mismatch
        );
        let once_hits = errors_of_kind(&result, &TypeErrorKind::OnceFnIntoFnSlot);
        assert!(
            once_hits.is_empty(),
            "OnceFnIntoFnSlot must not fire for Function → OnceFn (only the \
             reverse direction is the round-12.45 case); got: {:?}",
            once_hits
        );
    }

    #[test]
    fn for_loop_over_vec_fn_invokes_repeatedly() {
        // Iteration over `Vec[Fn()]` yields `f: Fn()` per iteration. The
        // body's `f()` call dispatches against `Type::Function`, which
        // Step 1 made first-class for callee dispatch. No OnceFn ever
        // appears in this path because the slot at insert time was Fn.
        let src = "fn main() {\n\
                       let mut v: Vec[Fn()] = Vec.new();\n\
                       v.push(|| { });\n\
                       v.push(|| { });\n\
                       for f in v {\n\
                           f();\n\
                       }\n\
                   }";
        let result = typecheck_src(src);
        assert!(
            result.errors.is_empty(),
            "expected clean typecheck; got errors: {:?}",
            result.errors
        );
    }

    #[test]
    fn for_loop_over_vec_oncefn_invokes_each_element() {
        // Iteration over `Vec[OnceFn()]` yields `f: OnceFn()` per
        // iteration. The typechecker's Call dispatch matches
        // `Function | OnceFunction`, so the body's `f()` succeeds. Each
        // iteration owns its element (move semantics) so calling once is
        // fine; the body invokes f exactly once.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) { }\n\
                   fn main() {\n\
                       let cfg1 = Cfg { name: 1 };\n\
                       let cfg2 = Cfg { name: 2 };\n\
                       let mut v: Vec[OnceFn()] = Vec.new();\n\
                       v.push(|| apply(cfg1));\n\
                       v.push(|| apply(cfg2));\n\
                       for f in v {\n\
                           f();\n\
                       }\n\
                   }";
        let result = typecheck_src(src);
        assert!(
            result.errors.is_empty(),
            "expected clean typecheck for Vec[OnceFn] iter+invoke; got: {:?}",
            result.errors
        );
    }

    #[test]
    fn vec_fn_push_oncefn_through_intermediate_binding_still_rejects() {
        // The closure is bound to a let first, then pushed. The let's
        // binding type infers to OnceFunction (Step 2) and the push slot
        // check sees OnceFunction → Function and fires E0235. This pins
        // that the Vec.push slot check does not depend on the argument
        // being a closure literal — any once-callable value flowing into
        // the slot rejects.
        let src = "struct Cfg { name: i64 }\n\
                   fn apply(c: Cfg) { }\n\
                   fn main() {\n\
                       let cfg = Cfg { name: 7 };\n\
                       let h = || apply(cfg);\n\
                       let mut v: Vec[Fn()] = Vec.new();\n\
                       v.push(h);\n\
                   }";
        let result = typecheck_src(src);
        let hits = errors_of_kind(&result, &TypeErrorKind::OnceFnIntoFnSlot);
        assert!(
            !hits.is_empty(),
            "expected OnceFnIntoFnSlot when pushing a let-bound once-callable \
             closure into Vec[Fn]; all errors: {:?}",
            result.errors
        );
    }
}

#[cfg(test)]
mod gat_slice4_assoc_projection_args_tests {
    //! GAT slice 4 — `Type::AssocProjection` now carries `args: Vec<Type>`
    //! so a generic-associated-type projection like `F.Mapped[i64]` retains
    //! its instantiation through substitution, free-var search, signature
    //! fresh-var minting, and `type_display`. Slice 4 is plumbing only —
    //! the actual lookup of the GAT's binding RHS + parameter substitution
    //! is slice 5's job. These tests pin the plumbing.
    use super::super::inference::{
        find_unbound_type_param, instantiate_signature_with_fresh_vars, substitute_type_params,
    };
    use super::super::*;
    use std::collections::HashMap;

    fn proj(param: &str, assoc: &str, args: Vec<Type>) -> Type {
        Type::AssocProjection {
            param: param.to_string(),
            assoc: assoc.to_string(),
            args,
            receiver_args: vec![],
            trait_name: None,
        }
    }

    #[test]
    fn type_display_renders_non_generic_projection_unchanged() {
        // The non-GAT shape `F.Item` (empty args) must keep its pre-slice-4
        // surface — pins that the brackets only appear when there's something
        // to put inside.
        let p = proj("F", "Item", vec![]);
        assert_eq!(type_display(&p), "F.Item");
    }

    #[test]
    fn type_display_renders_generic_projection_with_bracket_args() {
        // The GAT shape `F.Mapped[i64]` renders with the args inside `[...]`
        // matching the surface syntax. Multi-arg form uses comma + space
        // separator (consistent with `Named` / `Tuple` formatting).
        let single = proj("F", "Mapped", vec![Type::Int(IntSize::I64)]);
        assert_eq!(type_display(&single), "F.Mapped[i64]");

        let multi = proj("F", "Pair", vec![Type::Int(IntSize::I64), Type::Bool]);
        assert_eq!(type_display(&multi), "F.Pair[i64, bool]");
    }

    #[test]
    fn type_display_renders_nested_projection_args() {
        // `F.Mapped[G.Inner]` — args carry another projection; pin that
        // `type_display` recurses through the args slot.
        let inner = proj("G", "Inner", vec![]);
        let outer = proj("F", "Mapped", vec![inner]);
        assert_eq!(type_display(&outer), "F.Mapped[G.Inner]");
    }

    #[test]
    fn substitute_type_params_walks_projection_args() {
        // `F.Mapped[T]` with `T → i64` in the subst map becomes
        // `F.Mapped[i64]`. `F` itself stays as the textual param name
        // because no subst entry exists for it.
        let mut subs: HashMap<String, SubstValue> = HashMap::new();
        subs.insert("T".to_string(), SubstValue::Type(Type::Int(IntSize::I64)));

        let before = proj("F", "Mapped", vec![Type::TypeParam("T".to_string())]);
        let after = substitute_type_params(&before, &subs);
        assert_eq!(
            after,
            proj("F", "Mapped", vec![Type::Int(IntSize::I64)]),
            "T inside projection args must be substituted; got {}",
            type_display(&after)
        );
    }

    #[test]
    fn substitute_type_params_substitutes_param_and_walks_args_together() {
        // Compound case: `F.Mapped[T]` with both `F → Vec` and `T → i64`
        // → `Vec.Mapped[i64]`. The param-name swap routes through
        // `type_display(concrete)` (the existing pre-slice-4 path); the
        // args walk is the new slice 4 behaviour. Both must apply in the
        // same call so a fully-solved projection reaches resolution with
        // no unresolved pieces.
        let mut subs: HashMap<String, SubstValue> = HashMap::new();
        subs.insert(
            "F".to_string(),
            SubstValue::Type(Type::Named {
                name: "Vec".to_string(),
                args: vec![],
            }),
        );
        subs.insert("T".to_string(), SubstValue::Type(Type::Int(IntSize::I64)));

        let before = proj("F", "Mapped", vec![Type::TypeParam("T".to_string())]);
        let after = substitute_type_params(&before, &subs);
        assert_eq!(
            after,
            proj("Vec", "Mapped", vec![Type::Int(IntSize::I64)]),
            "expected fully-solved Vec.Mapped[i64]; got {}",
            type_display(&after)
        );
    }

    #[test]
    fn find_unbound_type_param_walks_into_projection_args() {
        // `F.Mapped[Q]` where `F` is in scope and `Q` is not — must
        // report `Q` as the unbound param. Pre-slice-4 this returned
        // `None` because the args weren't walked.
        let in_scope = ["F".to_string()];
        let in_scope_refs: std::collections::HashSet<&str> =
            in_scope.iter().map(String::as_str).collect();
        let ty = proj("F", "Mapped", vec![Type::TypeParam("Q".to_string())]);
        assert_eq!(find_unbound_type_param(&ty, &in_scope_refs), Some("Q"));
    }

    #[test]
    fn find_unbound_type_param_still_reports_outer_param_first() {
        // Outer param being unbound takes priority over walking args —
        // the early-return at the projection arm preserves the
        // pre-slice-4 semantics for the non-generic shape.
        let in_scope: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let ty = proj("F", "Mapped", vec![Type::TypeParam("Q".to_string())]);
        assert_eq!(find_unbound_type_param(&ty, &in_scope), Some("F"));
    }

    #[test]
    fn find_unbound_type_param_returns_none_when_outer_and_args_all_in_scope() {
        // Sanity: everything in scope → None. Confirms the args walk
        // doesn't accidentally always report an unbound param.
        let in_scope = ["F".to_string(), "T".to_string()];
        let in_scope_refs: std::collections::HashSet<&str> =
            in_scope.iter().map(String::as_str).collect();
        let ty = proj("F", "Mapped", vec![Type::TypeParam("T".to_string())]);
        assert_eq!(find_unbound_type_param(&ty, &in_scope_refs), None);
    }

    #[test]
    fn instantiate_signature_with_fresh_vars_walks_into_projection_args() {
        // A signature `fn foo[T]() -> F.Mapped[T]` must mint a fresh
        // `TypeVarId` for `T` even though `T` only appears inside the
        // projection's args slot. Pre-slice-4 the `collect` helper
        // skipped projections entirely (the `_ => {}` arm), so the
        // resulting `name_to_id` map didn't include `T`.
        let return_ty = proj("F", "Mapped", vec![Type::TypeParam("T".to_string())]);
        let mut next_type_var: u32 = 0;
        let mut next_const_var: u32 = 0;
        let sig = instantiate_signature_with_fresh_vars(
            &[],
            &return_ty,
            &mut next_type_var,
            &mut next_const_var,
        );
        assert!(
            sig.name_to_id.contains_key("T"),
            "expected T in name_to_id; got keys: {:?}",
            sig.name_to_id.keys().collect::<Vec<_>>()
        );
        // Sanity: the return-type after fresh-var minting carries the
        // TypeVar inside the projection's args (substitute_type_params
        // already does this — the test is structural, but it pins that
        // the two-step pipeline composes cleanly).
        match sig.return_type {
            Type::AssocProjection { args, .. } => {
                assert_eq!(args.len(), 1);
                assert!(
                    matches!(args[0], Type::TypeVar(_)),
                    "expected TypeVar inside projection args after instantiation; got {}",
                    type_display(&args[0])
                );
            }
            other => panic!(
                "expected AssocProjection return type after instantiation; got {}",
                type_display(&other)
            ),
        }
    }

    #[test]
    fn types_compatible_structural_match_on_projection_with_args() {
        // GAT slice 8c — `types_compatible`'s `AssocProjection` arm
        // was wildcard-permissive pre-slice-8c (the previous name was
        // `types_compatible_remains_permissive_for_projection_with_args`).
        // Slice 8c tightened the arm to structural equality only:
        //   - Two `AssocProjection` nodes match iff `param` / `assoc`
        //     / `args` / `receiver_args` all structurally match.
        //   - A one-sided projection vs concrete type returns `false`.
        // This test pins the new structural behaviour at both arms.
        let proj_i64 = proj("F", "Mapped", vec![Type::Int(IntSize::I64)]);
        let proj_i64_alt = proj("F", "Mapped", vec![Type::Int(IntSize::I64)]);
        // Two structurally identical projections compatible.
        assert!(types_compatible(&proj_i64, &proj_i64_alt));
        // One-sided projection vs concrete `i64` no longer permissive.
        let concrete = Type::Int(IntSize::I64);
        assert!(!types_compatible(&proj_i64, &concrete));
        assert!(!types_compatible(&concrete, &proj_i64));
        // Structurally different projections (different assoc name)
        // also fail to match.
        let proj_other = proj("F", "Item", vec![Type::Int(IntSize::I64)]);
        assert!(!types_compatible(&proj_i64, &proj_other));
        // Different args also fail.
        let proj_str = proj("F", "Mapped", vec![Type::Str]);
        assert!(!types_compatible(&proj_i64, &proj_str));
    }
}

#[cfg(test)]
mod gat_slice5_assoc_projection_resolution_tests {
    //! GAT slice 5 — `resolve_assoc_projections` substitutes both the
    //! impl block's generic params (from the struct's `generic_params`
    //! zipped with the projection's `receiver_args`) and the GAT's own
    //! params (from the impl-assoc-type entry's `gat_params` zipped
    //! with the projection's `args`) in a single pass against the
    //! stored template. These tests pin the two-sided substitution end
    //! to end via a minimal typechecker harness, plus the env-side
    //! storage shape that slice 5 introduces.
    use super::super::env::ImplAssocTypeEntry;
    use super::super::inference::substitute_type_params;
    use super::super::*;

    fn typecheck_src(src: &str) -> TypeCheckResult {
        let parsed = crate::parse(src);
        let resolved = crate::resolve(&parsed.program);
        crate::typecheck(&parsed.program, &resolved)
    }

    fn build_typechecker(src: &str) -> TypeChecker<'static> {
        // Mirrors the leaked-borrow helper used elsewhere in this
        // file. Static lifetimes are fine for the test-process scope.
        // build_type_env populates the structs / impls / impl_assoc_types
        // tables we need; check_items walks bodies and is required to
        // process impl blocks' assoc-type bindings (the items.rs
        // handler at the binding registration site).
        let parsed: &'static _ = Box::leak(Box::new(crate::parse(src)));
        let resolved: &'static _ = Box::leak(Box::new(crate::resolve(&parsed.program)));
        let mut tc = TypeChecker::new(&parsed.program, resolved);
        tc.build_type_env();
        tc.check_items();
        tc
    }

    fn proj(param: &str, assoc: &str, args: Vec<Type>, receiver_args: Vec<Type>) -> Type {
        Type::AssocProjection {
            param: param.to_string(),
            assoc: assoc.to_string(),
            args,
            receiver_args,
            trait_name: None,
        }
    }

    // ── ImplAssocTypeEntry storage round-trip ──

    #[test]
    fn impl_assoc_types_entry_records_gat_params_for_generic_binding() {
        // `type Mapped[U] = Wrapper[U]` inside an impl block must
        // register the entry's `gat_params` with `["U"]` so the
        // resolver knows which template TypeParams the projection's
        // `args` substitute. Mirror impl param `T` is in scope too;
        // the GAT-side list is just `[U]`.
        let tc = build_typechecker(
            "trait Functor {\n\
                 type Mapped[U];\n\
             }\n\
             struct Wrapper[T] { x: T }\n\
             impl[T] Functor for Wrapper[T] {\n\
                 type Mapped[U] = Wrapper[U];\n\
             }",
        );
        let entry = tc
            .env
            .impl_assoc_types
            .get(&("Wrapper".to_string(), "Mapped".to_string()))
            .expect("Wrapper.Mapped entry must be registered");
        assert_eq!(entry.gat_params, vec!["U".to_string()]);
        // Template RHS must reference `U` as a TypeParam (not as a
        // free Named) — that's the slice 5 binding-RHS lowering fix.
        match &entry.ty {
            Type::Named { name, args } if name == "Wrapper" => {
                assert_eq!(args.len(), 1);
                assert!(
                    matches!(&args[0], Type::TypeParam(n) if n == "U"),
                    "expected Wrapper[TypeParam(U)] template, got Wrapper[{}]",
                    type_display(&args[0])
                );
            }
            other => panic!("expected Wrapper[U] template, got {}", type_display(other)),
        }
    }

    #[test]
    fn impl_assoc_types_entry_has_empty_gat_params_for_non_generic_binding() {
        // `type Output = i64;` (no `[..]`) → `gat_params: []`. Pins
        // that the slice 5 wrapper doesn't accidentally populate
        // GAT params for the non-generic shape.
        let tc = build_typechecker(
            "trait Mapper {\n\
                 type Output;\n\
             }\n\
             struct Doubler {}\n\
             impl Mapper for Doubler {\n\
                 type Output = i64;\n\
             }",
        );
        let entry = tc
            .env
            .impl_assoc_types
            .get(&("Doubler".to_string(), "Output".to_string()))
            .expect("Doubler.Output entry must be registered");
        assert!(entry.gat_params.is_empty());
        assert_eq!(entry.ty, Type::Int(IntSize::I64));
    }

    // ── resolve_assoc_projections substitution ──

    #[test]
    fn resolve_substitutes_gat_param_from_projection_args() {
        // Headline case: `Doubler.Mapped[i64]` where the impl entry
        // template is `Wrapper[U]` with gat_params=["U"]. Slice 5
        // builds `U → i64` and substitutes → `Wrapper[i64]`.
        let tc = build_typechecker(
            "trait Functor {\n\
                 type Mapped[U];\n\
             }\n\
             struct Doubler {}\n\
             struct Wrapper[T] { x: T }\n\
             impl Functor for Doubler {\n\
                 type Mapped[U] = Wrapper[U];\n\
             }",
        );
        let p = proj("Doubler", "Mapped", vec![Type::Int(IntSize::I64)], vec![]);
        let resolved = tc.resolve_assoc_projections(&p);
        let expected = Type::Named {
            name: "Wrapper".to_string(),
            args: vec![Type::Int(IntSize::I64)],
        };
        assert_eq!(
            resolved,
            expected,
            "expected Wrapper[i64], got {}",
            type_display(&resolved)
        );
    }

    #[test]
    fn resolve_substitutes_both_impl_and_gat_params() {
        // Two-sided case: `Wrapper.Mapped[i64]` with
        // receiver_args=[String] (i.e., the receiver was solved to
        // `Wrapper[String]`). The impl template is `Pair[T, U]` with
        // impl param T and GAT param U. Slice 5 builds
        // `T → String, U → i64` and yields `Pair[String, i64]`.
        let tc = build_typechecker(
            "trait Functor {\n\
                 type Mapped[U];\n\
             }\n\
             struct Wrapper[T] { x: T }\n\
             struct Pair[A, B] { a: A, b: B }\n\
             impl[T] Functor for Wrapper[T] {\n\
                 type Mapped[U] = Pair[T, U];\n\
             }",
        );
        let p = proj(
            "Wrapper",
            "Mapped",
            vec![Type::Int(IntSize::I64)],
            vec![Type::Str],
        );
        let resolved = tc.resolve_assoc_projections(&p);
        let expected = Type::Named {
            name: "Pair".to_string(),
            args: vec![Type::Str, Type::Int(IntSize::I64)],
        };
        assert_eq!(
            resolved,
            expected,
            "expected Pair[String, i64], got {}",
            type_display(&resolved)
        );
    }

    #[test]
    fn resolve_non_generic_path_still_works() {
        // Regression pin: `Doubler.Output` with no args/receiver_args
        // must still resolve to the non-generic binding (the pre-
        // slice-5 behaviour the existing
        // `test_assoc_type_resolved_through_impl` integration test
        // already exercises end-to-end; this is the unit-test pin).
        let tc = build_typechecker(
            "trait Mapper {\n\
                 type Output;\n\
             }\n\
             struct Doubler {}\n\
             impl Mapper for Doubler {\n\
                 type Output = i64;\n\
             }",
        );
        let p = proj("Doubler", "Output", vec![], vec![]);
        let resolved = tc.resolve_assoc_projections(&p);
        assert_eq!(resolved, Type::Int(IntSize::I64));
    }

    #[test]
    fn resolve_falls_through_when_no_entry_found() {
        // Negative pin: when the lookup misses, the projection is
        // reconstructed (not collapsed) so the caller can decide
        // whether to error or wait. Mirrors the pre-slice-5
        // fallback behaviour.
        let tc = build_typechecker("trait T { type A; }");
        let p = proj("NoSuchType", "Foo", vec![], vec![]);
        let resolved = tc.resolve_assoc_projections(&p);
        assert!(matches!(resolved, Type::AssocProjection { .. }));
    }

    // ── direct unit pin on the substitution mechanism ──

    #[test]
    fn substitute_type_params_with_two_sided_subs_resolves_template() {
        // Unit-test the substitution mechanism without the resolver:
        // a `Pair[T, U]` template with `T → String, U → i64` becomes
        // `Pair[String, i64]`. This is the kernel of the two-sided
        // resolution; slice 5's resolver wraps it with the entry
        // lookup and zip-based map construction.
        let template = Type::Named {
            name: "Pair".to_string(),
            args: vec![
                Type::TypeParam("T".to_string()),
                Type::TypeParam("U".to_string()),
            ],
        };
        let mut subs: std::collections::HashMap<String, SubstValue> =
            std::collections::HashMap::new();
        subs.insert("T".to_string(), SubstValue::Type(Type::Str));
        subs.insert("U".to_string(), SubstValue::Type(Type::Int(IntSize::I64)));
        let result = substitute_type_params(&template, &subs);
        assert_eq!(
            result,
            Type::Named {
                name: "Pair".to_string(),
                args: vec![Type::Str, Type::Int(IntSize::I64)],
            }
        );
    }

    // ── ImplAssocTypeEntry independent storage shape ──

    #[test]
    fn impl_assoc_type_entry_construct_and_field_access() {
        // Defensive pin against future refactors: the entry struct
        // is a public storage type; reordering / renaming fields
        // would break the resolver. Construct one by hand and read
        // both fields back.
        let entry = ImplAssocTypeEntry {
            ty: Type::Int(IntSize::I64),
            gat_params: vec!["U".to_string()],
            param_bound_traits: vec![vec!["Show".to_string()]],
            where_clause: None,
        };
        assert_eq!(entry.ty, Type::Int(IntSize::I64));
        assert_eq!(entry.gat_params, vec!["U".to_string()]);
        assert_eq!(entry.param_bound_traits, vec![vec!["Show".to_string()]]);
        assert!(entry.where_clause.is_none());
    }

    // ── type_display with receiver_args ──

    #[test]
    fn type_display_with_receiver_args_renders_bracket_args() {
        // `type_display` for AssocProjection renders
        // `param[receiver_args].assoc[args]` when receiver_args is
        // non-empty. Pin the formatting choice so diagnostic snapshots
        // are stable. The receiver args originally rendered `<...>`
        // (Rust's spelling, inconsistent with the projection's own args
        // one slot over) — B-2026-08-17-15 aligned every generic
        // rendering on the language's `[...]`.
        let bare = proj("F", "Item", vec![], vec![]);
        assert_eq!(type_display(&bare), "F.Item");

        let recv_only = proj("Wrapper", "Item", vec![], vec![Type::Str]);
        assert_eq!(type_display(&recv_only), "Wrapper[String].Item");

        let gat_only = proj("F", "Mapped", vec![Type::Int(IntSize::I64)], vec![]);
        assert_eq!(type_display(&gat_only), "F.Mapped[i64]");

        let both = proj(
            "Wrapper",
            "Mapped",
            vec![Type::Int(IntSize::I64)],
            vec![Type::Str],
        );
        assert_eq!(type_display(&both), "Wrapper[String].Mapped[i64]");
    }

    // ── End-to-end: typechecking a program with GAT resolution ──

    #[test]
    fn typecheck_program_with_gat_impl_resolves_caller_return() {
        // End-to-end smoke: a concrete impl of a trait with a GAT
        // binding, plus a function `caller` whose body calls a
        // trait method returning `Self.Mapped[i64]`. After slice 5
        // resolution, the call's return type is `Vec[i64]`, which
        // must satisfy the caller's declared return type
        // `Vec[i64]`. Pre-slice-5 this worked too (via the
        // permissive projection arm in `types_compatible`); the
        // pin here is that slice 5 doesn't regress the path. Uses
        // `Vec[i64]` for the body return so existing collection
        // inference handles the construction without surfacing
        // struct-literal inference quirks unrelated to slice 5.
        let result = typecheck_src(
            "trait Functor {\n\
                 type Mapped[U];\n\
                 fn map_to_i64(ref self) -> Self.Mapped[i64];\n\
             }\n\
             struct Doubler {}\n\
             impl Functor for Doubler {\n\
                 type Mapped[U] = Vec[U];\n\
                 fn map_to_i64(ref self) -> Vec[i64] {\n\
                     let v: Vec[i64] = Vec.new();\n\
                     v\n\
                 }\n\
             }\n\
             fn caller(d: ref Doubler) -> Vec[i64] {\n\
                 d.map_to_i64()\n\
             }",
        );
        assert!(
            result.errors.is_empty(),
            "expected clean typecheck, got: {:?}",
            result.errors
        );
    }
}

#[cfg(test)]
mod shape_kind_unit_probes {
    //! Phase 11 Q1 unit probes: instantiation descends Shape dims and
    //! unify binds dim metavars.
    use super::super::inference::{
        instantiate_signature_with_fresh_vars, resolve_type_vars, unify_types,
    };
    use super::super::types::{ConstArg, DimArg, FloatSize, Type};

    fn mat(dims: Vec<DimArg>) -> Type {
        Type::Named {
            name: "Mat".to_string(),
            args: vec![Type::Float(FloatSize::F64), Type::Shape(dims)],
        }
    }

    #[test]
    fn instantiation_mints_const_vars_for_shape_dims() {
        let sig_param = mat(vec![
            DimArg::Const(ConstArg::ConstParam("M".to_string())),
            DimArg::Const(ConstArg::ConstParam("K".to_string())),
        ]);
        let ret = mat(vec![DimArg::Const(ConstArg::ConstParam("M".to_string()))]);
        let mut ntv = 0;
        let mut ncv = 0;
        let inst = instantiate_signature_with_fresh_vars(&[sig_param], &ret, &mut ntv, &mut ncv);
        assert_eq!(ncv, 2, "expected fresh ConstVars for M and K, minted {ncv}");
        // The instantiated param must carry ConstVar dims, not ConstParam.
        let Type::Named { args, .. } = &inst.params[0] else {
            panic!()
        };
        let Type::Shape(dims) = &args[1] else {
            panic!()
        };
        assert!(
            matches!(dims[0], DimArg::Const(ConstArg::ConstVar(_))),
            "dim 0 not instantiated: {dims:?}",
        );
        // Unify against a concrete [3, 4] and resolve the return.
        let mut subs = rustc_hash::FxHashMap::default();
        let mut csubs = rustc_hash::FxHashMap::default();
        let actual = mat(vec![
            DimArg::Const(ConstArg::Literal(3)),
            DimArg::Const(ConstArg::Literal(4)),
        ]);
        assert!(unify_types(&inst.params[0], &actual, &mut subs, &mut csubs));
        assert_eq!(csubs.len(), 2, "M and K must bind: {csubs:?}");
        let resolved = resolve_type_vars(
            &inst.return_type,
            &subs,
            &inst.id_to_name,
            &csubs,
            &inst.const_id_to_name,
        );
        let Type::Named { args, .. } = &resolved else {
            panic!()
        };
        let Type::Shape(dims) = &args[1] else {
            panic!()
        };
        assert!(
            matches!(dims[0], DimArg::Const(ConstArg::Literal(3))),
            "return dim must resolve to 3: {dims:?}",
        );
    }
}

#[cfg(test)]
mod number_method_table_tests {
    //! B-2026-10-19-3: every name the number did-you-mean can suggest is a
    //! method the checker accepts.
    use super::super::method_numeric::{
        number_method_suggestion, FLOAT_METHODS, INT_METHODS, SIGNED_INT_METHODS,
        UNSIGNED_INT_METHODS,
    };
    use super::super::types::{FloatSize, IntSize, Type, UIntSize};

    /// A call of each listed method: `x: f64`, `n: i64`, `u: u64`.
    const CALLS: &[(&str, &str)] = &[
        ("abs", "x.abs() n.abs()"),
        ("abs_diff", "n.abs_diff(n) u.abs_diff(u)"),
        ("acos", "x.acos()"),
        ("acosh", "x.acosh()"),
        ("asin", "x.asin()"),
        ("asinh", "x.asinh()"),
        ("atan", "x.atan()"),
        ("atan2", "x.atan2(x)"),
        ("atanh", "x.atanh()"),
        ("bit_length", "n.bit_length() u.bit_length()"),
        ("bits_as_f32", "n.bits_as_f32() u.bits_as_f32()"),
        ("bits_as_f64", "n.bits_as_f64() u.bits_as_f64()"),
        ("cbrt", "x.cbrt()"),
        ("ceil", "x.ceil()"),
        ("checked_abs", "n.checked_abs()"),
        ("checked_add", "n.checked_add(n) u.checked_add(u)"),
        ("checked_div", "n.checked_div(n) u.checked_div(u)"),
        ("checked_ilog", "n.checked_ilog(3) u.checked_ilog(3)"),
        ("checked_ilog10", "n.checked_ilog10() u.checked_ilog10()"),
        ("checked_ilog2", "n.checked_ilog2() u.checked_ilog2()"),
        ("checked_mul", "n.checked_mul(n) u.checked_mul(u)"),
        ("checked_neg", "n.checked_neg() u.checked_neg()"),
        ("checked_pow", "n.checked_pow(3) u.checked_pow(2 as u32)"),
        ("checked_rem", "n.checked_rem(n) u.checked_rem(u)"),
        ("checked_shl", "n.checked_shl(3) u.checked_shl(2 as u32)"),
        ("checked_shr", "n.checked_shr(3) u.checked_shr(2 as u32)"),
        ("checked_sub", "n.checked_sub(n) u.checked_sub(u)"),
        ("clamp", "x.clamp(0.0, 1.0) n.clamp(0, 1) u.clamp(0, 1)"),
        ("clone", "x.clone() n.clone() u.clone()"),
        ("comb", "n.comb(n) u.comb(u)"),
        ("copysign", "x.copysign(x)"),
        ("cos", "x.cos()"),
        ("cosh", "x.cosh()"),
        ("count_ones", "n.count_ones() u.count_ones()"),
        ("count_zeros", "n.count_zeros() u.count_zeros()"),
        ("div_ceil", "n.div_ceil(n) u.div_ceil(u)"),
        (
            "div_euclid",
            "n.div_euclid(n) u.div_euclid(u) x.div_euclid(x)",
        ),
        ("exp", "x.exp()"),
        ("exp2", "x.exp2()"),
        ("exp_m1", "x.exp_m1()"),
        ("floor", "x.floor()"),
        ("fract", "x.fract()"),
        ("gcd", "n.gcd(n) u.gcd(u)"),
        ("lcm", "n.lcm(n) u.lcm(u)"),
        ("is_coprime", "n.is_coprime(n) u.is_coprime(u)"),
        ("hypot", "x.hypot(x)"),
        ("is_finite", "x.is_finite()"),
        ("is_infinite", "x.is_infinite()"),
        ("is_nan", "x.is_nan()"),
        ("is_sign_negative", "x.is_sign_negative()"),
        ("is_sign_positive", "x.is_sign_positive()"),
        ("is_power_of_two", "u.is_power_of_two()"),
        ("ilog", "n.ilog(3) u.ilog(3)"),
        ("ilog10", "n.ilog10() u.ilog10()"),
        ("ilog2", "n.ilog2() u.ilog2()"),
        ("isqrt", "n.isqrt() u.isqrt()"),
        ("leading_ones", "n.leading_ones() u.leading_ones()"),
        ("leading_zeros", "n.leading_zeros() u.leading_zeros()"),
        ("ln", "x.ln()"),
        ("ln_1p", "x.ln_1p()"),
        ("log10", "x.log10()"),
        ("log2", "x.log2()"),
        ("max", "x.max(x) n.max(n) u.max(u)"),
        ("min", "x.min(x) n.min(n) u.min(u)"),
        ("mod_inverse", "n.mod_inverse(n) u.mod_inverse(u)"),
        ("next_power_of_two", "u.next_power_of_two()"),
        (
            "overflowing_add",
            "n.overflowing_add(n) u.overflowing_add(u)",
        ),
        (
            "overflowing_div",
            "n.overflowing_div(n) u.overflowing_div(u)",
        ),
        ("overflowing_abs", "n.overflowing_abs()"),
        ("overflowing_neg", "n.overflowing_neg() u.overflowing_neg()"),
        (
            "overflowing_mul",
            "n.overflowing_mul(n) u.overflowing_mul(u)",
        ),
        (
            "overflowing_pow",
            "n.overflowing_pow(3) u.overflowing_pow(2 as u32)",
        ),
        (
            "overflowing_rem",
            "n.overflowing_rem(n) u.overflowing_rem(u)",
        ),
        (
            "overflowing_sub",
            "n.overflowing_sub(n) u.overflowing_sub(u)",
        ),
        (
            "overflowing_shl",
            "n.overflowing_shl(3) u.overflowing_shl(2 as u32)",
        ),
        (
            "overflowing_shr",
            "n.overflowing_shr(3) u.overflowing_shr(2 as u32)",
        ),
        ("pow", "x.pow(x) n.pow(2) u.pow(2)"),
        ("pow_mod", "n.pow_mod(2,n) u.pow_mod(2,u)"),
        ("powi", "x.powi(2)"),
        ("recip", "x.recip()"),
        (
            "rem_euclid",
            "n.rem_euclid(n) u.rem_euclid(u) x.rem_euclid(x)",
        ),
        ("reverse_bits", "n.reverse_bits() u.reverse_bits()"),
        ("rotate_left", "n.rotate_left(2) u.rotate_left(2)"),
        ("rotate_right", "n.rotate_right(2) u.rotate_right(2)"),
        ("round", "x.round()"),
        ("saturating_abs", "n.saturating_abs()"),
        ("saturating_add", "n.saturating_add(n) u.saturating_add(u)"),
        ("saturating_div", "n.saturating_div(n) u.saturating_div(u)"),
        ("saturating_mul", "n.saturating_mul(n) u.saturating_mul(u)"),
        ("saturating_neg", "n.saturating_neg()"),
        (
            "saturating_pow",
            "n.saturating_pow(3) u.saturating_pow(2 as u32)",
        ),
        ("saturating_sub", "n.saturating_sub(n) u.saturating_sub(u)"),
        ("signum", "x.signum() n.signum()"),
        ("sin", "x.sin()"),
        ("sinh", "x.sinh()"),
        ("sqrt", "x.sqrt()"),
        ("swap_bytes", "n.swap_bytes() u.swap_bytes()"),
        ("tan", "x.tan()"),
        ("tanh", "x.tanh()"),
        ("to_be_bytes", "n.to_be_bytes() u.to_be_bytes()"),
        ("to_bits", "x.to_bits()"),
        ("to_bits32", "x.to_bits32()"),
        ("to_degrees", "x.to_degrees()"),
        ("to_f32", "n.to_f32() u.to_f32()"),
        ("to_f64", "n.to_f64() u.to_f64()"),
        ("to_le_bytes", "n.to_le_bytes() u.to_le_bytes()"),
        ("to_ne_bytes", "n.to_ne_bytes() u.to_ne_bytes()"),
        ("to_radians", "x.to_radians()"),
        ("to_string", "x.to_string() n.to_string() u.to_string()"),
        ("total_cmp", "x.total_cmp(x) x.total_cmp(2.0)"),
        ("trailing_ones", "n.trailing_ones() u.trailing_ones()"),
        ("trailing_zeros", "n.trailing_zeros() u.trailing_zeros()"),
        ("trunc", "x.trunc()"),
        ("unsigned_abs", "n.unsigned_abs()"),
        ("wrapping_abs", "n.wrapping_abs()"),
        ("wrapping_add", "n.wrapping_add(n) u.wrapping_add(u)"),
        ("wrapping_div", "n.wrapping_div(n) u.wrapping_div(u)"),
        ("wrapping_mul", "n.wrapping_mul(n) u.wrapping_mul(u)"),
        ("wrapping_neg", "n.wrapping_neg() u.wrapping_neg()"),
        ("wrapping_pow", "n.wrapping_pow(3) u.wrapping_pow(2 as u32)"),
        ("wrapping_rem", "n.wrapping_rem(n) u.wrapping_rem(u)"),
        ("wrapping_shl", "n.wrapping_shl(3) u.wrapping_shl(2 as u32)"),
        ("wrapping_shr", "n.wrapping_shr(3) u.wrapping_shr(2 as u32)"),
        ("wrapping_sub", "n.wrapping_sub(n) u.wrapping_sub(u)"),
    ];

    #[test]
    fn every_listed_number_method_checks() {
        let lists: [(&str, &[&str]); 4] = [
            ("x.", FLOAT_METHODS),
            ("n.", INT_METHODS),
            ("n.", SIGNED_INT_METHODS),
            ("u.", UNSIGNED_INT_METHODS),
        ];
        let mut body = String::new();
        for (recv, names) in lists {
            for name in names {
                let call = CALLS
                    .iter()
                    .find(|(n, _)| n == name)
                    .unwrap_or_else(|| panic!("no call of `{name}` in CALLS"))
                    .1;
                let want = format!("{recv}{name}(");
                assert!(call.contains(&want), "CALLS `{name}` lacks `{want}`");
                for (i, c) in call.split(' ').filter(|c| c.contains('(')).enumerate() {
                    body.push_str(&format!("    let _{name}_{i} = {c};\n"));
                }
            }
        }
        let src = format!(
            "fn main() {{\n    let x: f64 = 0.5;\n    let n: i64 = 5;\n    let u: u64 = 4;\n{body}}}\n"
        );
        let parsed = crate::parse(&src);
        let resolved = crate::resolve(&parsed.program);
        let result = crate::typecheck(&parsed.program, &resolved);
        assert!(
            result.errors.is_empty(),
            "{:?}\n{src}",
            result.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_number_method_typo_names_the_method() {
        let f64_ = Type::Float(FloatSize::F64);
        let i64_ = Type::Int(IntSize::I64);
        let u64_ = Type::UInt(UIntSize::U64);
        let cases = [
            ("powf", &f64_, Some("pow")),
            ("sqr", &f64_, Some("sqrt")),
            ("count_one", &i64_, Some("count_ones")),
            ("is_power_of_tow", &u64_, Some("is_power_of_two")),
            ("wraping_neg", &i64_, Some("wrapping_neg")),
            ("checked_shll", &u64_, Some("checked_shl")),
            ("zzzzzz", &f64_, None),
        ];
        for (typo, ty, want) in cases {
            assert_eq!(
                number_method_suggestion(typo, ty).as_deref(),
                want,
                "{typo}"
            );
        }
    }
}

#[cfg(test)]
mod vec_method_table_tests {
    //! B-2026-10-19-12: every name the `Vec` did-you-mean can suggest is a
    //! method the checker accepts.
    use super::super::expr_method_call::VEC_METHOD_NAMES;

    /// A call of each listed method: `v`, `w: Vec[i64]`, `s: Vec[String]`,
    /// `vv: Vec[Vec[i64]]`.
    const CALLS: &[(&str, &str)] = &[
        ("as_slice", "v.as_slice()"),
        ("as_slice_mut", "v.as_slice_mut()"),
        ("binary_search", "v.binary_search(1)"),
        ("capacity", "v.capacity()"),
        ("chunks", "v.chunks(2)"),
        ("clear", "v.clear()"),
        ("clone", "v.clone()"),
        ("concat", "vv.concat()"),
        ("contains", "v.contains(1)"),
        ("dedup", "v.dedup()"),
        ("drain", "v.drain(0..0)"),
        ("extend", "v.extend(w.clone())"),
        ("extend_from_slice", "v.extend_from_slice(w.as_slice())"),
        ("fill", "v.fill(0)"),
        ("first", "v.first()"),
        ("get", "v.get(0)"),
        ("insert", "v.insert(0, 5)"),
        ("into_iter", "v.clone().into_iter()"),
        ("is_empty", "v.is_empty()"),
        ("is_sorted", "v.is_sorted()"),
        ("iter", "v.iter()"),
        ("iter_mut", "v.iter_mut()"),
        ("join", "s.join(\",\")"),
        ("last", "v.last()"),
        ("len", "v.len()"),
        ("max", "v.max()"),
        ("min", "v.min()"),
        ("pop", "v.pop()"),
        ("product", "v.product()"),
        ("push", "v.push(1)"),
        ("remove", "v.remove(0)"),
        ("reserve", "v.reserve(4)"),
        ("reserve_exact", "v.reserve_exact(4)"),
        ("resize", "v.resize(4, 0)"),
        ("retain", "v.retain(|x| x > 0)"),
        ("reverse", "v.reverse()"),
        ("sort", "v.sort()"),
        ("sort_desc", "v.sort_desc()"),
        ("sort_by", "v.sort_by(|a, b| a.cmp(b))"),
        ("sort_by_key", "v.sort_by_key(|x| x)"),
        ("sorted", "v.sorted()"),
        ("sorted_by", "v.sorted_by(|a, b| a.cmp(b))"),
        ("split_at", "v.split_at(1)"),
        ("split_off", "v.split_off(1)"),
        ("sum", "v.sum()"),
        ("swap", "v.swap(0, 0)"),
        ("swap_remove", "v.swap_remove(0)"),
        ("to_string", "v.to_string()"),
        ("truncate", "v.truncate(1)"),
        (
            "try_extend_from_slice",
            "v.try_extend_from_slice(w.as_slice())",
        ),
        ("try_insert", "v.try_insert(0, 1)"),
        ("try_push", "v.try_push(1)"),
        ("try_reserve", "v.try_reserve(1)"),
        ("try_resize", "v.try_resize(2, 0)"),
        ("windows", "v.windows(2)"),
    ];

    #[test]
    fn every_listed_vec_method_checks() {
        let mut body = String::new();
        for (i, name) in VEC_METHOD_NAMES.iter().enumerate() {
            let call = CALLS
                .iter()
                .find(|(n, _)| n == name)
                .unwrap_or_else(|| panic!("no call of `{name}` in CALLS"))
                .1;
            assert!(call.contains(&format!(".{name}(")), "CALLS `{name}`");
            body.push_str(&format!("    let _{i} = {call};\n"));
        }
        let src = format!(
            "fn main() {{\n    let mut v: Vec[i64] = Vec.new();\n    \
             let w: Vec[i64] = Vec.new();\n    let s: Vec[String] = Vec.new();\n    \
             let vv: Vec[Vec[i64]] = Vec.new();\n{body}}}\n"
        );
        let parsed = crate::parse(&src);
        let resolved = crate::resolve(&parsed.program);
        let result = crate::typecheck(&parsed.program, &resolved);
        assert!(
            result.errors.is_empty(),
            "{:?}\n{src}",
            result.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
        );
    }
}
