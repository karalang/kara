//! Call expression inference + call-site marker checking +
//! layout-query intrinsic.
//!
//! Houses `infer_call` (the main call dispatch on `ExprKind::Call`),
//! the explicit-generic-args entry (`infer_explicit_generic_args_call`),
//! the `Layout.…(T)` intrinsic resolver (`infer_layout_query_intrinsic`),
//! the call-site `mut`-marker check (`check_call_site_marker` plus
//! `is_arg_forwarded` / `place_root_is_mut_borrow`).
//!
//! Lives in a sibling `impl<'a> super::TypeChecker<'a>` block.

use crate::ast::*;
use crate::cross_task_safe::is_cross_task_safe_with;
use crate::resolver::SpanKey;
use crate::token::Span;

use super::inference::{
    expr_as_type_expr, is_literal_const_arg_expr, resolve_type_var_top, resolve_type_vars,
    resolve_var_compressing, substitute_type_params,
};
use super::types::{type_display, ConstArg, DimArg, IntSize, SubstValue, Type, UIntSize};
use super::{FixIt, TypeErrorKind};
use std::collections::HashMap;

/// What a `BufReader` or `BufWriter` can wrap, of either kind (E0297 judges
/// which side each takes).
const BUF_SOURCES: &[&str] = &[
    "File",
    "ChildStdout",
    "ChildStderr",
    "ChildStdin",
    "TcpStream",
    "TlsStream",
];

/// The refusal of `Default.default()`, which `check_expr` finds again to add
/// the fix the expected type gives.
pub(super) const DEFAULT_NAMES_NO_TYPE: &str =
    "`Default.default()` names no type: `Default` is implemented per type, and its \
     `default` is called on the type, `T.default()` (design.md § `Default`)";

impl<'a> super::TypeChecker<'a> {
    /// `Vec.from(src)`, Rust's `Vec::from` carried over (kata 2897). Kāra
    /// has no such constructor: a list literal is already a `Vec` where no
    /// array is asked for, and a sequence is copied by `.to_vec()`
    /// (library/collections.md). The fix writes the literal alone, or
    /// `src.to_vec()`; the call keeps its `Vec` type so that nothing after
    /// it cascades. Any other argument is named with no fix.
    pub(super) fn check_vec_from(&mut self, src: &Expr, span: &Span) -> Type {
        let src_ty = self.infer_expr(src);
        let resolved = resolve_type_var_top(&src_ty, &self.env.substitutions);
        let element = match &resolved {
            Type::Slice { element, .. } | Type::Array { element, .. } => Some((**element).clone()),
            Type::Named { name, args } if name == "Vec" && args.len() == 1 => Some(args[0].clone()),
            _ => None,
        };
        let Some(element) = element else {
            self.type_error(
                "no associated function 'from' on type 'Vec': Kāra builds a `Vec` \
                 from a list literal, `.to_vec()` or `collect` (library/collections.md)"
                    .to_string(),
                *span,
                TypeErrorKind::NoMethodFound,
            );
            return Type::Error;
        };
        let literal = matches!(src.kind, ExprKind::ArrayLiteral(_));
        let rendered = crate::formatter::render_expr(src);
        let replacement = if literal {
            rendered.clone()
        } else {
            let tight = matches!(
                src.kind,
                ExprKind::Identifier(_)
                    | ExprKind::FieldAccess { .. }
                    | ExprKind::Index { .. }
                    | ExprKind::Call { .. }
                    | ExprKind::MethodCall { .. }
            );
            if tight {
                format!("{rendered}.to_vec()")
            } else {
                format!("({rendered}).to_vec()")
            }
        };
        self.error_fix_diffs.insert(
            SpanKey::from_span(span),
            vec![crate::resolver::TextEdit {
                offset: span.offset,
                length: span.length,
                replacement: replacement.clone(),
            }],
        );
        let how = if literal {
            "a list literal is already a `Vec` where no array is asked for"
        } else {
            "a sequence is copied into a new `Vec` by `.to_vec()`"
        };
        self.type_error(
            format!(
                "no associated function 'from' on type 'Vec': {how}; write `{replacement}` \
                 (library/collections.md)"
            ),
            *span,
            TypeErrorKind::NoMethodFound,
        );
        let ty = Type::Named {
            name: "Vec".to_string(),
            args: vec![element],
        };
        self.record_expr_type(span, &ty);
        ty
    }

    /// `Vec.filled_with(n, f)` (B-2026-12-24-12): no such constructor;
    /// `Vec.from_fn(n, |i| ...)` is the indexed spelling, `|_|` when
    /// the index is unused. Recognized closure forms get illustrative
    /// help, not a Mend edit; the unsupported call remains a type error.
    pub(super) fn check_vec_filled_with(&mut self, args: &[CallArg], span: &Span) -> Type {
        for arg in args {
            self.infer_expr(&arg.value);
        }
        let replacement = if args.len() == 2 {
            let n = crate::formatter::render_expr(&args[0].value);
            match &args[1].value.kind {
                ExprKind::Closure { params, body, .. } if params.is_empty() => Some(format!(
                    "Vec.from_fn({n}, |_| {})",
                    crate::formatter::render_expr(body)
                )),
                ExprKind::Closure { params, .. } if params.len() == 1 => Some(format!(
                    "Vec.from_fn({n}, {})",
                    crate::formatter::render_expr(&args[1].value)
                )),
                _ => None,
            }
        } else {
            None
        };
        let hint = replacement
            .as_deref()
            .map(|r| format!("; write `{r}`"))
            .unwrap_or_default();
        self.type_error(
            format!(
                "no associated function 'filled_with' on type 'Vec': the index-generated \
                 constructor is `Vec.from_fn(n, |i| ...)` (`|_|` when the index is \
                 unused){hint} (library/collections.md)"
            ),
            *span,
            TypeErrorKind::NoMethodFound,
        );
        Type::Error
    }

    /// `Array.from_fn(n, f)` against `expected`, an `Array[T, N]` when the
    /// call has one: `f` is `Fn(i64) -> T` and `n` must be `N`. Without one
    /// `n` is an integer literal, which is the length (B-2026-10-21-30).
    /// The expected length may be a `const` parameter (`Array[T, N]` in
    /// `impl[T, const N: i64]`), which the instance fixes; `n` is checked
    /// against it when the program runs, as for any length.
    pub(super) fn check_array_from_fn(
        &mut self,
        args: &[CallArg],
        expected: Option<(&Type, ConstArg)>,
        span: &Span,
    ) -> Type {
        if args.len() != 2 {
            self.type_error(
                format!(
                    "Array.from_fn expects 2 arguments (n, f), found {}",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for arg in args {
                self.infer_expr(&arg.value);
            }
            return Type::Error;
        }
        let n_ty = self.infer_expr(&args[0].value);
        self.check_i64_arg(&args[0].value, &n_ty);
        let literal = super::TypeChecker::unsuffixed_int_literal_value(&args[0].value);
        let len = match (&expected, literal) {
            (Some((_, ConstArg::Literal(n))), Some(k)) if k != *n as i128 => {
                self.type_error(
                    format!("Array.from_fn builds {k} elements, but the array has {n}"),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
                return Type::Error;
            }
            (Some((_, n)), _) => n.clone(),
            (None, Some(k)) if (0..=i64::MAX as i128).contains(&k) => ConstArg::Literal(k as i64),
            (None, _) => {
                self.type_error(
                    "Array.from_fn needs the array's length: write `n` as an integer \
                     literal, or give the result an `Array[T, N]` type"
                        .to_string(),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
                self.infer_expr(&args[1].value);
                return Type::Error;
            }
        };
        let idx_ty = Type::Int(IntSize::I64);
        let elem = match expected {
            Some((elem, _)) => {
                let f_ty = Type::Function {
                    cross_task: Default::default(),
                    params: vec![idx_ty],
                    return_type: Box::new(elem.clone()),
                };
                self.check_expr(&args[1].value, &f_ty);
                elem.clone()
            }
            None => {
                if matches!(&args[1].value.kind, ExprKind::Closure { .. }) {
                    self.closure_param_seeds.insert(
                        SpanKey::from_span(&args[1].value.span),
                        vec![idx_ty.clone()],
                    );
                }
                let f_ty = self.infer_expr(&args[1].value);
                match resolve_type_var_top(&f_ty, &self.env.substitutions) {
                    Type::Function {
                        params,
                        return_type,
                        ..
                    }
                    | Type::OnceFunction {
                        params,
                        return_type,
                        ..
                    } if params.len() == 1 => {
                        self.check_assignable(&idx_ty, &params[0], args[1].value.span);
                        resolve_type_var_top(&return_type, &self.env.substitutions)
                    }
                    Type::Error => return Type::Error,
                    other => {
                        self.type_error(
                            format!(
                                "Array.from_fn expects a function of the index, got '{}'",
                                type_display(&other)
                            ),
                            args[1].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                        return Type::Error;
                    }
                }
            }
        };
        let ty = Type::Array {
            element: Box::new(elem),
            size: len,
        };
        self.record_expr_type(span, &ty);
        ty
    }

    /// Render the wrong-number-of-arguments message. For a free fn with
    /// defaulted trailing parameters (`fn_name` resolvable in
    /// `fn_default_arg_counts`), the expectation reads as a range —
    /// "expected between 1 and 4 argument(s)" — since a caller may omit any
    /// trailing defaulted suffix (design.md § Default Parameter Values; the
    /// pre-resolve fill in `crate::default_args` completes every fillable
    /// call before this phase runs).
    pub(super) fn arity_error_message(
        &self,
        param_count: usize,
        found: usize,
        fn_name: Option<&str>,
    ) -> String {
        if let Some(&defaults) = fn_name.and_then(|n| self.env.fn_default_arg_counts.get(n)) {
            let min = param_count.saturating_sub(defaults);
            return format!(
                "expected between {} and {} argument(s), found {} — \
                 {} trailing parameter(s) have defaults and may be omitted",
                min, param_count, found, defaults
            );
        }
        // Rust's `mpsc::channel()` (kata 1114): the prelude's `channel`
        // returns a `Sender` and `Receiver` and takes its capacity.
        let prelude_channel = fn_name == Some("channel")
            && found == 0
            && param_count == 1
            && self.env.functions.get("channel").is_some_and(|sig| {
                matches!(&sig.return_type, Type::Tuple(parts)
                    if matches!(parts.first(), Some(Type::Named { name, .. }) if name == "Sender"))
            });
        if prelude_channel {
            return "expected 1 argument(s), found 0: `channel` takes its capacity, \
                    `channel(n)`, n the most messages that may wait unreceived. Kāra's \
                    channels are bounded (docs/library/concurrency.md), where Rust's \
                    `mpsc::channel()` is not"
                .to_string();
        }
        format!("expected {} argument(s), found {}", param_count, found)
    }

    /// design.md §8: `[T]` is never applied at a call site. `karac check`
    /// reports each older form with the spelling that replaces it; `build`
    /// and `run` still accept them while sources migrate.
    fn reject_call_site_type_args(&mut self, callee: &Expr) {
        let fix = match &callee.kind {
            // `f[A, B](x)`. `size_of[T]` in this shape is what the parser
            // builds for `T.size_of()`; written by hand it is the
            // single-argument index form below.
            ExprKind::Path {
                segments,
                generic_args: Some(_),
            } if segments.len() == 1
                && !matches!(segments[0].as_str(), "size_of" | "align_of")
                && !crate::parser::starts_upper(&segments[0]) =>
            {
                Some(format!(
                    "`{}` cannot take type arguments at the call; annotate the result \
                     or a parameter so the types are inferred",
                    segments[0]
                ))
            }
            // `Ok[i64, String](3)`: the brackets were dropped without a
            // word, so the `Ok`'s error type stayed unsolved
            // (B-2026-11-08-23). The type goes on the receiver.
            ExprKind::Path {
                segments,
                generic_args: Some(ga),
            } if segments.len() == 1 && matches!(segments[0].as_str(), "Ok" | "Err" | "Some") => {
                let shown: Vec<String> = ga
                    .iter()
                    .filter_map(|a| match a {
                        GenericArg::Type(t) => Some(crate::formatter::render_type_expr(t)),
                        _ => None,
                    })
                    .collect();
                let ty = if segments[0] == "Some" {
                    "Option"
                } else {
                    "Result"
                };
                Some(format!(
                    "a variant takes its types from the enum, so write `{ty}[{}].{}(..)`, \
                     or annotate the binding (`let x: {ty}[{}] = {}(..);`)",
                    shown.join(", "),
                    segments[0],
                    shown.join(", "),
                    segments[0],
                ))
            }
            ExprKind::Index { object, index } => match &object.kind {
                ExprKind::Identifier(name) if name == "size_of" || name == "align_of" => {
                    expr_as_type_expr(index).map(|t| {
                        format!(
                            "write `{}.{name}()`",
                            crate::formatter::render_type_expr(&t)
                        )
                    })
                }
                ExprKind::FieldAccess { object: m, field } => match &m.kind {
                    ExprKind::Identifier(module)
                        if self
                            .env
                            .functions
                            .contains_key(&format!("{module}.{field}"))
                            && expr_as_type_expr(index).is_some() =>
                    {
                        Some(format!(
                            "write `{module}.{field}()` and annotate the result's type \
                             (`let p: *const T = ptr.null();`)"
                        ))
                    }
                    _ => None,
                },
                ExprKind::Identifier(name)
                    if is_literal_const_arg_expr(index)
                        && self
                            .env
                            .functions
                            .get(name)
                            .is_some_and(|s| !s.generic_params.is_empty()) =>
                {
                    Some(format!(
                        "`{name}` cannot take a const argument at the call; annotate the \
                         result so it is inferred"
                    ))
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(fix) = fix {
            self.type_error(
                format!("Kāra has no call-site type arguments (design.md §8): {fix}"),
                callee.span,
                TypeErrorKind::TypeMismatch,
            );
        }
    }

    /// `(explicit_args, formal_generic_params)` into the call-args
    /// substitution flow so the inference solver pre-binds each
    /// ConstVar / TypeVar to its user-supplied value before
    /// arg-position unification.
    pub(super) fn infer_explicit_generic_args_call(
        &mut self,
        name: &str,
        explicit_args: &[GenericArg],
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        // Built-in `Vector[T, N](lane0, lane1, ...)` construction (design.md
        // § Portable SIMD). Not a user function — intercept before the
        // function-table lookup. One value argument per lane.
        if name == "Vector" {
            return self.infer_vector_construction(explicit_args, args, span);
        }
        let Some(sig) = self.env.functions.get(name).cloned() else {
            // No matching function — fall through to the bare-identifier
            // dispatch via a synthetic Identifier callee so existing
            // error reporting fires.
            let synthetic = Expr {
                id: crate::ids::NodeId::DUMMY,
                kind: ExprKind::Identifier(name.to_string()),
                span: *span,
            };
            return self.infer_call(&synthetic, args, span);
        };
        if args.len() != sig.params.len() {
            self.type_error(
                self.arity_error_message(sig.params.len(), args.len(), Some(name))
                    + &spread_note(args),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for arg in args {
                self.infer_expr(&arg.value);
            }
            return sig.return_type;
        }
        let formal_generic_params = sig.generic_params.clone();
        let where_clause = sig.where_clause.clone();
        self.call_borrowed_fn_params = self.d5_borrowed_fn_params(name);
        self.call_mut_fn_params = self.mut_fn_params(name);
        // A free function has no receiver: the substitution of an enclosing
        // method call whose closure argument this call sits in is not its
        // own (an `apply[T, F: Fn(ref T) -> T]` inside `.map(|v| ..)` read
        // its `T` as the iterator's).
        let saved_receiver = self.call_bound_receiver_subs.take();
        let ret = self.check_call_args_with_substitution_full(
            args,
            &sig.params,
            &sig.return_type,
            span,
            true,
            Some(explicit_args),
            Some(&formal_generic_params),
            where_clause.as_ref(),
            span,
        );
        self.call_bound_receiver_subs = saved_receiver;
        ret
    }

    /// Type-check a `Vector[T, N](lane0, …, lane{N-1})` construction.
    ///
    /// Slice 1 scope: concrete element / lane-count construction. The element
    /// type and lane count are lowered through [`lower_vector_type`] (which
    /// enforces numeric `T` and `N > 0` and emits its own diagnostics); each
    /// value argument is then checked against the element type, and the arg
    /// count must equal `N`. Returns `Type::Vector { element, lanes }` so the
    /// result flows into binop / index / assignment positions.
    fn infer_vector_construction(
        &mut self,
        explicit_args: &[GenericArg],
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let lowered = self.lower_vector_type(&Some(explicit_args.to_vec()), &[], span);
        let Some(Type::Vector { element, lanes }) = lowered else {
            // `lower_vector_type` already reported the bad element/lane shape.
            // Still walk the args so downstream inference doesn't cascade.
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Error;
        };
        if let ConstArg::Literal(n) = &lanes {
            if args.len() as i64 != *n {
                self.type_error(
                    format!(
                        "Vector[{}, {}] construction expects {} lane argument(s), found {}",
                        type_display(&element),
                        n,
                        n,
                        args.len()
                    ),
                    *span,
                    TypeErrorKind::WrongNumberOfArgs,
                );
            }
        }
        // Each lane value must be assignable to the element type. `check_expr`
        // threads the element type as the expected type so suffixed literals
        // and exact-typed bindings resolve cleanly.
        for a in args {
            self.check_expr(&a.value, &element);
        }
        let result = Type::Vector { element, lanes };
        self.record_expr_type(span, &result);
        result
    }

    /// Type-check a call to a layout-introspection intrinsic
    /// (`size_of[T]()` / `align_of[T]()`). Both share the same shape:
    /// exactly one type argument, no value arguments, returns `usize`.
    /// Per `design.md § Field Offsets`, opaque foreign types are
    /// rejected with `error[E_OPAQUE_TYPE_NO_KNOWN_SIZE]` since their
    /// layout is unknown to Kāra.
    ///
    /// The type argument is lowered via `lower_type_expr_inner(_, _, true)`
    /// so the slice-1b walker's `E_OPAQUE_TYPE_REQUIRES_INDIRECTION`
    /// emission is suppressed — for layout queries, "wrap in `ref T`"
    /// is the wrong remediation hint (`size_of[ref Foo]()` measures
    /// the reference, not Foo). The `parent_is_ref = true` flag is a
    /// minor semantic misnomer here ("opaque is allowed at this leaf
    /// because the caller will check it explicitly"), but reusing the
    /// existing flag keeps `lower_type_expr_inner` from sprouting a
    /// second control parameter.
    /// Type `ref_eq(a, b) -> bool` (design.md § Equality Semantics): both args
    /// must be the SAME `shared` type — reference identity is only meaningful
    /// for explicit reference-semantics values. A non-shared arg is a type
    /// error pointing the user at `==` (structural equality).
    pub(super) fn infer_ref_eq_intrinsic(&mut self, args: &[CallArg], span: &Span) -> Type {
        if args.len() != 2 {
            self.type_error(
                format!("`ref_eq` takes exactly two arguments, got {}", args.len()),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Bool;
        }
        let ta = self.infer_expr(&args[0].value);
        let tb = self.infer_expr(&args[1].value);
        for (t, a) in [(&ta, &args[0]), (&tb, &args[1])] {
            if !matches!(t, Type::Shared(_) | Type::Error) {
                self.type_error(
                    format!(
                        "`ref_eq` compares reference identity of `shared` values only; \
                         `{}` is not a `shared` type — use `==` for structural equality",
                        type_display(t)
                    ),
                    a.value.span,
                    TypeErrorKind::TraitBoundNotSatisfied,
                );
            }
        }
        // Both shared but of different types: reference identity across distinct
        // types can never hold and is almost certainly a mistake.
        if let (Type::Shared(na), Type::Shared(nb)) = (&ta, &tb) {
            if na != nb {
                self.type_error(
                    format!(
                        "`ref_eq` compares two values of the SAME `shared` type; \
                         got `shared {na}` and `shared {nb}`"
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
        Type::Bool
    }

    /// Type `a.ref_eq(b) -> bool` on a handle of the `shared` type `name`:
    /// `b` must be a handle of the same type, or a reference to one.
    pub(super) fn infer_ref_eq_method(
        &mut self,
        name: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let [arg] = args else {
            self.type_error(
                format!("`ref_eq` takes one argument, got {}", args.len()),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for a in args {
                self.infer_expr(&a.value);
            }
            return Type::Bool;
        };
        let t = self.infer_expr(&arg.value);
        let t = match t {
            Type::Ref(inner) | Type::MutRef(inner) => *inner,
            t => t,
        };
        match &t {
            Type::Shared(other) if other == name => {}
            Type::Error => {}
            Type::Shared(other) => self.type_error(
                format!(
                    "`ref_eq` compares two handles of the SAME `shared` type; \
                     got `shared {name}` and `shared {other}`"
                ),
                arg.value.span,
                TypeErrorKind::TypeMismatch,
            ),
            other => self.type_error(
                format!(
                    "`ref_eq` compares a `shared {name}` handle with another; `{}` is not \
                     one — use `==` for structural equality",
                    type_display(other)
                ),
                arg.value.span,
                TypeErrorKind::TypeMismatch,
            ),
        }
        Type::Bool
    }

    pub(super) fn infer_layout_query_intrinsic(
        &mut self,
        name: &str,
        explicit_args: &[GenericArg],
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        if !args.is_empty() {
            self.type_error(
                format!(
                    "error[E_LAYOUT_QUERY_TAKES_NO_ARGS]: `{name}` takes no \
                     arguments: the type it measures is its receiver, `T.{name}()`"
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for a in args {
                self.infer_expr(&a.value);
            }
        }
        let usize_ty = Type::UInt(UIntSize::Usize);
        let type_arg_expr = match explicit_args {
            [GenericArg::Type(te)] => te,
            _ => {
                self.type_error(
                    format!(
                        "error[E_LAYOUT_QUERY_TYPE_ARG_REQUIRED]: `{name}` measures \
                         one type, written as its receiver: `T.{name}()`"
                    ),
                    *span,
                    TypeErrorKind::WrongNumberOfArgs,
                );
                return usize_ty;
            }
        };
        let resolved = self.lower_type_expr_inner(type_arg_expr, &[], true);
        // Typed HIR reads the queried type as the call's one type argument.
        if let Some((node, key)) = self.current_call_node {
            if key == SpanKey::from_span(span) && !node.is_dummy() {
                self.node_call_subs
                    .entry(node)
                    .or_default()
                    .insert("T".to_string(), resolved.clone());
            }
        }
        if let Type::Named {
            name: ref ty_name, ..
        } = resolved
        {
            if self.env.opaque_foreign_types.contains(ty_name) {
                self.type_error(
                    format!(
                        "error[E_OPAQUE_TYPE_NO_KNOWN_SIZE]: `{name}` cannot be \
                         applied to opaque foreign type '{ty_name}'; the type's \
                         size and alignment are unknown to Kāra"
                    ),
                    type_arg_expr.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
        usize_ty
    }

    /// Type `collect_all(|| a, || b, …)` — the heterogeneous fixed-arity
    /// (2..=8) parallel gather. Each branch is a zero-arg closure
    /// `Fn() -> Result[Ai, Ei]` (explicit `|| …` for now — auto-thunking
    /// of bare expressions is a follow-up); the result is the tuple
    /// `(Result[A1,E1], …, Result[An,En])`, preserving each branch's own
    /// success/error types. `Type::Error` branches degrade to an `Error`
    /// tuple element so a single bad branch doesn't cascade.
    fn infer_collect_all(&mut self, args: &[CallArg], span: &Span) -> Type {
        if !(2..=8).contains(&args.len()) {
            self.type_error(
                format!(
                    "collect_all takes 2 to 8 branches, found {} (for a single \
                     homogeneous Vec of branches use collect_all_vec)",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for arg in args {
                self.infer_expr(&arg.value);
            }
            return Type::Error;
        }
        let mut elem_types: Vec<Type> = Vec::with_capacity(args.len());
        for (i, arg) in args.iter().enumerate() {
            let arg_ty = self.infer_expr(&arg.value);
            // A branch is either an explicit zero-arg closure
            // `|| Result[…]` (use its return type) OR a bare expression
            // `fetch()` of type `Result[…]` that the lowering pass
            // auto-thunks into `|| fetch()` (use the expression's own
            // type). Either way the branch result type is checked to be a
            // `Result[A, E]` below.
            let ret = match &arg_ty {
                Type::Function {
                    params,
                    return_type,
                    ..
                }
                | Type::OnceFunction {
                    params,
                    return_type,
                    ..
                } if params.is_empty() => (**return_type).clone(),
                // A closure that takes arguments is not a valid branch (a
                // branch is invoked with no args).
                Type::Function { .. } | Type::OnceFunction { .. } => {
                    self.type_error(
                        format!(
                            "collect_all branch {} must be a zero-argument closure, \
                             found '{}'",
                            i + 1,
                            type_display(&arg_ty)
                        ),
                        arg.value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                    Type::Error
                }
                // Bare-expression (auto-thunked) branch: the argument's own
                // type is the branch result.
                other => other.clone(),
            };
            // …whose return type is a Result[A, E].
            let elem = match &ret {
                Type::Named { name, args: targs } if name == "Result" && targs.len() == 2 => {
                    ret.clone()
                }
                Type::Error => Type::Error,
                _ => {
                    self.type_error(
                        format!(
                            "collect_all branch {} must return Result[T, E], found '{}'",
                            i + 1,
                            type_display(&ret)
                        ),
                        arg.value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                    Type::Error
                }
            };
            elem_types.push(elem);
        }
        Type::Tuple(elem_types)
    }

    /// Type a call to the comptime stdlib modules `ast` / `compiler`
    /// (substrate 3). Returns `Some(ret)` when `module` is a comptime module
    /// (so the caller short-circuits normal dispatch), `None` otherwise.
    ///
    /// - `ast.expr(s: String) -> Expr` — quasi-quote AST builder.
    /// - `compiler.error(msg: String) -> ()` — compile-time diagnostic.
    ///
    /// Both are comptime-only: a use at runtime is
    /// `E_COMPTIME_MODULE_AT_RUNTIME`. Unknown members of a comptime module
    /// are rejected here rather than falling through to the generic
    /// (and confusing) "undefined function" path.
    pub(super) fn comptime_module_call_type(
        &mut self,
        module: &str,
        member: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Option<Type> {
        if module != "ast" && module != "compiler" {
            return None;
        }
        // A local or parameter of that name shadows the module, as it does
        // any other (B-2026-10-15-37).
        if self.local_scope.lookup(module).is_some() {
            return None;
        }
        // Infer args once up front (uniform with the rest of dispatch and so
        // arg-internal diagnostics still fire on the error paths below).
        let arg_tys: Vec<Type> = args.iter().map(|a| self.infer_expr(&a.value)).collect();

        if self.comptime_depth == 0 {
            self.type_error_with_help(
                format!(
                    "error[E_COMPTIME_MODULE_AT_RUNTIME]: the `{module}` module is only \
                     available inside a `comptime` context (deferred.md § Comptime — Comptime \
                     stdlib surface)"
                ),
                *span,
                TypeErrorKind::TypeMismatch,
                format!(
                    "call it inside a `comptime {{ ... }}` block or a `comptime fn`, where \
                     `{module}` values exist"
                ),
            );
            return Some(Type::Error);
        }

        // Shared one-`String`-argument validation.
        let expect_one_string = |this: &mut Self, what: &str| {
            if arg_tys.len() != 1 {
                this.type_error(
                    format!("`{what}` expects 1 argument, got {}", arg_tys.len()),
                    *span,
                    TypeErrorKind::WrongNumberOfArgs,
                );
            } else if !matches!(arg_tys[0], Type::Str | Type::Error) {
                this.type_error(
                    format!(
                        "`{what}` expects a `String` argument, got `{}`",
                        type_display(&arg_tys[0])
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        };

        match (module, member) {
            ("ast", "expr") => {
                expect_one_string(self, "ast.expr");
                Some(Type::Named {
                    name: "Expr".to_string(),
                    args: vec![],
                })
            }
            ("ast", "item") => {
                expect_one_string(self, "ast.item");
                Some(Type::Named {
                    name: "Item".to_string(),
                    args: vec![],
                })
            }
            ("compiler", "error") => {
                expect_one_string(self, "compiler.error");
                Some(Type::Unit)
            }
            _ => {
                self.type_error(
                    format!(
                        "`{module}` has no comptime member `{member}`; this slice supports \
                         `ast.expr(s)`, `ast.item(s)` and `compiler.error(msg)`"
                    ),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                Some(Type::Error)
            }
        }
    }

    /// True when `ty` (recursively, through the substitution map) contains
    /// no unresolved inference vars, unbound type params, or `Error` — the
    /// design.md:7217 — "Any provider passed to `with_provider` must implement
    /// all declared bounds". Nothing checked it. B-2026-08-19-4.
    ///
    /// A struct carrying an INHERENT method of the right name and shape, but no
    /// `impl Trait for U`, passed resolve, typecheck and effectcheck, then died
    /// in codegen with a message about the vtable — an implementation detail,
    /// naming neither the `with_provider` line that supplied the wrong provider
    /// nor the trait the author forgot to implement. `--interp` accepted the
    /// same program and printed an answer, so it was also a live run-vs-build
    /// divergence rather than only a phase-ordering problem.
    ///
    /// CHECKED FROM THE INFERRED TYPE, not from a syntactic guess. The row
    /// proposed reusing `env_build`'s `provider_type_name` recovery, which
    /// walks `let` bindings and constructor calls to name the provider's type;
    /// that pass needs it because it runs before inference. Here inference has
    /// already produced `provider_ty`, so every shape it types is covered —
    /// including the ones the syntactic walk cannot see (a provider returned by
    /// a method, read out of a field, or handed in as a parameter).
    ///
    /// SILENT ON A BARE RESOURCE and on a type parameter. A resource with no
    /// declared trait has no bound to satisfy (design.md § "Trait bound is
    /// optional"), and a generic provider's obligation belongs to its own
    /// bound list, which `validate_all_bounds` already checks at the
    /// declaration.
    pub(super) fn check_provider_satisfies_declared_bound(
        &mut self,
        resource: &str,
        provider_ty: &Type,
        span: &Span,
    ) {
        let core = self.cli_lint_overrides.strict_core;
        let bounds = match self.user_effect_resources.get(resource).cloned() {
            Some(b) => b,
            // core-semantics.md §14.7: a fake for a program-rooted resource
            // implements the library's provider trait, whose methods all
            // have default bodies, so it states only those it uses.
            None if core => match crate::typechecker::library_provider_trait(resource) {
                Some(t) => vec![crate::ast::ProviderBound {
                    name: t.to_string(),
                    args: None,
                    name_span: *span,
                }],
                None => return,
            },
            None => return,
        };
        if bounds.is_empty() {
            // §14.1: a resource with no bound is annotation-only. Legacy
            // dispatches it through a representative impl; the core has no
            // interface to call through. A library resource with no trait
            // yet (`std.web`'s `Display`) is the library's gap, not the
            // program's.
            if core && !crate::prelude::library_declares_resource(resource) {
                self.type_error(
                    format!(
                        "`effect resource {resource};` declares no provider trait, so it \
                         cannot be bound with `with_provider` (core-semantics.md §14.1): \
                         declare the trait its providers implement, \
                         `effect resource {resource}: SomeTrait;`, and implement it for \
                         the provider"
                    ),
                    *span,
                    TypeErrorKind::TraitBoundNotSatisfied,
                );
            }
            return;
        }
        // An unresolved or already-broken provider type produced its own
        // diagnostic; a bound complaint on top would name a type the author
        // never wrote.
        if matches!(provider_ty, Type::Error | Type::TypeParam(_)) {
            return;
        }
        // ALL declared bounds, not just the first — design.md:7217 says "all
        // declared bounds", and a provider that implements `A` but not `B` is
        // exactly as unusable as one that implements neither: codegen builds
        // the resource's vtable from both bounds' methods (B-2026-08-19-3).
        // Each unsatisfied bound gets its own diagnostic naming its own
        // missing impl, since each needs its own `impl … for …` to fix.
        let declared = bounds
            .iter()
            .map(|b| b.name.clone())
            .collect::<Vec<_>>()
            .join(" + ");
        for bound in &bounds {
            if self.type_satisfies_bound(provider_ty, &bound.name) {
                continue;
            }
            let trait_name = &bound.name;
            let shown = crate::typechecker::types::type_display(provider_ty);
            self.type_error(
                format!(
                    "provider of type '{shown}' does not implement `{trait_name}`, a provider \
                     trait declared by `effect resource {resource}: {declared};` — add \
                     `impl {trait_name} for {shown} {{ ... }}`"
                ),
                *span,
                TypeErrorKind::TraitBoundNotSatisfied,
            );
        }
    }

    /// gate for committing a `with_provider` call to its closure's return
    /// type (B-2026-07-31-20). Conservative on unknown container shapes
    /// (defaults to concrete for leaf scalars and unmodeled variants).
    /// `got`, a `with_provider` closure's return type, with each part it
    /// leaves open (an unsolved variable, or a parameter of a signature the
    /// closure's `Ok(v)` / `Err(e)` came from) taken from `want`, the type
    /// the call is checked against; `None` where the two disagree on a part
    /// `got` decides (B-2026-11-23-20).
    fn wp_fill_open(&self, want: &Type, got: &Type) -> Option<Type> {
        let got = self.resolved_now(got);
        if matches!(got, Type::TypeVar(_))
            || (matches!(got, Type::TypeParam(_)) && self.mentions_foreign_param(&got))
        {
            return Self::wp_ret_is_fully_concrete(want, &self.env.substitutions)
                .then(|| want.clone());
        }
        match (want, &got) {
            (Type::Named { name: a, args: wa }, Type::Named { name: b, args: ga })
                if a == b && wa.len() == ga.len() =>
            {
                let args = wa
                    .iter()
                    .zip(ga)
                    .map(|(w, g)| self.wp_fill_open(w, g))
                    .collect::<Option<Vec<_>>>()?;
                Some(Type::Named {
                    name: a.clone(),
                    args,
                })
            }
            (Type::Tuple(ws), Type::Tuple(gs)) if ws.len() == gs.len() => ws
                .iter()
                .zip(gs)
                .map(|(w, g)| self.wp_fill_open(w, g))
                .collect::<Option<Vec<_>>>()
                .map(Type::Tuple),
            _ => {
                let mut subs = self.env.substitutions.clone();
                let mut consts = self.env.const_substitutions.clone();
                (Self::wp_ret_is_fully_concrete(&got, &subs)
                    && super::inference::unify_types(want, &got, &mut subs, &mut consts))
                .then_some(got)
            }
        }
    }

    /// `ty` with each parameter it leaves open written `_`, as a message
    /// shows an undecided part.
    fn wp_open_shown(&self, ty: &Type) -> Type {
        let ty = self.resolved_now(ty);
        match ty {
            Type::TypeParam(_) if self.mentions_foreign_param(&ty) => Type::TypeParam("_".into()),
            Type::Named { name, args } => Type::Named {
                name,
                args: args.iter().map(|a| self.wp_open_shown(a)).collect(),
            },
            Type::Tuple(ts) => Type::Tuple(ts.iter().map(|t| self.wp_open_shown(t)).collect()),
            other => other,
        }
    }

    fn wp_ret_is_fully_concrete(
        ty: &Type,
        subs: &rustc_hash::FxHashMap<super::TypeVarId, Type>,
    ) -> bool {
        let t = resolve_type_var_top(ty, subs);
        match &t {
            Type::TypeVar(_) | Type::TypeParam(_) | Type::Error => false,
            Type::Named { args, .. } => {
                args.iter().all(|a| Self::wp_ret_is_fully_concrete(a, subs))
            }
            Type::Tuple(elems) => elems
                .iter()
                .all(|e| Self::wp_ret_is_fully_concrete(e, subs)),
            Type::Ref(inner) | Type::MutRef(inner) | Type::Weak(inner) => {
                Self::wp_ret_is_fully_concrete(inner, subs)
            }
            Type::Array { element, .. } | Type::Slice { element, .. } => {
                Self::wp_ret_is_fully_concrete(element, subs)
            }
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
                params
                    .iter()
                    .all(|p| Self::wp_ret_is_fully_concrete(p, subs))
                    && Self::wp_ret_is_fully_concrete(return_type, subs)
            }
            _ => true,
        }
    }

    /// B-2026-09-02-47 — report the first bound an associated call's enclosing
    /// `impl[T: Bound]` block declares that the call's inferred type argument
    /// does not satisfy.
    ///
    /// `Pair.twin(Holder { .. })` against `impl[T: Copy] Pair[T]` was accepted,
    /// so a body entitled to rely on `Copy` performed a double move of a
    /// heap-owning value — silently, and with the two backends disagreeing
    /// about the result (the interpreter copied, codegen moved). The identical
    /// bound on the associated fn's OWN generic params was already rejected,
    /// and so was the INSTANCE-method spelling; the hole was reachable only
    /// through the associated-call form.
    ///
    /// Argument types are read back from `expr_types` rather than re-inferred:
    /// `check_call_args_with_substitution_full` has just typed and recorded
    /// them, and inferring them a second time here would duplicate every
    /// diagnostic those arguments produce. An argument with no recorded type
    /// is treated as `Type::Error`, which the discharge skips — a call whose
    /// arguments did not type is not a call whose bounds are decidable.
    fn discharge_assoc_impl_bounds(
        &mut self,
        target: Option<&(String, String)>,
        args: &[CallArg],
        ret: &Type,
        span: &Span,
    ) {
        let Some((type_name, method)) = target else {
            return;
        };
        let arg_types: Vec<Type> = args
            .iter()
            .map(|a| {
                self.expr_types
                    .get(&SpanKey::from_span(&a.value.span))
                    .cloned()
                    .unwrap_or(Type::Error)
            })
            .collect();
        let found = self
            .env
            .assoc_call_unsatisfied_impl_bound(type_name, method, &arg_types, None);
        if found.is_none() {
            // The context may yet solve a parameter only the result names
            // (`let q: Pair[Foo] = Pair.default()`): checked again once it
            // has (B-2026-11-06-25).
            let node = self
                .current_call_node
                .filter(|(n, k)| *k == SpanKey::from_span(span) && !n.is_dummy())
                .map(|(n, _)| n);
            self.deferred_assoc_impl_bounds.push((
                type_name.clone(),
                method.clone(),
                arg_types,
                ret.clone(),
                node,
                *span,
            ));
            return;
        }
        self.report_assoc_impl_bound(found, span);
    }

    /// [`Self::discharge_assoc_impl_bounds`] for the calls whose result the
    /// context had not yet solved, once it has.
    pub(super) fn discharge_deferred_assoc_impl_bounds(&mut self) {
        for (type_name, method, arg_types, ret, node, span) in
            std::mem::take(&mut self.deferred_assoc_impl_bounds)
        {
            let mut ret = resolve_type_vars(
                &ret,
                &self.env.substitutions,
                &HashMap::new(),
                &self.env.const_substitutions,
                &HashMap::new(),
            );
            // What the context bound the call's parameters to.
            if let Some(frame) = node.and_then(|n| self.node_call_subs.get(&n)) {
                let subs: HashMap<String, SubstValue> = frame
                    .iter()
                    .map(|(n, t)| (n.clone(), SubstValue::Type(t.clone())))
                    .collect();
                ret = substitute_type_params(&ret, &subs);
            }
            let found = self.env.assoc_call_unsatisfied_impl_bound(
                &type_name,
                &method,
                &arg_types,
                Some(&ret),
            );
            self.report_assoc_impl_bound(found, &span);
        }
    }

    fn report_assoc_impl_bound(&mut self, found: Option<(String, TraitBound, Type)>, span: &Span) {
        let Some((param_name, bound, concrete)) = found else {
            return;
        };
        let Some(trait_name) = bound.path.last().cloned() else {
            return;
        };
        // Same renderer the fn-level and instance-method paths use, so the
        // three spellings of one unsatisfied bound report identically —
        // `#[diagnostic::on_unimplemented]` payload included.
        let message =
            self.render_unsatisfied_bound_message(&param_name, &trait_name, &concrete, &bound);
        self.type_error(message, *span, TypeErrorKind::TypeMismatch);
    }

    /// The MIR pipeline has the spec's `channel(cap)`
    /// (docs/library/concurrency.md § Channels; B-2026-10-15-11), so the
    /// call `Channel.bounded(cap)` / `Channel.new()` spanning `span` is
    /// deprecated. `Channel.bounded(n)` is `channel(n)`, which `karac fix`
    /// writes; `Channel.new()` is unbounded, which the spec defers, so a
    /// capacity has to be chosen by hand and there is no fix.
    pub(super) fn warn_channel_constructor(&mut self, args: &[CallArg], span: &Span) {
        if !(self.cli_lint_overrides.strict_core || self.library_methods_from_source) {
            return;
        }
        let (message, fix_it) = match args {
            [cap] => (
                "use of deprecated item `Channel.bounded`: a channel is made with `channel(cap)`",
                // `Channel.bounded(` up to the argument, however spaced.
                Some(FixIt {
                    span: Span {
                        length: cap.value.span.offset.saturating_sub(span.offset),
                        ..*span
                    },
                    replacement: "channel(".to_string(),
                }),
            ),
            _ => (
                "use of deprecated item `Channel.new`: unbounded channels are deferred; make a \
                 bounded one with `channel(cap)`, choosing how many values may wait",
                None,
            ),
        };
        self.type_lint_warning_with_fix(
            format!("{message} — suppress with `#[allow(deprecated)]` on the enclosing item"),
            *span,
            TypeErrorKind::Deprecated,
            "deprecated",
            fix_it,
        );
    }

    /// The fields of struct `name` when `Name(a, b)`, `let Name(a, b) = ..`
    /// and `x.0` may be read as Rust's tuple-struct spellings of it, which
    /// `karac fix` rewrites to its fields: a program struct, or the
    /// library's `Reverse`, whose literal is its only constructor
    /// (docs/library/core-types.md § Reverse, B-2026-11-10-41).
    pub(super) fn tuple_spelled_struct(&self, name: &str) -> Option<Vec<String>> {
        let info = self.env.structs.get(name)?;
        if info.defining_stdlib_origin && name != "Reverse" {
            return None;
        }
        Some(info.fields.iter().map(|f| f.0.clone()).collect())
    }

    /// `Name(a, b)` naming a program struct of two fields is Rust's tuple
    /// struct construction: keep the struct literal that builds it, in its
    /// fields' order, for the "a type, not a function" refusal the callee
    /// draws to carry as its fix.
    fn note_struct_called(&mut self, callee: &Expr, args: &[CallArg], span: &Span) {
        let ExprKind::Identifier(name) = &callee.kind else {
            return;
        };
        // Marks the name as called, with no rewrite unless one is found
        // below: a callee is never a constructor passed as a function.
        if self.env.structs.contains_key(name) {
            self.struct_call_literals
                .insert(SpanKey::from_span(&callee.span), Vec::new());
        }
        if self.local_scope.lookup(name).is_some()
            || self.env.functions.contains_key(name)
            || self.env.distinct_bases.contains_key(name)
            || self.user_enum_owning_variant(name).is_some()
            || args.iter().any(|a| a.label.is_some() || a.mut_marker)
        {
            return;
        }
        let Some(names) = self.tuple_spelled_struct(name) else {
            return;
        };
        if names.len() != args.len() {
            return;
        }
        let call_end = span.offset + span.length;
        let mut from = callee.span.offset + callee.span.length;
        let mut edits = Vec::new();
        for (i, (arg, field)) in args.iter().zip(&names).enumerate() {
            let lead = if i == 0 { " { " } else { ", " };
            edits.push(crate::resolver::TextEdit {
                offset: from,
                length: arg.value.span.offset.saturating_sub(from),
                replacement: format!("{lead}{field}: "),
            });
            from = arg.value.span.offset + arg.value.span.length;
        }
        edits.push(crate::resolver::TextEdit {
            offset: from,
            length: call_end.saturating_sub(from),
            replacement: if args.is_empty() { " {}" } else { " }" }.to_string(),
        });
        self.struct_call_literals
            .insert(SpanKey::from_span(&callee.span), edits);
    }

    pub(super) fn infer_call(&mut self, callee: &Expr, args: &[CallArg], span: &Span) -> Type {
        // A call's own bound reads its arguments' ends from here, as a
        // method call's does: `String.from_iter(v.iter())` takes its
        // `.cloned()` after `v.iter()` (kata 1117). No receiver.
        let ends = (
            None,
            args.iter()
                .map(|a| super::expr_ops::appended_cast_end_offset(&a.value))
                .collect(),
        );
        self.method_call_ends.push(ends);
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2
                && segments[0] == "Duration"
                && matches!(segments[1].as_str(), "ns" | "us" | "ms" | "secs")
                && self.local_scope.lookup("Duration").is_none()
            {
                self.duration_unit_args
                    .extend(args.iter().map(|a| SpanKey::from_span(&a.value.span)));
            }
        }
        let before = self.errors.len();
        let ty = self.infer_call_inner(callee, args, span);
        // A free `ref_eq` of values that are not handles has E0232 and its
        // `==` fix already, which is what the program meant.
        let not_handles = self.errors[before..]
            .iter()
            .any(|e| e.message.contains("`ref_eq` compares reference identity"));
        if !not_handles {
            self.refuse_user_intrinsic(callee, args, span);
        }
        self.method_call_ends.pop();
        self.refuse_borrowed_successors_seed(callee, args);
        ty
    }

    /// design.md § Intrinsics: the intrinsics are the standard library's
    /// own (`std.intrinsics`), and user code reaches them only through the
    /// safe APIs built on them. The prelude declares these as free
    /// functions for the library's sake, so a program's call of one is
    /// refused here (B-2026-11-25-67). A program's own `fn` of the name, or
    /// a local, is not the intrinsic and is left alone.
    fn refuse_user_intrinsic(&mut self, callee: &Expr, args: &[CallArg], span: &Span) {
        let ExprKind::Identifier(name) = &callee.kind else {
            return;
        };
        let hint = match name.as_str() {
            "fence" | "compiler_fence" => {
                "; every `Atomic` operation is sequentially consistent, which orders it with \
                 every other (library/concurrency.md § Atomics), and fences come with the \
                 weaker orderings (docs/deferred.md § Atomic Operations and Memory Ordering)"
            }
            "volatile_read" | "volatile_write" => {
                "; a raw pointer's own `p.read_volatile()` and `p.write_volatile(v)` check, \
                 but 0.8 does not yet emit them as volatile accesses: volatile memory access \
                 is deferred (docs/deferred.md § Volatile Memory Access (MMIO))"
            }
            "ref_eq" => {
                "; compare two handles' identity with the method every `shared`, `sync` and \
                 `frozen` handle has: `a.ref_eq(b)` (design.md § Shared types)"
            }
            "forget" => {
                "; skipping a value's drop is deferred with the exported C ABI it serves \
                 (docs/deferred.md § FFI unions and exported C ABI)"
            }
            _ => return,
        };
        if self.current_fn_stdlib_origin
            || span.offset >= self.program.library_start.unwrap_or(usize::MAX)
            || self.local_scope.lookup(name).is_some()
            || !self.env.functions.contains_key(name.as_str())
            || self.program.items.iter().any(|item| {
                matches!(item, crate::ast::Item::Function(f) if f.name == *name && !f.stdlib_origin)
            })
        {
            return;
        }
        let _ = args;
        self.type_error(
            format!(
                "error[E_INTRINSIC_STDLIB_ONLY]: `{name}` is a standard-library intrinsic \
                 (`std.intrinsics`), which only the standard library may call (design.md § \
                 Intrinsics){hint}"
            ),
            *span,
            TypeErrorKind::PrivateMethodAccess,
        );
    }

    /// B-2026-11-15-34: `successors(Some(x), |lap| Some(lap * 2))` with `x` a
    /// `ref i64` (a `for x in v.iter()` element) fixes the item type to
    /// `ref i64`, so the closure must return a borrow that outlives it, and a
    /// fresh `lap * 2` is not one: the MIR borrow check refused it as E0509
    /// on the closure, naming neither the seed nor the item type. The seed is
    /// where the fix goes, `Some(*x)`, which starts from the value.
    fn refuse_borrowed_successors_seed(&mut self, callee: &Expr, args: &[CallArg]) {
        let ExprKind::Identifier(name) = &callee.kind else {
            return;
        };
        if name != "successors" || args.len() != 2 || self.local_scope.lookup(name).is_some() {
            return;
        }
        let ExprKind::Call {
            callee: some,
            args: seed,
        } = &args[0].value.kind
        else {
            return;
        };
        if !matches!(&some.kind, ExprKind::Identifier(s) if s == "Some") || seed.len() != 1 {
            return;
        }
        let ExprKind::Closure { body, .. } = &args[1].value.kind else {
            return;
        };
        let typed = |tc: &Self, e: &Expr| {
            tc.expr_types
                .get(&SpanKey::from_span(&e.span))
                .map(|t| tc.resolved_now(t))
        };
        let Some(Type::Ref(item)) = typed(self, &seed[0].value) else {
            return;
        };
        if !matches!(
            *item,
            Type::Int(_) | Type::UInt(_) | Type::Float(_) | Type::Bool | Type::Char
        ) {
            return;
        }
        // The closure's result, `Some(e)` (or a block, `if` or `match` whose
        // branches end in one), some payload a new value rather than a
        // borrow. Kata 2535 wrote `if r >= 10 { Some(r / 10) } else { None }`.
        let mut payloads: Vec<&Expr> = Vec::new();
        collect_some_payloads(body, &mut payloads);
        if !payloads.iter().any(|p| {
            !matches!(
                typed(self, p),
                None | Some(Type::Ref(_) | Type::MutRef(_) | Type::TypeVar(_))
            )
        }) {
            return;
        }
        let shown = type_display(&item);
        let seed_span = seed[0].value.span;
        let value = match &seed[0].value.kind {
            ExprKind::Identifier(n) => format!("Some(*{n})"),
            _ => "Some(*<seed>)".to_string(),
        };
        self.type_error_with_fix_it(
            format!(
                "the seed makes `successors`'s item a `ref {shown}`, so the closure must return \
                 an `Option[ref {shown}]` that outlives it, but it returns a new \
                 `Option[{shown}]`; start from the value: `{value}`"
            ),
            seed_span,
            TypeErrorKind::TypeMismatch,
            FixIt {
                span: Span {
                    length: 0,
                    ..seed_span
                },
                replacement: "*".to_string(),
            },
        );
    }

    pub(super) fn infer_call_inner(
        &mut self,
        callee: &Expr,
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        // `old(e)` in an `ensures` clause is `e` as it was at entry, of
        // `e`'s type: `old(b) - amount` is an `i64` (B-2026-10-31-30).
        if let (true, ExprKind::Identifier(n), [a]) = (self.in_ensures, &callee.kind, args) {
            if n == "old" && a.label.is_none() {
                return self.infer_expr(&a.value);
            }
        }
        if self.cli_lint_overrides.strict_core {
            self.reject_call_site_type_args(callee);
        }
        self.note_struct_called(callee, args, span);
        // `TaskGroup.new(limit: n)` (docs/library/concurrency.md §
        // TaskGroup; B-2026-10-15-11): the baked `new()` takes nothing, so
        // the label is typed here, and the natives take the limit as their
        // argument.
        // `TaskGroup.isolating(limit: n)` (§11.12) the same way.
        if let (ExprKind::Path { segments, .. }, [limit]) = (&callee.kind, args) {
            if segments.len() == 2
                && segments[0] == "TaskGroup"
                && matches!(segments[1].as_str(), "new" | "isolating")
                && limit.label.as_deref() == Some("limit")
                && (self.cli_lint_overrides.strict_core || self.library_methods_from_source)
                && self.env.impls.iter().any(|imp| {
                    imp.target_type == "TaskGroup"
                        && imp.trait_name.is_none()
                        && imp
                            .methods
                            .get(segments[1].as_str())
                            .is_some_and(|sig| sig.params.is_empty())
                })
            {
                self.check_expr(&limit.value, &Type::Int(IntSize::I64));
                let made = if segments[1] == "new" {
                    "TaskGroup"
                } else {
                    "IsolatingGroup"
                };
                let ty = Type::Named {
                    name: made.to_string(),
                    args: Vec::new(),
                };
                self.record_expr_type(span, &ty);
                return ty;
            }
        }
        // `channel(0)` is a compile error (docs/library/concurrency.md §
        // Channels): a literal capacity below 1 is rejected here, and any
        // other is checked when the channel is made. A program with its own
        // `channel` has the library's renamed (`channel__lib`).
        if let (ExprKind::Identifier(name), [cap]) = (&callee.kind, args) {
            if name == "channel"
                && (self.cli_lint_overrides.strict_core || self.library_methods_from_source)
                && !self.env.functions.contains_key("channel__lib")
                && self
                    .env
                    .functions
                    .get("channel")
                    .is_none_or(is_library_channel)
            {
                if let Some(n) = literal_int(&cap.value).filter(|n| *n < 1) {
                    self.type_error(
                        format!("a channel holds at least 1 value, so `channel({n})` is not one"),
                        cap.value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
                // The element type comes from how the ends are used, as
                // `Channel.new()`'s does: one fresh variable links the two
                // ends, so a later `send` or `recv` pins it.
                let cap_ty = self.infer_expr(&cap.value);
                self.check_i64_arg(&cap.value, &cap_ty);
                let elem = self.env.fresh_type_var();
                let end = |name: &str| Type::Named {
                    name: name.to_string(),
                    args: vec![elem.clone()],
                };
                let ty = Type::Tuple(vec![end("Sender"), end("Receiver")]);
                // Typed HIR reads the element as the call's type argument.
                if let Some((node, key)) = self.current_call_node {
                    if key == SpanKey::from_span(span) && !node.is_dummy() {
                        self.node_call_subs
                            .entry(node)
                            .or_default()
                            .insert("T".to_string(), elem.clone());
                    }
                }
                self.record_expr_type(span, &ty);
                return ty;
            }
        }
        // Comptime `Type` reflection in the path-call form. `MyType.name()`,
        // `MyType.fields()`, … parse as `Call(Path([Type, method]))` (the
        // value-receiver form `t.name()` is handled in `infer_method_call`).
        // Reserved only at comptime, and only when the head segment is a known
        // type — outside comptime, an identically-named user associated fn
        // still resolves below. Spec: deferred.md § Comptime — Reflection API.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2
                && self.comptime_depth > 0
                && Self::is_reflection_method(&segments[1])
                && self.is_type_name(&segments[0])
            {
                let ty = self.infer_type_reflection_method(&segments[1], args, span);
                self.record_expr_type(span, &ty);
                return ty;
            }
        }

        // `Trait.method(x, ..)` / `Type.method(x, ..)` of a method that takes
        // `self`: the receiver form `x.method(..)` (B-2026-10-28-17, -20).
        if let ExprKind::Path {
            segments,
            generic_args: None,
        } = &callee.kind
        {
            if let [name, method] = segments.as_slice() {
                let close = Span {
                    offset: (span.offset + span.length).saturating_sub(1),
                    length: 1,
                    ..*span
                };
                if let Some(ty) = self.try_ufcs_method(name, method, args, span, &close) {
                    self.record_expr_type(span, &ty);
                    return ty;
                }
                // Rust's `Default::default()`: `Default` is implemented per
                // type, and its `default` is called on the type (design.md §
                // `Default`). It was typed as an error with no diagnostic,
                // and MIR refused the program as "a type that failed to check
                // is not lowered yet" (B-2026-11-09-32). `check_expr` adds
                // the fix where the expected type names the type.
                if name == "Default"
                    && method == "default"
                    && args.is_empty()
                    && self.local_scope.lookup("Default").is_none()
                    && !self.env.traits.contains_key("Default")
                    && !self.env.structs.contains_key("Default")
                    && !self.env.enums.contains_key("Default")
                {
                    self.type_error(
                        DEFAULT_NAMES_NO_TYPE.to_string(),
                        *span,
                        TypeErrorKind::NoMethodFound,
                    );
                    self.record_expr_type(span, &Type::Error);
                    return Type::Error;
                }
                // The same for any trait's associated function: `Make.name()`
                // says which trait, not which type's impl, so it is called
                // on the type, `P.name()` (design.md §9 Associated
                // functions). It too was typed as an error with no
                // diagnostic, and `karac check` printed MIR's "a type that
                // failed to check is not lowered yet".
                if self.local_scope.lookup(name).is_none()
                    && !self.type_param_in_scope(name)
                    && self.env.traits.contains_key(name.as_str())
                    && !self.env.structs.contains_key(name.as_str())
                    && !self.env.enums.contains_key(name.as_str())
                    && self.trait_method_takes_self(name, method) == Some(false)
                {
                    // `let p: P = Make.name()`: a `Self` the expected type
                    // fixes picks that type's impl of the trait, even beside
                    // an inherent `P.name()` (review-thread ruling
                    // 2026-11-16).
                    if let Some(ty) = self.trait_call_by_expected(name, method, callee, args, span)
                    {
                        return ty;
                    }
                    if let Some(fixed) = self.expected_self(name, method, span) {
                        self.type_error(
                            format!(
                                "`{name}.{method}()` takes `Self` from the expected type, \
                                 `{}`, which does not implement `{name}` (design.md §9 \
                                 Associated functions)",
                                type_display(&fixed)
                            ),
                            *span,
                            TypeErrorKind::TraitBoundNotSatisfied,
                        );
                        self.record_expr_type(span, &Type::Error);
                        return Type::Error;
                    }
                    let implementors = self.impl_candidates_for_trait(name);
                    let example = implementors.first().map_or("T", String::as_str);
                    let annotate = if self.trait_fn_returns_self(name, method) {
                        format!(
                            ", or annotate the binding with the type, `let x: {example} = \
                             {name}.{method}(..)`"
                        )
                    } else {
                        String::new()
                    };
                    self.type_error(
                        format!(
                            "`{name}.{method}()` names no type: `{name}` is implemented per \
                             type, and its associated function `{method}` is called on the \
                             type whose impl runs, `{example}.{method}(..)`{annotate} \
                             (design.md §9 Associated functions)"
                        ),
                        *span,
                        TypeErrorKind::NoMethodFound,
                    );
                    self.record_expr_type(span, &Type::Error);
                    return Type::Error;
                }
                // A type parameter in scope (`[C: FromIterator[T]]`, the
                // library's `C.from_iter(..)`) names the type even where the
                // program declares a trait of that name (B-2026-11-27-20).
                // `Ord.max(a, b)`: a trait named with a method neither it nor
                // a supertrait declares. It was typed as an error with no
                // diagnostic, and `karac check` printed MIR's "a type that
                // failed to check is not lowered yet" (B-2026-11-26-4).
                if self.local_scope.lookup(name).is_none()
                    && !self.type_param_in_scope(name)
                    && self.env.traits.contains_key(name.as_str())
                    && !self.env.structs.contains_key(name.as_str())
                    && !self.env.enums.contains_key(name.as_str())
                    && !self.trait_family_declares(name, method)
                {
                    let free = if matches!(method.as_str(), "max" | "min" | "clamp")
                        && matches!(name.as_str(), "Ord" | "PartialOrd")
                    {
                        format!(
                            "; the free `{method}(..)` takes any `PartialOrd` values \
                             (library/core-types.md § min, max and clamp)"
                        )
                    } else {
                        String::new()
                    };
                    self.type_error(
                        format!(
                            "trait `{name}` has no method `{method}`, and none of its \
                             supertraits declares one{free}"
                        ),
                        *span,
                        TypeErrorKind::NoMethodFound,
                    );
                    self.record_expr_type(span, &Type::Error);
                    return Type::Error;
                }
            }
        }

        // Comptime stdlib surface (substrate 3): the `compiler` and `ast`
        // modules. `ast.expr(s)` is the quasi-quote AST builder (a string →
        // `Expr` node, spliced at the comptime site); `compiler.error(msg)` is
        // the compile-time validation diagnostic. Both are comptime-only —
        // using them at runtime is `E_COMPTIME_MODULE_AT_RUNTIME`. Spec:
        // deferred.md § Comptime — AST builder API / Comptime stdlib surface.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2 {
                if let Some(ret) =
                    self.comptime_module_call_type(&segments[0], &segments[1], args, span)
                {
                    self.record_expr_type(span, &ret);
                    return ret;
                }
            }
        }

        // B-2026-08-27-1 — a DIRECT `T.from(x)` / `T.try_from(x)` where `T` has
        // MORE THAN ONE impl of that conversion trait.
        //
        // `resolve_path_type` picks the FIRST impl whose target matches and that
        // declares the member, with no argument context at all — its own comment
        // says as much. With two impls that made the second unreachable:
        // `AppError.from(db_err)` was rejected as "expected 'ParseError', found
        // 'DbError'", naming a type the author never wrote, while
        // `AppError.from(parse_err)` typechecked.
        //
        // The METHOD-call spelling already resolves this correctly by argument
        // type (`try_identifier_receiver_method`'s `from` arm, which exists for
        // exactly this reason). A CAPITALIZED receiver parses as a two-segment
        // PATH call and never reaches that arm, so the two spellings of one call
        // disagreed. This gives the path spelling the same argument-directed
        // lookup — and records which impl won, since the group's members no
        // longer share a name.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2 && args.len() == 1 {
                if let Some(ty) =
                    self.infer_multi_impl_conversion_call(&segments[0], &segments[1], args, span)
                {
                    self.record_expr_type(span, &ty);
                    return ty;
                }
            }
        }
        // The same for an associated function of any other trait the type
        // implements more than once (`impl Make[i64] for Out` and `impl
        // Make[String] for Out`): the impl whose parameters the arguments
        // fit (B-2026-11-04-54).
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2 && !args.is_empty() {
                if let Some(ty) =
                    self.infer_multi_impl_assoc_call(&segments[0], &segments[1], args, span)
                {
                    self.record_expr_type(span, &ty);
                    return ty;
                }
            }
        }

        // `P.make()` where two traits `P` implements each declare `make` and
        // `P` has no inherent `make`: ambiguous, as the method call `p.tag()`
        // is (design.md § Associated functions: "The ambiguity rules are the
        // same"). It used to take the first impl silently (B-2026-11-17-77).
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2 {
                if let Some(ty) =
                    self.ambiguous_concrete_assoc_call(&segments[0], &segments[1], args, span)
                {
                    self.record_expr_type(span, &ty);
                    return ty;
                }
            }
        }

        // Fallible-allocation constructor companions (phase-8-stdlib-floor
        // item 2). `Type.try_with_capacity(n)` / `Vec.try_from_slice(src)` type
        // identically to their panicking `Type.<base>(...)` constructor but
        // return `Result[<constructor-ret>, AllocError]`. Recurse into the base
        // constructor (rewriting the path's method segment) to reuse its
        // argument validation + return-type synthesis, then wrap. Gated on the
        // recognized `(collection, base)` pairs so an unknown `X.try_<base>`
        // still reports against its own name via the normal rejection path.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2 {
                if let Some(base) = crate::fallible_alloc::static_companion_base(&segments[1]) {
                    let coll = segments[0].as_str();
                    let recognized = match base {
                        "with_capacity" => matches!(coll, "Vec" | "VecDeque" | "String"),
                        "from_slice" => coll == "Vec",
                        "from_iter" => coll == "Vec",
                        _ => false,
                    };
                    if recognized {
                        // B-2026-08-26-40 — check arity HERE, before the
                        // rewrite below recurses with the BASE name. The
                        // companion resolves through its base and shares its
                        // arity, but the recursion also replaces the name, so a
                        // diagnostic raised inside it would report a spelling
                        // absent from the user's source: `Vec.try_with_capacity()`
                        // used to report "no associated function 'with_capacity'".
                        if let Some(expected) =
                            builtin_assoc_fn_arity_mismatch(coll, &segments[1], args.len())
                        {
                            let want = expected
                                .iter()
                                .map(|n| n.to_string())
                                .collect::<Vec<_>>()
                                .join(" or ");
                            self.type_error(
                                format!(
                                    "associated function '{}.{}' expects {} argument(s), found {}",
                                    coll,
                                    segments[1],
                                    want,
                                    args.len()
                                ),
                                *span,
                                TypeErrorKind::WrongNumberOfArgs,
                            );
                            return Type::Error;
                        }
                        let mut base_callee = callee.clone();
                        if let ExprKind::Path { segments, .. } = &mut base_callee.kind {
                            segments[1] = base.to_string();
                        }
                        let base_ret = self.infer_call(&base_callee, args, span);
                        if base_ret == Type::Error {
                            return Type::Error;
                        }
                        let ty = self.result_alloc_error_type(base_ret);
                        self.record_expr_type(span, &ty);
                        return ty;
                    }
                }
            }
        }

        // Phase 6 line 170 slice 3a — cross-task-safe boundary check at
        // `spawn(closure)` call sites. Fires before any other dispatch so
        // the outer-scope snapshot taken inside
        // `check_cross_task_safe_captures` doesn't include the closure
        // params (those get pushed onto the local scope only when the
        // closure body's typecheck runs, deeper in this function). When
        // the callee isn't bare `spawn` or the arg isn't a closure
        // literal, the call is a no-op — regular dispatch follows
        // unchanged.
        // B-2026-08-26-15 — `LazyLock.new(|| …)` may only capture module-level
        // compile-time bindings. Hooked HERE, beside the `spawn` check and for
        // the same ordering reason: the snapshot must be taken before the
        // closure body's typecheck pushes its params onto the local scope.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2
                && segments[0] == "LazyLock"
                && segments[1] == "new"
                && args.len() == 1
            {
                self.check_lazylock_init_captures(&args[0].value, span);
            }
        }

        if let ExprKind::Identifier(name) = &callee.kind {
            if name == "spawn" && args.len() == 1 && self.local_scope.lookup("spawn").is_none() {
                self.check_cross_task_safe_captures(&args[0].value, span, "spawn");
            }
            // `ref_eq` reference-identity intrinsic (design.md § Equality
            // Semantics): only meaningful for `shared` types. Intercept here to
            // require `shared` args and yield `bool`, rather than resolving the
            // `#[compiler_builtin]` stub's generic `[T](ref T, ref T)` signature
            // (which would accept any type and then miscompile a non-shared arg).
            if name == "ref_eq"
                && self.local_scope.lookup("ref_eq").is_none()
                && !self.program_defines_fn("ref_eq", span)
            {
                return self.infer_ref_eq_intrinsic(args, span);
            }
        }

        // Phase 6 line 170 slice 3c — cross-task-safe boundary check at
        // `with_provider[R](provider, closure)` call sites. The surface
        // parses as `Call(Index(Ident|Path("with_provider"), R), [provider,
        // closure])` (mirrors the interpreter's `match_with_provider`). The
        // provider value is shared with the closure body, which may run
        // across spawned tasks, so a provider whose concrete type reaches a
        // not-cross-task-safe leaf is rejected at the call site (design.md
        // line 7213). Unlike a `par {}` branch there is no sole-ownership
        // carve-out — the full unsafe set is rejected, shared struct/enum
        // included. Regular call dispatch follows unchanged. (The
        // `providers { R => p } in { body }` block form is checked at the
        // `ExprKind::Providers` arm in `exprs.rs`.)
        // Under the strict commands the provider must be cross-task-safe only
        // when the scope can share it with a branch or a task (core §14.9,
        // B-2026-10-20-8; `provider_share.rs`).
        if let ExprKind::Index { object, index } = &callee.kind {
            let is_with_provider = match &object.kind {
                ExprKind::Identifier(n) => n == "with_provider",
                ExprKind::Path { segments, .. } => segments.as_slice() == ["with_provider"],
                _ => false,
            };
            let resource = if is_with_provider && args.len() == 2 {
                match &index.kind {
                    ExprKind::Identifier(n) => Some(n.clone()),
                    ExprKind::Path { segments, .. } => segments.last().cloned(),
                    _ => None,
                }
            } else {
                None
            };
            if let Some(resource) = resource {
                let provider_expr = &args[0].value;
                let provider_ty = self.infer_expr(provider_expr);
                if let Err(path) =
                    is_cross_task_safe_with(&provider_ty, &self.env.structs, &self.env.enums)
                {
                    if self.provider_may_be_shared(Some(&args[1].value), None) {
                        let descr = format!("provider for resource `{resource}`");
                        self.emit_cross_task_unsafe_value(
                            &descr,
                            &provider_ty,
                            &path,
                            &provider_expr.span,
                        );
                    }
                }
                if self.provider_may_be_shared(Some(&args[1].value), None) {
                    let descr = format!("provider for resource `{resource}`");
                    self.check_cross_task_params(&provider_ty, &descr, &provider_expr.span);
                }
                self.check_provider_satisfies_declared_bound(
                    &resource,
                    &provider_ty,
                    &provider_expr.span,
                );
                // B-2026-07-31-20 — type the with_provider call itself.
                // `with_provider` has no ordinary env signature the generic
                // dispatch can resolve (it is a recognized form), so the
                // call used to silently type as `Error` — tolerated
                // downstream, which meant a wp-result binding carried no
                // real type: codegen had nothing to register, and even
                // annotation mismatches (`let x: i64 = wp(..., || f"s")`)
                // slid through. Per design.md § with_provider signature
                // (`f: Fn() -> T with R, E` and the call returns `T`),
                // infer the closure argument (its own inference already
                // handles closure-scoped returns, B-2026-07-31-18) and
                // take its return type as the call's type. A non-closure
                // second argument falls through to the old dispatch path.
                let clo_ty = self.infer_expr(&args[1].value);
                if let Type::Function { return_type, .. } | Type::OnceFunction { return_type, .. } =
                    &clo_ty
                {
                    // A number the closure gives, or one a binding it
                    // returns left open (`let x = Some(7); .. || x`), takes
                    // its default here: the call's type is committed now,
                    // and an open one typed the call `Error`
                    // (B-2026-11-11-86).
                    let ret = resolve_type_var_top(return_type, &self.env.substitutions);
                    let mut ret = self.settle_literals(&ret);
                    // A call checked against a type (a function's tail, an
                    // annotated `let`) takes the open side of `Ok(v)` from it
                    // (B-2026-11-23-20).
                    if !Self::wp_ret_is_fully_concrete(&ret, &self.env.substitutions) {
                        if let Some((at, want)) = self.pending_wp_expected.clone() {
                            if at == crate::resolver::SpanKey::from_span(span) {
                                let filled = self.wp_fill_open(&want, &ret);
                                if filled.is_none() {
                                    // The closure decides a part the
                                    // slot disagrees with (`|| Ok("s")`
                                    // where `Result[i64, String]` is
                                    // wanted); said here, where MIR would
                                    // only meet an untyped call.
                                    let mut tail: &Expr = &args[1].value;
                                    if let ExprKind::Closure { body, .. } = &tail.kind {
                                        tail = body;
                                    }
                                    while let ExprKind::Block(b) = &tail.kind {
                                        match b.final_expr.as_deref() {
                                            Some(e) => tail = e,
                                            None => break,
                                        }
                                    }
                                    let shown = self.wp_open_shown(&ret);
                                    self.type_error(
                                        format!(
                                            "expected '{}', found '{}': the closure \
                                             `with_provider` runs gives this, and the call \
                                             gives what its closure gives",
                                            type_display(&want),
                                            type_display(&shown),
                                        ),
                                        tail.span,
                                        TypeErrorKind::TypeMismatch,
                                    );
                                }
                                if let Some(filled) = filled {
                                    let mut subs = self.env.substitutions.clone();
                                    let mut consts = self.env.const_substitutions.clone();
                                    if super::inference::unify_types(
                                        &filled,
                                        &ret,
                                        &mut subs,
                                        &mut consts,
                                    ) {
                                        self.env.substitutions = subs;
                                        self.env.const_substitutions = consts;
                                    }
                                    ret = filled;
                                    // The closure and its tail are typed
                                    // with it too: MIR reads both.
                                    let closure = &args[1].value;
                                    let typed_closure = match &clo_ty {
                                        Type::Function {
                                            params, cross_task, ..
                                        } => Some(Type::Function {
                                            params: params.clone(),
                                            return_type: Box::new(ret.clone()),
                                            cross_task: *cross_task,
                                        }),
                                        Type::OnceFunction {
                                            params, cross_task, ..
                                        } => Some(Type::OnceFunction {
                                            params: params.clone(),
                                            return_type: Box::new(ret.clone()),
                                            cross_task: *cross_task,
                                        }),
                                        _ => None,
                                    };
                                    if let Some(t) = typed_closure {
                                        self.record_expr_type(&closure.span, &t);
                                        self.record_node_type(closure.id, &t);
                                    }
                                    if let ExprKind::Closure { body, .. } = &closure.kind {
                                        let mut tail: &Expr = body;
                                        while let ExprKind::Block(b) = &tail.kind {
                                            match b.final_expr.as_deref() {
                                                Some(e) => tail = e,
                                                None => break,
                                            }
                                        }
                                        self.record_expr_type(&tail.span, &ret);
                                        self.record_node_type(tail.id, &ret);
                                    }
                                }
                            }
                        }
                    }
                    // Only commit to the closure's return type when it is
                    // fully concrete. A bare `Ok(v)` tail leaves the Err
                    // side an unbound param (`Result[i64, E]`); committing
                    // that would break the established `wp(...)?`
                    // propagation shapes, so those fall through to the old
                    // tolerant dispatch (which types the call `Error`)
                    // until wp grows real bidirectional inference.
                    if Self::wp_ret_is_fully_concrete(&ret, &self.env.substitutions) {
                        // Record the wp call's result type for codegen at
                        // EVERY wp call site (B-2026-07-31-19/-20): the Let
                        // arm reads it as an implicit binding annotation,
                        // and the closure-scoped `?` retargeting derives
                        // the closure's Result LLVM shape from it.
                        self.wp_result_types.insert(
                            crate::resolver::SpanKey::from_span(span),
                            Self::type_to_type_expr(&ret),
                        );
                        self.record_expr_type(span, &ret);
                        return ret;
                    }
                }
            }
        }

        // Combined distinct-type constructor: `ValidPort(value)` where
        // `distinct type ValidPort = u16 where pred`. The argument is checked
        // against the base, the predicate is enforced at compile time for a
        // const-evaluable argument (compile error on failure; no runtime
        // check on success) and otherwise at runtime, and the result is the
        // nominal distinct type. design.md § Distinct Types — "Construction
        // semantics for `distinct type T = Base where predicate`". The plain
        // (predicate-free) distinct constructor stays on the normal
        // `Function([base], Named{T})` dispatch from `resolve_identifier_type`.
        if let ExprKind::Identifier(name) = &callee.kind {
            if args.len() == 1
                && self.local_scope.lookup(name).is_none()
                && self.env.refinement_predicates.contains_key(name)
                && self.env.distinct_bases.contains_key(name)
            {
                let base = self.env.distinct_bases.get(name).cloned().unwrap();
                self.check_expr(&args[0].value, &base);
                self.check_distinct_constructor_predicate(name, &base, &args[0].value);
                let ty = Type::Named {
                    name: name.clone(),
                    args: Vec::new(),
                };
                self.record_expr_type(span, &ty);
                return ty;
            }
        }

        // PLAIN refinement called as a constructor: `ValidPort(80)` where
        // `type ValidPort = u16 where pred`. There is no such form. design.md
        // § Refinement Types offers exactly three constructions —
        // `T.try_from(v)`, `v as T`, and the const-eval elision at a binding
        // site — while the `T(value)` constructor belongs to `distinct type`
        // (§ Distinct Types, "Wrap: `UserId(42)` — constructor syntax"), which
        // is the arm directly above. The two declarations differ by ONE
        // keyword, so reaching for the wrong constructor is an easy mistake.
        //
        // B-2026-08-17-32: without this rejection the name fell through to
        // `resolve_identifier_type`'s silent `Type::Error` fallback, so the
        // invalid program passed `karac check` clean and then DISAGREED across
        // backends — `--interp` died with "resolved but has no binding at run
        // time. This is a compiler bug", while `karac run` (JIT) printed a
        // plausible `0`. The interpreter's own message named the fix site
        // ("the resolver should have rejected or bound it") and it was right:
        // this is a missing rejection, not a lowering gap. It is rejected here
        // rather than in `type_name_in_value_position_message` because that
        // helper is consulted only from `infer_expr`'s bare-identifier arm,
        // which a CALLEE never reaches.
        //
        // The `functions` guard is DEFENSIVE, not load-bearing: a user `fn`
        // can never share the alias's name today, because fn names must be
        // Value-class (`fn Tag` is a parse error, "fn names must be
        // Value-class (snake_case)") while a refinement type is Type-class.
        // It is kept so the arm stays correct if some future route ever
        // registers a Type-class name in `env.functions`; the local-scope
        // check above is the one that does real work, shadowing included.
        if let ExprKind::Identifier(name) = &callee.kind {
            if self.local_scope.lookup(name).is_none()
                && !self.env.functions.contains_key(name)
                && self.env.refinement_predicates.contains_key(name)
                && !self.env.distinct_bases.contains_key(name)
            {
                let base = self
                    .env
                    .type_aliases
                    .get(name)
                    .map(|t| match t {
                        Type::Refinement { base, .. } => type_display(base),
                        other => type_display(other),
                    })
                    .unwrap_or_else(|| "Base".to_string());
                let arg = args
                    .first()
                    .map(|a| crate::formatter::render_expr(&a.value))
                    .unwrap_or_else(|| "value".to_string());
                self.type_error(
                    format!(
                        "'{name}' is a refinement type, not a constructor — \
                         `type {name} = {base} where …` has no `{name}(…)` form. \
                         Construct one with `{name}.try_from({arg})` (checked, \
                         returns a Result), `{arg} as {name}` (asserted), or let a \
                         const-evaluable value elide the check at a binding site \
                         (`let x: {name} = {arg}`). The `{name}({arg})` constructor \
                         syntax belongs to `distinct type {name} = {base}`, which is \
                         one keyword away."
                    ),
                    *span,
                    TypeErrorKind::NotCallable,
                );
                for a in args {
                    self.infer_expr(&a.value);
                }
                return Type::Error;
            }
        }

        // Uppercase-receiver method-dispatch rewrite. The parser at
        // `src/parser/exprs.rs` 1298–1326 greedily wraps `X.method(args)`
        // in `Call(Path([X, method]))` whenever `X` starts uppercase —
        // the parser can't tell at parse time whether `X` is a Type-class
        // root (where the Call(Path) shape is right, e.g. `Vec.new()`,
        // `String.from(x)`) or a value binding that shadows nothing
        // (`let mut TODOS: Vec[i64] = Vec.new(); TODOS.push(1)`). Without
        // this disambiguation, the value-binding case fell through to
        // the default arm and emitted the misleading "type 'Vec[i64]'
        // is not callable" diagnostic from `resolve_path_type`'s
        // identifier fallback. Disambiguate against the env: when the
        // leading segment resolves as a value binding (a local under
        // `local_scope` OR a constant / module-binding in
        // `env.constants` that is NOT also a known type name), route
        // through `infer_method_call` with a synthesized identifier
        // receiver and flag the span for the lowering pass to mutate
        // the AST node to `MethodCall(Identifier(X), method, args)`.
        // Local-shadows-type wins by construction — the local_scope
        // lookup fires before the env-constants + not-type-name guard,
        // so `let Foo = ...; Foo.bar()` (a local shadow of struct Foo)
        // routes to method dispatch on the local. Generic-args (UFCS)
        // stay excluded so `Vec[i64].new()` keeps its existing path, and a
        // Type-class or module root fails the value-binding guard, so
        // `module.Sub.fn()` and enum-literal receivers (`Dir.North.code()`,
        // the arm below) are untouched.
        // Effect resources (`Clock`, `UserDB`, etc.) are not in
        // `env.constants` and so naturally fall through to their
        // ambient-resource dispatch — see `expr_ops.rs::resolve_path_type`.
        //
        // B-2026-08-17-21: LONGER paths with a value-binding root are the
        // FIELD-then-method shape — `ORIGIN.x.to_string()` parses as
        // `Call(Path([ORIGIN, x, to_string]))` — and were excluded by the
        // original `len() == 2` gate, falling through to the same misleading
        // "type 'Point' is not callable" this arm exists to prevent. (Module-
        // level bindings are FORCED uppercase by E_MODULE_BINDING_NAMING, so
        // every `CONST.field.method()` hit it.) The middle segments become a
        // synthesized `FieldAccess` chain: exactly the receiver the working
        // parenthesized spelling `(ORIGIN.x).to_string()` produces, so every
        // downstream phase is already proven on the lowered shape.
        if let ExprKind::Path {
            segments,
            generic_args: None,
        } = &callee.kind
        {
            if segments.len() >= 2 && self.path_first_segment_is_value_binding(&segments[0]) {
                // The receiver is the first segment and the `)` ends the
                // call, so a fix-it lands as on a postfix call. A field
                // segment's extent is not known (`A .b` may hold spaces), so
                // a field receiver keeps the call's span.
                let (first, close) = crate::token::Span::path_call_parts(span, &segments[0]);
                let mut synth_object = Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: first,
                    kind: ExprKind::Identifier(segments[0].clone()),
                };
                for field in &segments[1..segments.len() - 1] {
                    synth_object = Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span: callee.span,
                        kind: ExprKind::FieldAccess {
                            object: Box::new(synth_object),
                            field: field.clone(),
                        },
                    };
                }
                // The receiver takes the path's node, as lowering's rewrite
                // does, so its type is recorded where ownership asks for it:
                // `CODES.find(s)` on a `const CODES: Str` borrows `s` as a
                // `Str` receiver's `find` does (B-2026-10-24-40).
                synth_object.id = callee.id;
                // The close-paren leaf is the call span's last byte, as
                // lowering's rewrite of this call takes it, so a stash keyed
                // on it (`pow` / the bit intrinsics' width) is found there.
                let method = &segments[segments.len() - 1];
                let result = self.infer_method_call(&synth_object, method, args, span, &close);
                self.path_call_method_dispatch
                    .insert(SpanKey::from_span(span));
                return result;
            }
        }

        // `<C-like #[repr(intN)] enum>.try_from(v)` — design.md § Enum
        // Discriminant Runtime Surface (B-2026-08-21-26). The parser folds an
        // uppercase-led dotted chain into a single `Path`, so the spec's own
        // `UsbClass.try_from(raw)` arrives here as `Call(Path([Enum,
        // try_from]))` and never reaches the `MethodCall` shape the
        // instance-side `.discriminant()` is dispatched from. Without this arm
        // it falls through to `resolve_path_type`'s generic "no associated
        // function" diagnostic, which is what the bug reported.
        //
        // The value-binding route above has already returned for a `Path`
        // whose head is a local shadowing the enum name, so reaching here
        // means the head really is the type.
        if let ExprKind::Path {
            segments,
            generic_args: None,
        } = &callee.kind
        {
            if segments.len() == 2
                && segments[1] == "try_from"
                && self.env.enums.contains_key(&segments[0])
            {
                let ty = self.infer_enum_try_from(&segments[0].clone(), args, span);
                self.record_expr_type(span, &ty);
                return ty;
            }
            // `E.values()`: every C-like enum's generated type-level function,
            // its variants in declaration order as a `Slice[E]` view of static
            // data (design.md § 15 `.values()`; B-2026-11-14-38). A user's
            // own `values` on the type wins.
            if segments.len() == 2 && segments[1] == "values" {
                let name = segments[0].clone();
                let user_defined = self
                    .env
                    .impls
                    .iter()
                    .any(|imp| imp.target_type == name && imp.methods.contains_key("values"))
                    || self.env.functions.contains_key(&format!("{name}.values"));
                let generic = self
                    .env
                    .enums
                    .get(&name)
                    .is_some_and(|e| !e.generic_params.is_empty());
                if self.env.enums.contains_key(&name) && !user_defined && !generic {
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                    if !args.is_empty() {
                        self.type_error(
                            format!("{name}.values expects 0 arguments, got {}", args.len()),
                            *span,
                            TypeErrorKind::WrongNumberOfArgs,
                        );
                        return Type::Error;
                    }
                    if !self.enum_discriminants.contains_key(&name) {
                        self.type_error(
                            format!(
                                "'{name}' has payload-carrying variants, and `values()` is \
                                 generated for C-like (payload-free) enums only: a payload \
                                 enum has no finite set of values (design.md § 15)"
                            ),
                            *span,
                            TypeErrorKind::NoMethodFound,
                        );
                        return Type::Error;
                    }
                    let ty = Type::Slice {
                        element: Box::new(Type::Named {
                            name,
                            args: Vec::new(),
                        }),
                        mutable: false,
                    };
                    self.record_expr_type(span, &ty);
                    return ty;
                }
            }
        }

        // B-2026-07-13-4: a method called directly on an enum UNIT-VARIANT
        // LITERAL — `Dir.North.code()` — parses as `Call(Path([Enum, Variant,
        // method]))`. Type it as a method call on the enum-literal receiver so
        // `expr_types[span]` records the method's return type. Without this the
        // call was accepted but left UNTYPED (no `infer_method_call` ran), so
        // codegen — which reads the static type — could not resolve the result
        // or any downstream use (`let z = Dir.North.code() + 1; z.to_string()`
        // fell through). The lowering pass materializes the receiver into a
        // fresh local (`rewrite_enum_literal_method_call`) so both backends
        // dispatch the resulting identifier-receiver method call. Gated to a
        // UNIT variant of a known enum, so a payload-variant literal and a
        // genuine `module.Sub.fn()` path stay on their existing routes.
        if let ExprKind::Path {
            segments,
            generic_args: None,
        } = &callee.kind
        {
            if segments.len() == 3 {
                let is_unit_variant = self.env.enums.get(&segments[0]).is_some_and(|einfo| {
                    einfo.variants.iter().any(|(n, vi)| {
                        n == &segments[1] && matches!(vi, super::types::VariantTypeInfo::Unit)
                    })
                });
                if is_unit_variant {
                    let synth_object = Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span: callee.span,
                        kind: ExprKind::Path {
                            segments: vec![segments[0].clone(), segments[1].clone()],
                            generic_args: None,
                        },
                    };
                    return self.infer_method_call(&synth_object, &segments[2], args, span, span);
                }
            }
        }

        // Const generics slice 1b + 1c: explicit-generic-args call
        // shapes. Two forms reach here:
        //
        //   1. `Path { segments: [name], generic_args: Some(args) }` —
        //      multi-arg shape `name[T, 4](args)` recognized by the
        //      parser's `lookahead_generic_args_call` (requires a
        //      top-level `,` inside the brackets).
        //   2. `Index { object: Identifier(name), index: literal }` —
        //      single-arg shape `name[8](args)` that the parser
        //      can't disambiguate from `callbacks[0]()`. The Vec-of-
        //      functions case at interpreter:1985 must keep working,
        //      so we only treat as a generic-args call when `name`
        //      resolves to a generic free function in `env.functions`.
        //
        // Both shapes route through `infer_explicit_generic_args_call`,
        // which threads the formal-param names + explicit args into
        // `check_call_args_with_substitution_full` so the inference
        // solver pre-binds each ConstVar / TypeVar to its
        // user-supplied value before arg-position unification.
        // Layout-introspection intrinsics: `size_of[T]()` / `align_of[T]()`.
        // Intercepted before the regular generic-call dispatch so the
        // slice-1b walker's `E_OPAQUE_TYPE_REQUIRES_INDIRECTION` emission
        // on the type argument is suppressed (the "wrap in `ref T`" hint
        // would be misleading for a layout query — `size_of[ref Foo]()`
        // measures the reference, not Foo). The intrinsic emits the
        // focused `E_OPAQUE_TYPE_NO_KNOWN_SIZE` instead. See
        // `runtime/stdlib/intrinsics.kara` for the placeholder
        // declarations and `compile_call` for the codegen counterpart.
        //
        // Two AST shapes reach here. Multi-arg generic calls
        // (`size_of[T, _]()`, never used today but kept symmetric) parse
        // as `Path { generic_args: Some([T]) }` because
        // `lookahead_generic_args_call` requires a top-level comma.
        // Single-arg `size_of[T]()` cannot be disambiguated from
        // `arr[i]()` so it parses as `Call { callee: Index { Ident, T } }`
        // — `T` is a value-position `Expr` that actually denotes a type.
        // A bare `size_of()` names no type. The intrinsic's `T` appears in
        // no parameter, so nothing decided it and the call returned the
        // placeholder body's `0` (B-2026-11-18-3). The shape check leaves
        // a program's own non-generic `fn size_of()` alone; a call with
        // arguments keeps the ordinary arity error.
        if let ExprKind::Identifier(name) = &callee.kind {
            if (name == "size_of" || name == "align_of")
                && args.is_empty()
                && self
                    .env
                    .functions
                    .get(name.as_str())
                    .is_some_and(|sig| sig.generic_params.len() == 1 && sig.params.is_empty())
            {
                return self.infer_layout_query_intrinsic(name, &[], args, span);
            }
        }
        if let ExprKind::Path {
            segments,
            generic_args: Some(ga),
        } = &callee.kind
        {
            if segments.len() == 1 {
                let name = &segments[0];
                if name == "size_of" || name == "align_of" {
                    return self.infer_layout_query_intrinsic(name, ga, args, span);
                }
            }
        }
        if let ExprKind::Index { object, index } = &callee.kind {
            if let ExprKind::Identifier(name) = &object.kind {
                if name == "size_of" || name == "align_of" {
                    if let Some(te) = expr_as_type_expr(index) {
                        let synth = vec![GenericArg::Type(te)];
                        return self.infer_layout_query_intrinsic(name, &synth, args, span);
                    }
                    self.type_error(
                        format!(
                            "error[E_LAYOUT_QUERY_TYPE_ARG_REQUIRED]: `{name}` measures \
                             a type, written as its receiver: `T.{name}()`"
                        ),
                        callee.span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    return Type::UInt(UIntSize::Usize);
                }
            }
        }

        // B-2026-07-11-1: a dotted builtin-module call with a SINGLE type-arg
        // turbofish — `ptr.null[u8]()`, `ptr.dangling[T]()` — parses as
        // `Call { callee: Index { object: FieldAccess{Identifier(module), fn},
        // index: <type> } }`, because a one-element `[T]` is indistinguishable
        // from indexing at parse time (the same shape `size_of[T]()` takes).
        // The dotted name lives in `env.functions` and declares a type param that,
        // for the zero-value-arg constructors, can ONLY bind from this turbofish;
        // without routing it to the explicit-generic-args solver the call fell
        // through with `T` unresolved and its `*const T` return collapsed to
        // `Type::Error`, so the binding recorded no raw-pointer pointee and a
        // later `p.read()` failed codegen with "no handler for method 'read'".
        // Gated on the dotted name being a known baked function so a user
        // `receiver.field[i]()` index-call is unaffected.
        if let ExprKind::Index { object, index } = &callee.kind {
            if let ExprKind::FieldAccess {
                object: inner,
                field,
            } = &object.kind
            {
                if let ExprKind::Identifier(module) = &inner.kind {
                    let dotted = format!("{}.{}", module, field);
                    if self.env.functions.contains_key(&dotted) {
                        if let Some(te) = expr_as_type_expr(index) {
                            let synth = vec![GenericArg::Type(te)];
                            return self
                                .infer_explicit_generic_args_call(&dotted, &synth, args, span);
                        }
                    }
                }
            }
        }

        if let Some((name, explicit_args)) = match &callee.kind {
            ExprKind::Path {
                segments,
                generic_args: Some(ga),
            } if segments.len() == 1 => Some((segments[0].clone(), ga.clone())),
            // B-2026-07-11-1: a TWO-segment dotted builtin-module call carrying a
            // turbofish (`ptr.null[u8]()`, `ptr.dangling[T]()`) — these live in
            // `env.functions` under a dotted name and declare a type param `T`
            // that, for the zero-value-arg constructors, can ONLY be bound from
            // the turbofish. The single-segment route above missed them, so `T`
            // stayed unresolved and the `*const T` return collapsed to
            // `Type::Error`; the binding then recorded no raw-pointer pointee and
            // a later `p.read()` fell through in codegen ("no handler for method
            // 'read'"). Gated on the dotted name being a known baked function so
            // user `Type.method[T]()` associated calls (resolved via impls, not
            // `env.functions`) are unaffected.
            ExprKind::Path {
                segments,
                generic_args: Some(ga),
            } if segments.len() == 2 => {
                let dotted = format!("{}.{}", segments[0], segments[1]);
                if self.env.functions.contains_key(&dotted) {
                    Some((dotted, ga.clone()))
                } else {
                    None
                }
            }
            ExprKind::Index { object, index } if is_literal_const_arg_expr(index) => {
                if let ExprKind::Identifier(name) = &object.kind {
                    if self
                        .env
                        .functions
                        .get(name)
                        .map(|s| !s.generic_params.is_empty())
                        .unwrap_or(false)
                    {
                        Some((name.clone(), vec![GenericArg::Const((**index).clone())]))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            _ => None,
        } {
            return self.infer_explicit_generic_args_call(&name, &explicit_args, args, span);
        }

        // `Stats.<fn>(xs, …)` — element-kind-aware result typing (S5,
        // docs/spikes/reduce-elementwise-trait-unification.md). The baked
        // `stats.kara` signatures are `Slice[f64]`-only and the permissive
        // numeric coercion silently admitted ANY numeric element against
        // them, typing every result f64 — while `karac build` read the raw
        // buffer at f64, bit-reinterpreting integer elements into denormal
        // garbage (B-2026-07-01-9). This intercept types the surface from
        // the argument's element like the Column stats intercept does:
        // f64 keeps the existing table; i64 gets the element-typed rules
        // (`sum`/`prod` → i64, `min`/`max` → Option[i64], `sort` → Vec[i64];
        // the float statistics still promote); any other element is a hard
        // error instead of silent garbage. The element kind is recorded in
        // `stats_elem_types` for codegen.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2
                && segments[0] == "Stats"
                && matches!(
                    segments[1].as_str(),
                    "sum"
                        | "prod"
                        | "mean"
                        | "variance"
                        | "stddev"
                        | "median"
                        | "min"
                        | "max"
                        | "percentile"
                        | "argmin"
                        | "argmax"
                        | "sort"
                        | "argsort"
                )
            {
                let method = segments[1].clone();
                return self.infer_stats_call(&method, args, span);
            }
        }

        // Type-parameter associated calls: `T.method(args)` parses as
        // `Call { callee: Path(["T", "method"]), args }`. Intercept this
        // shape before the generic call infrastructure tries to read `T`
        // as a value. Concrete types (`Wrapper.method()`) fall through —
        // `resolve_path_type` already finds their impl methods.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if let [p, a, m] = segments.as_slice() {
                if let Some(ty) = self.try_dispatch_projection_assoc_fn(p, a, m, args, span) {
                    return ty;
                }
            }
            if segments.len() == 2 {
                if let Some(ty) = self.try_dispatch_typeparam_assoc_fn(
                    &segments[0],
                    &segments[1],
                    &callee.span,
                    args,
                    span,
                ) {
                    return ty;
                }
            }
        }

        // Bare identifier callee that is unresolvable as a value but matches a
        // trait-declared associated function name: the resolver suppressed the
        // undefined-name error for these so the typechecker could dispatch via
        // expected type. We are here because synthesis mode reached `infer_call`
        // — meaning no expected-type slot was available — so emit the
        // "cannot infer type" diagnostic instead of silently returning Error.
        if let ExprKind::Identifier(name) = &callee.kind {
            if self.is_unresolvable_trait_assoc_fn(name) {
                self.type_error(
                    format!(
                        "cannot infer type for associated function call '{}': add a type annotation \
                         (e.g. `let x: T = {}(...)`) or call as `T.{}(...)`",
                        name, name, name,
                    ),
                    *span,
                    TypeErrorKind::CannotInferAssocFn,
                );
                for arg in args {
                    self.infer_expr(&arg.value);
                }
                return Type::Error;
            }
        }

        // `assert(cond[, msg])`, `assert_eq(a, b[, msg])` and
        // `assert_ne(a, b[, msg])` (design.md §14 Assertions). The condition
        // is a `bool`, the two operands are compared as `a == b` is, with
        // its type errors, and the optional message is a `String` or `Str`
        // (B-2026-11-13-36: the condition went unchecked and reached MIR as
        // whatever it was). `assert_eq` / `assert_ne` print their operands'
        // `Debug` text when they fail, so a type with no `Debug` is refused
        // here rather than compiled to a message the program cannot render
        // (B-2026-11-05-9).
        if let ExprKind::Identifier(name) = &callee.kind {
            if matches!(name.as_str(), "assert" | "assert_eq" | "assert_ne")
                && self.local_scope.lookup(name).is_none()
                && !self.program_defines_fn(name, span)
            {
                let operands = if name == "assert" { 1 } else { 2 };
                if args.len() < operands || args.len() > operands + 1 {
                    let takes = if operands == 1 {
                        "a `bool` condition"
                    } else {
                        "two operands"
                    };
                    self.type_error(
                        format!(
                            "`{name}` takes {takes} and an optional message, but {} \
                             argument{} given (design.md §14 Assertions)",
                            args.len(),
                            if args.len() == 1 { " was" } else { "s were" }
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                    return Type::Unit;
                }
                if operands == 1 {
                    self.check_expr(&args[0].value, &Type::Bool);
                } else {
                    self.infer_binary(&BinOp::Eq, &args[0].value, &args[1].value, span);
                    for arg in args.iter().take(2) {
                        let Some(ty) = self
                            .expr_types
                            .get(&SpanKey::from_span(&arg.value.span))
                            .cloned()
                        else {
                            continue;
                        };
                        let mut t = &ty;
                        while let Type::Ref(inner) | Type::MutRef(inner) = t {
                            t = inner;
                        }
                        if matches!(t, Type::Error | Type::TypeVar(_)) {
                            continue;
                        }
                        if !self.type_supports_debug(t) {
                            let message = match self.secret_withheld_hint(t, "Debug") {
                                Some(hint) => format!(
                                    "`{name}` needs its operands to implement `Debug`, to \
                                     print them when it fails: {hint}. Compare secrets with \
                                     `assert(a.ct_eq(b))`"
                                ),
                                None => format!(
                                    "`{name}` needs its operands to implement `Debug`, to \
                                     print them when it fails, and `{}` does not (design.md \
                                     §14 Assertions: `{name}[T: PartialEq + Debug]`); add \
                                     `#[derive(Debug)]` to it, or compare with \
                                     `assert(a == b)`",
                                    type_display(t)
                                ),
                            };
                            // The program's own struct or enum takes the derive
                            // as a fix (B-2026-11-16-189).
                            let fix = match t {
                                Type::Named { name: ty, .. } => {
                                    self.derive_trait_fix_it(ty, "Debug", &mut String::new())
                                }
                                _ => None,
                            };
                            match fix {
                                Some(fix) => self.type_error_with_fix_it(
                                    message,
                                    arg.value.span,
                                    TypeErrorKind::TraitBoundNotSatisfied,
                                    fix,
                                ),
                                None => self.type_error(
                                    message,
                                    arg.value.span,
                                    TypeErrorKind::TraitBoundNotSatisfied,
                                ),
                            }
                            break;
                        }
                    }
                }
                if let Some(msg) = args.get(operands) {
                    let t = self.infer_expr(&msg.value);
                    if !super::stdlib_seq::is_str_like(&t)
                        && !matches!(t, Type::Error | Type::TypeVar(_))
                    {
                        self.type_error(
                            format!(
                                "`{name}`'s message is a `String` or `Str`, shown when it fails; \
                                 found '{}' (design.md §14 Assertions)",
                                type_display(&t)
                            ),
                            msg.value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                return Type::Unit;
            }
        }

        // Built-in diverging functions: todo(), unreachable(), and panic().
        // Accept 0 or 1 String argument; return Never (they never return normally).
        // Local-binding shadow guard (B-2026-08-01-26): a closure bound to the
        // name wins, same as the `spawn` / `ref_eq` intercepts above.
        //
        // `panic` joined this intercept with B-2026-08-16-6: it had NO
        // typechecker arm at all — the interpreter (`eval_builtin_diverge`)
        // and codegen (`call_dispatch`) both handle the three names as one
        // diverging family, but a `panic(..)` call fell through here to the
        // lenient unknown-callee path and typed as `Error`, which unifies
        // with anything. That made `fn f() -> i64 { panic("boom"); }` a
        // false positive for the missing-return check (the body read as
        // falling through rather than diverging) and let
        // `let x: String = panic(42)` pass while `todo(42)` errors.
        if let ExprKind::Identifier(name) = &callee.kind {
            if (name == "todo" || name == "unreachable" || name == "panic")
                && self.local_scope.lookup(name).is_none()
                && !self.program_defines_fn(name, span)
            {
                match args.len() {
                    0 => {}
                    1 => {
                        let arg_ty = self.infer_expr(&args[0].value);
                        // A `Str` view (`StringSlice`) is a message too: the
                        // library's `expect(msg: Str)` passes one through
                        // (B-2026-10-12-31).
                        let is_str_view = |t: &Type| matches!(t, Type::Named { name, .. } if name == "StringSlice");
                        let is_message = match &arg_ty {
                            Type::Ref(inner) => **inner == Type::Str || is_str_view(inner),
                            t => *t == Type::Str || is_str_view(t),
                        };
                        if !is_message && arg_ty != Type::Error {
                            self.type_error(
                                format!(
                                    "{}() message must be a 'str', found '{}'",
                                    name,
                                    type_display(&arg_ty)
                                ),
                                args[0].value.span,
                                TypeErrorKind::TypeMismatch,
                            );
                        }
                    }
                    _ => {
                        self.type_error(
                            format!("{}() takes 0 or 1 argument(s), found {}", name, args.len()),
                            *span,
                            TypeErrorKind::WrongNumberOfArgs,
                        );
                        for arg in args {
                            self.infer_expr(&arg.value);
                        }
                    }
                }
                return Type::Never;
            }
        }

        // Built-in variadic gather: `collect_all(|| a, || b, …)` — the
        // heterogeneous fixed-arity (2..=8) sibling of `collect_all_vec`.
        // Each argument is a closure `Fn() -> Result[Ai, Ei]`; the result
        // is the tuple `(Result[A1,E1], Result[A2,E2], …)`, preserving
        // each branch's own success/error types (design.md § Concurrency
        // Semantics > `collect_all`). Resolved here rather than via a
        // stdlib declaration because the arity — and thus the return tuple
        // shape — varies per call site, which no single generic signature
        // can express.
        if let ExprKind::Identifier(name) = &callee.kind {
            // Local-binding shadow guard (B-2026-08-01-26), as above.
            if name == "collect_all" && self.local_scope.lookup(name).is_none() {
                return self.infer_collect_all(args, span);
            }
        }

        // Built-in collection constructors with no syntactic stdlib
        // declaration: `Vec.new()`, `VecDeque.new()`, `Set.new()`,
        // `SortedSet.new()`, `Map.new()`. These are dispatched at runtime
        // by the interpreter / codegen, but the typechecker still needs
        // a meaningful return type at the call site so a downstream
        // `q.push_back(x)` can solve the element typevar (otherwise the
        // binding's type collapses to `Type::Error`, the
        // `pattern_binding_types` / `pattern_binding_inner_types`
        // side-tables stay empty, and codegen's let-statement
        // `vec_elem_types` registration never fires). Returns
        // `Type::Named { name: <coll>, args: [TypeVar(fresh)] }` (or two
        // typevars for `Map`) so the standard inference machinery does
        // the rest. Per design.md § Collections (`Vec.new` / `Map.new`
        // are the canonical constructors).
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2 && segments[1] == "new" && args.is_empty() {
                let collection = segments[0].as_str();
                // A `Map` / `Set`'s hasher is inferred too, from where the
                // table goes; one never pinned is the default
                // (B-2026-10-25-31).
                let result_ty = match collection {
                    "Vec" | "VecDeque" | "SortedSet" => Some(Type::Named {
                        name: collection.to_string(),
                        args: vec![self.env.fresh_type_var()],
                    }),
                    "Set" => Some(Type::Named {
                        name: collection.to_string(),
                        args: vec![self.env.fresh_type_var(), self.env.fresh_type_var()],
                    }),
                    "SortedMap" => Some(Type::Named {
                        name: collection.to_string(),
                        args: vec![self.env.fresh_type_var(), self.env.fresh_type_var()],
                    }),
                    "Map" => Some(Type::Named {
                        name: collection.to_string(),
                        args: vec![
                            self.env.fresh_type_var(),
                            self.env.fresh_type_var(),
                            self.env.fresh_type_var(),
                        ],
                    }),
                    // `String.new()` has no syntactic stdlib declaration
                    // (no `impl String { fn new() -> String }` in
                    // `runtime/stdlib/*.kara`); codegen handles it directly
                    // at `src/codegen/assoc_call.rs` (`String && method ==
                    // "new"` arm) and the typechecker used to fall through
                    // silently. The fall-through was harmless until the
                    // `resolve_path_type` rejection of unknown `Type.method`
                    // calls landed — now the typechecker rejects the call
                    // before codegen can claim it. Surface a real `String`
                    // return type here, mirroring how `Vec.new()` is
                    // covered above. Same fix shape applies to
                    // `String.with_capacity(n)` below.
                    "String" => Some(Type::Str),
                    _ => None,
                };
                if let Some(ty) = result_ty {
                    self.record_expr_type(span, &ty);
                    return ty;
                }
            }
        }

        // `Channel.new() -> (Sender[T], Receiver[T])`. Like the collection
        // `.new` constructors above, `Channel` has no syntactic `impl Channel
        // { fn new }` in stdlib (`channel.kara` bakes only the `struct
        // Channel[=T] {}` shape) — the sender/receiver pair is minted here. A
        // single shared fresh typevar links the two ends so a later
        // `tx.send(x)` / `rx.recv()` (`infer_channel_method`) pins the same
        // `T`. Without this arm the call falls through to the
        // `resolve_path_type` rejection ("no associated function 'new' on
        // type 'Channel'") — which is exactly why channels only ever worked
        // under the typecheck-bypassing interpreter path before the AOT
        // codegen lowering; `karac build` runs the typechecker.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            // `Channel.new()` and its capacity-bounded sibling
            // `Channel.bounded(cap)` (design.md § `Channel[T]` API;
            // B-2026-08-22-16) produce the SAME `(Sender[T], Receiver[T])`
            // pair — the bound changes the queue's behaviour, not the shape of
            // what construction hands back — so one arm covers both.
            let ctor = segments.len() == 2 && segments[0] == "Channel";
            let is_new = ctor && segments[1] == "new" && args.is_empty();
            let is_bounded = ctor && segments[1] == "bounded" && args.len() == 1;
            if is_new || is_bounded {
                self.warn_channel_constructor(args, span);
                if is_bounded {
                    // `requires cap > 0` (design.md). Checked here because the
                    // argument is an ordinary runtime expression: a literal is
                    // rejected outright, anything else is left to the runtime,
                    // which clamps rather than trusting the value.
                    let cap_ty = self.infer_expr(&args[0].value);
                    self.check_i64_arg(&args[0].value, &cap_ty);
                    // A negative literal is `Unary { Neg, Integer }`, not an
                    // `Integer` with a negative value — checking only the
                    // latter let `Channel.bounded(-1)` through the contract
                    // while correctly rejecting `bounded(0)`.
                    if let Some(n) = literal_int(&args[0].value) {
                        if n <= 0 {
                            self.type_error(
                                format!(
                                    "`Channel.bounded` requires a capacity greater than 0, \
                                     found {n}"
                                ),
                                args[0].value.span,
                                TypeErrorKind::TypeMismatch,
                            );
                        }
                    }
                }
                let elem = self.env.fresh_type_var();
                let sender = Type::Named {
                    name: "Sender".to_string(),
                    args: vec![elem.clone()],
                };
                let receiver = Type::Named {
                    name: "Receiver".to_string(),
                    args: vec![elem],
                };
                let ty = Type::Tuple(vec![sender, receiver]);
                self.record_expr_type(span, &ty);
                return ty;
            }
        }

        // `Vec.filled(n: i64, val: T) -> Vec[T]` — produces n copies of
        // `val`. Codegen lives at src/codegen/assoc_call.rs:911 (malloc +
        // fill-loop emitting the {data, len=n, cap=n} aggregate). Joins
        // the `Vec.new` / `Vec.with_capacity` family for the same reason
        // those are here — the `resolve_path_type` rejection of unknown
        // `Type.method(...)` calls would otherwise bail out at typecheck
        // before codegen can claim it. Unlike `Vec.with_capacity` we know
        // the element type directly from `val`'s inferred type, so no
        // fresh typevar / downstream-push pinning is needed.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2
                && segments[0] == "Vec"
                && segments[1] == "filled"
                && args.len() == 2
            {
                // `let ans = Vec.filled(n, 0);` leaves the element's literal
                // open for a later use of the vector to fix (design.md §8
                // Literals; B-2026-11-08-57).
                let open = self.current_call_node.is_some_and(|(node, _)| {
                    self.open_collection_let == Some(node) && !node.is_dummy()
                });
                let n_ty = self.infer_expr(&args[0].value);
                self.check_i64_arg(&args[0].value, &n_ty);
                let elem_ty = if open {
                    // A fill of fills leaves the innermost literal open too
                    // (`Vec.filled(m, Vec.filled(n, 0))`, kata 1139).
                    let inner = &args[1].value;
                    let saved = Self::fill_value(inner)
                        .is_some()
                        .then(|| self.open_collection_let.replace(inner.id));
                    let t = self.infer_expr_open(inner);
                    if let Some(saved) = saved {
                        self.open_collection_let = saved;
                    }
                    t
                } else {
                    self.infer_expr(&args[1].value)
                };
                // A borrowed `Copy` value fills the vector with its value, as
                // `[k, k]` and `v.push(k)` take it (design.md §8):
                // `Vec.filled(2, k)` over `for k in v.iter()` is a
                // `Vec[i64]`, not a vector of borrows of the loop's element
                // (kata 2090).
                let elem_ty = match self.resolved_now(&elem_ty) {
                    Type::Ref(inner)
                        if !super::exprs::contains_type_var(&inner)
                            && self.is_copy_type_during_check(&inner) =>
                    {
                        *inner
                    }
                    _ => elem_ty,
                };
                self.require_value_clone("Vec.filled", &elem_ty, &args[1].value.span);
                let ty = Type::Named {
                    name: "Vec".to_string(),
                    args: vec![elem_ty],
                };
                self.record_expr_type(span, &ty);
                return ty;
            }
        }

        // `Vec.from_fn(n: i64, f: Fn(i64) -> T) -> Vec[T]` — `n` elements
        // computed by index (design.md § `Vec` constructors, and the `from_fn`
        // row of the `Vec[T]` method table). The sibling of `Vec.filled` and
        // here for the same reason: `resolve_path_type` would otherwise reject
        // the unknown `Type.method(...)` before codegen can claim it —
        // measured as "no associated function 'from_fn' on type 'Vec'"
        // (B-2026-08-21-10).
        //
        // Unlike `filled`, the element type is the CLOSURE'S RETURN, so the
        // index parameter is seeded with `i64` before the argument is inferred.
        // Without the seed the param stays a fresh metavar and the spec's own
        // `Vec.from_fn(5, |i| i * 2)` fails inside the body with
        // "cannot compare '?T0' and 'i64'" — the same shape B-2026-07-15-16
        // fixed for `Vec.retain`.
        // `Array.from_fn(n, f)`: an `Array[T, n]` of `f(0)` .. `f(n - 1)`
        // (docs/library/collections.md, `Array`; B-2026-10-21-30). With no
        // expected type the length is `n`, written as an integer literal.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2 && segments[0] == "Array" && segments[1] == "from_fn" {
                return self.check_array_from_fn(args, None, span);
            }
        }
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2
                && segments[0] == "Vec"
                && segments[1] == "from"
                && args.len() == 1
            {
                return self.check_vec_from(&args[0].value, span);
            }
        }
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2 && segments[0] == "Vec" && segments[1] == "filled_with" {
                return self.check_vec_filled_with(args, span);
            }
            if segments.len() == 2 && segments[0] == "Vec" && segments[1] == "from_fn" {
                if args.len() != 2 {
                    self.type_error(
                        format!(
                            "Vec.from_fn expects 2 arguments (n, f), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                    return Type::Error;
                }
                let n_ty = self.infer_expr(&args[0].value);
                self.check_i64_arg(&args[0].value, &n_ty);
                let idx_ty = Type::Int(IntSize::I64);
                if matches!(&args[1].value.kind, ExprKind::Closure { .. }) {
                    self.closure_param_seeds.insert(
                        SpanKey::from_span(&args[1].value.span),
                        vec![idx_ty.clone()],
                    );
                }
                let f_ty = self.infer_expr(&args[1].value);
                let f_resolved = resolve_type_var_top(&f_ty, &self.env.substitutions);
                let elem_ty = match &f_resolved {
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
                        if params.len() != 1 {
                            self.type_error(
                                format!(
                                    "Vec.from_fn's function takes 1 parameter (the index), \
                                     found {}",
                                    params.len()
                                ),
                                args[1].value.span,
                                TypeErrorKind::WrongNumberOfArgs,
                            );
                            return Type::Error;
                        }
                        self.check_assignable(&idx_ty, &params[0], args[1].value.span);
                        resolve_type_var_top(return_type, &self.env.substitutions)
                    }
                    _ => {
                        self.type_error(
                            format!(
                                "Vec.from_fn expects a function argument, got '{}'",
                                type_display(&f_resolved)
                            ),
                            args[1].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                        return Type::Error;
                    }
                };
                let ty = Type::Named {
                    name: "Vec".to_string(),
                    args: vec![elem_ty],
                };
                self.record_expr_type(span, &ty);
                return ty;
            }
        }

        // `Atomic.new(v)` — transparent constructor for the `Atomic[T]`
        // concurrency primitive, recognized in **general expression position**
        // (struct-field-init, local `let`, call args), not just module-binding
        // init (`module_binding_call_is_special_form`). This is what lets the
        // canonical concurrent `sync struct Counter { count: Atomic[i64] }` be
        // *constructed*: `Counter { count: Atomic.new(0) }`. There is no
        // `impl Atomic[T] { fn new }` in stdlib (atomic.kara bakes only the
        // type shape), so without this arm the call falls through to the
        // `resolve_path_type` rejection ("no associated function 'new' on type
        // 'Atomic'"). Codegen already handles it — `Atomic[T]` is a transparent
        // wrapper over `T`, so `assoc_call.rs`'s `Atomic && "new"` arm lowers
        // `Atomic.new(v)` to `v` (widening `Atomic[bool]` → i8). The inner type
        // comes straight from the argument, like `Vec.filled`. `Mutex.new(v)`
        // rides the same path — a `Mutex[T]` (spinlock-guarded cell) is built by
        // `assoc_call.rs`'s `Mutex && "new"` arm, and `lock m { ... }` operates
        // on the resulting binding. Both lower to `Wrapper[type_of(v)]`.
        // `BufReader.new(r)` / `BufWriter.new(w)`: what `r` or `w` is, is
        // judged at the end, once the body has fixed it (B-2026-11-10-14).
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if let ([ty, ctor], Some(first)) = (segments.as_slice(), args.first()) {
                if (ty == "BufReader" || ty == "BufWriter")
                    && (ctor == "new" || ctor == "with_capacity")
                {
                    // A bare parameter handed over (`conn: TcpStream`)
                    // is given away: the D5 check says so, with the fix
                    // that writes `own` (B-2026-11-10-33).
                    let mut given = false;
                    if let ExprKind::Identifier(_) = &first.value.kind {
                        if let Type::Ref(inner) = self.infer_expr(&first.value) {
                            if matches!(&*inner, Type::Named { name, .. }
                                if BUF_SOURCES.contains(&name.as_str()))
                            {
                                given = self.d5_give_away(&first.value, &inner).is_some();
                            }
                        }
                    }
                    self.pending_buf_sources.push((
                        first.value.span,
                        ty == "BufReader",
                        self.current_fn_core_key.clone(),
                        given,
                    ));
                }
            }
        }

        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2
                && (segments[0] == "Atomic" || segments[0] == "Mutex")
                && segments[1] == "new"
                && args.len() == 1
            {
                let inner_ty = self.infer_expr(&args[0].value);
                // `Atomic[T]` requires `T` to be an integer, `bool`, or raw
                // pointer — the only types LLVM can lower to a single hardware
                // atomic op (deferred.md § Atomic Operations). A non-eligible
                // inner type otherwise slips past `check` and crashes codegen
                // with an opaque LLVM verifier error while the interpreter
                // silently accepts it — a `run`/`build` divergence, so the
                // rejection is run-fatal. `Mutex[T]` is unrestricted (a lock
                // guards any type), so this guard is `Atomic`-only.
                if segments[0] == "Atomic" {
                    let resolved = resolve_type_var_top(&inner_ty, &self.env.substitutions);
                    if matches!(resolved, Type::TypeVar(_)) {
                        // A literal's variable is fixed later, by an
                        // annotation or a use (`let a: Atomic[i8] =
                        // Atomic.new(1)`); judged at the end (B-2026-11-07-21).
                        self.pending_atomic_inners.push((
                            args[0].value.span,
                            inner_ty.clone(),
                            self.current_fn_core_key.clone(),
                        ));
                    } else if let Type::TypeParam(p) = &resolved {
                        // Judged at each call that instantiates the body
                        // (B-2026-11-07-35).
                        if let Some(key) = self.current_fn_core_key.clone() {
                            self.atomic_generic_params
                                .entry(key)
                                .or_default()
                                .push((p.clone(), args[0].value.span));
                        }
                    } else {
                        self.report_atomic_inner(&resolved, args[0].value.span);
                    }
                }
                let ty = Type::Named {
                    name: segments[0].clone(),
                    args: vec![inner_ty],
                };
                self.record_expr_type(span, &ty);
                return ty;
            }
        }

        // `Vec.with_capacity(n)` — pairs with the `Vec.new()` arm above.
        // Same fresh-typevar return so an untyped `let mut v =
        // Vec.with_capacity(8); v.push(x);` can pin `?T` from the
        // downstream push, and codegen's let-statement
        // `pattern_binding_inner_types` lookup populates `vec_elem_types[v]`
        // — which `pending_let_elem_type` then threads into the
        // `Vec.with_capacity` codegen arm. Without this typechecker arm,
        // the call falls through to the bottom of `infer_call` and
        // returns `Type::Error`, the binding's inner-type table stays
        // empty, codegen sees no pending element type, and errors with
        // "element type unknown — requires a `let v: Vec[T] = ...`
        // annotation". Mirrors `Vec.new`'s shape but checks the
        // capacity arg's type while we're here. `String.with_capacity(n)`
        // joins the family for the same reason `String.new()` is in the
        // `.new` arm above — codegen handles it directly, typechecker
        // would otherwise reject under the `resolve_path_type` rejection
        // path.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2 && segments[1] == "with_capacity" && args.len() == 1 {
                let collection = segments[0].as_str();
                if collection == "Vec" || collection == "VecDeque" {
                    let cap_ty = self.infer_expr(&args[0].value);
                    self.check_i64_arg(&args[0].value, &cap_ty);
                    let ty = Type::Named {
                        name: collection.to_string(),
                        args: vec![self.env.fresh_type_var()],
                    };
                    self.record_expr_type(span, &ty);
                    return ty;
                }
                if collection == "String" {
                    let cap_ty = self.infer_expr(&args[0].value);
                    self.check_i64_arg(&args[0].value, &cap_ty);
                    self.record_expr_type(span, &Type::Str);
                    return Type::Str;
                }
            }
        }

        // `Vec.from_slice(src) -> Vec[T]` — pairs with `Vec.new` /
        // `Vec.with_capacity` / `Vec.filled` in the special-arm family.
        // Codegen handles it (see `src/codegen/assoc_call.rs:~1008`) by
        // bulk-copying the source (Slice[T] / Vec[T] / Array[T,N]) into
        // a freshly-allocated Vec — one malloc + one memcpy/clone-loop,
        // vs the `Vec.new() + push-in-loop` shape which grow-and-reallocs
        // ~log₂(n) times. Without this typechecker arm, the call falls
        // through to the bottom of `infer_call` and panics with
        // "no associated function 'from_slice' on type 'Vec'", as
        // surfaced by kata 1665's `bench/greedy.kara` (2026-05-25). The
        // return type is `Vec[<element>]` where `<element>` is extracted
        // from the source argument's inferred type — recognizes
        // `Slice[T]`, `Vec[T]`, and `Array { element, .. }`.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2
                && segments[0] == "Vec"
                && segments[1] == "from_slice"
                && args.len() == 1
            {
                let src_ty = self.infer_expr(&args[0].value);
                let elem_ty = match &src_ty {
                    Type::Slice { element, .. } => (**element).clone(),
                    Type::Named {
                        name,
                        args: ty_args,
                    } if name == "Vec" && ty_args.len() == 1 => ty_args[0].clone(),
                    Type::Array { element, .. } => (**element).clone(),
                    _ => self.env.fresh_type_var(),
                };
                let ty = Type::Named {
                    name: "Vec".to_string(),
                    args: vec![elem_ty],
                };
                self.record_expr_type(span, &ty);
                return ty;
            }
        }

        // B-2026-08-26-22 — `Vec.from_iter(iter)`, the `FromIterator`
        // constructor design.md § Fallible Allocation's table names (and whose
        // `try_from_iter` twin its own prose offers as the sanctioned
        // replacement for a `.collect()` rejected under
        // `panic_on_alloc_failure = false`).
        //
        // TYPED AS ITS OWN `collect()`, LITERALLY: a synthetic `<iter>.collect()`
        // is built and inferred, so the two spellings cannot drift apart in
        // element type, in accepted iterator shapes, or in diagnostics for a
        // non-iterator argument. `lowering.rs` then rewrites the call to that
        // same `collect()`, so both backends run one implementation — the same
        // "exact alias" discipline `Vec.extend` / `extend_from_slice` follow,
        // rather than a second code path that has to be kept in step.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            // On the MIR pipeline `Vec.from_iter` is the library's own
            // `FromIterator` impl, which `collect` calls too.
            if segments.len() == 2
                && segments[0] == "Vec"
                && segments[1] == "from_iter"
                && args.len() == 1
                && !self.library_methods_from_source
            {
                let synthetic = Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: *span,
                    kind: ExprKind::MethodCall {
                        object: Box::new(args[0].value.clone()),
                        method: "collect".to_string(),
                        turbofish: None,
                        args: Vec::new(),
                        args_close_span: *span,
                    },
                };
                let ty = self.infer_expr(&synthetic);
                // B-2026-08-26-27 — PUBLISH THE `Vec[U]` AT A SPAN CODEGEN CAN
                // RECOMPUTE, so `Vec.try_from_iter` can reach the collect
                // engine.
                //
                // That engine reads the accumulator's element type out of
                // `owned_temp_drops`, which `lowering.rs` derives from every
                // droppable `expr_types` entry keyed by its span. A real
                // `.collect()` populates it at its own call span; a
                // `try_from_iter` cannot, because the companion gate overwrites
                // that span with the wrapping `Result[Vec[U], AllocError]`
                // immediately after. So the `Vec[U]` is ALSO recorded at a
                // synthetic key derived from the ARGUMENT's offset — the one
                // span both this arm and `compile_assoc_call` can compute, since
                // the latter receives no call span at all.
                //
                // `usize::MAX - offset - 1` mirrors the synthetic-span
                // convention already used for the staged prefix-collect in
                // `method_call_iter.rs`, and cannot collide with a real source
                // offset.
                if let Some(arg) = args.first() {
                    let key = Span {
                        line: arg.value.span.line,
                        column: arg.value.span.column,
                        offset: usize::MAX - arg.value.span.offset - 1,
                        length: 1,
                    };
                    self.record_expr_type(&key, &ty);
                }
                self.record_expr_type(span, &ty);
                return ty;
            }
        }

        // `String.from(x)` — codegen-only builtin (no syntactic
        // `impl From for String` in baked stdlib); historically used to
        // convert a `StringSlice` / string literal to an owned `String`,
        // and pervasive across the test corpus (`String.from("hello")`
        // etc.). Joins the special-arm family for the same reason
        // `String.new()` does above — the `resolve_path_type` rejection
        // path would otherwise reject every `String.from(...)` call.
        // We don't strictly validate the arg type here (codegen accepts
        // string literals + StringSlices + Strings transparently); the
        // arg still gets recursive type inference so downstream
        // expressions see its type.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2
                && segments[0] == "String"
                && segments[1] == "from"
                && args.len() == 1
            {
                let _ = self.infer_expr(&args[0].value);
                self.record_expr_type(span, &Type::Str);
                return Type::Str;
            }
        }

        // Rust's `CString::new(s)`: Kāra builds the C string from the text,
        // `s.to_cstring()`, or from bytes, `CString.from_bytes(b)`, with the
        // same `Result[CString, NulError]` (library/strings.md;
        // example:litesql).
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2
                && segments[0] == "CString"
                && segments[1] == "new"
                && args.len() == 1
                && args[0].label.is_none()
            {
                let arg = &args[0].value;
                let arg_ty = self.infer_expr(arg);
                let text = matches!(arg_ty, Type::Str)
                    || super::exprs::is_str_view(&arg_ty)
                    || matches!(&arg_ty, Type::Ref(t) if matches!(**t, Type::Str) || super::exprs::is_str_view(t));
                let rendered = crate::formatter::render_expr_one_line(arg);
                let replacement = if text {
                    let postfix = matches!(
                        arg.kind,
                        ExprKind::Identifier(_)
                            | ExprKind::Path { .. }
                            | ExprKind::StringLit(_)
                            | ExprKind::Call { .. }
                            | ExprKind::MethodCall { .. }
                            | ExprKind::FieldAccess { .. }
                            | ExprKind::Index { .. }
                            | ExprKind::SelfValue
                    );
                    if postfix {
                        format!("{rendered}.to_cstring()")
                    } else {
                        format!("({rendered}).to_cstring()")
                    }
                } else {
                    format!("CString.from_bytes({rendered})")
                };
                if arg_ty != Type::Error {
                    self.type_error_with_fix_it(
                        format!(
                            "no associated function 'new' on type 'CString': Rust's \
                             `CString::new` is `{replacement}` in Kāra, which returns the \
                             same `Result[CString, NulError]`"
                        ),
                        *span,
                        TypeErrorKind::NoMethodFound,
                        FixIt {
                            span: *span,
                            replacement,
                        },
                    );
                }
                let ty = Type::Named {
                    name: "Result".to_string(),
                    args: vec![
                        Type::Named {
                            name: "CString".to_string(),
                            args: vec![],
                        },
                        Type::Named {
                            name: "NulError".to_string(),
                            args: vec![],
                        },
                    ],
                };
                self.record_expr_type(span, &ty);
                return ty;
            }
        }

        // `CStr.from_ptr(p: *const u8) -> ref CStr` — unsafe associated
        // constructor that wraps a raw, caller-owned C string pointer
        // (asserted non-null and NUL-terminated) as a borrowed `CStr`,
        // computing `len` by an O(N) walk to the NUL at runtime (codegen
        // lowers it via libc `strlen`; design.md § Linker Control
        // Attributes / § C-String Literals — the runtime-constructed-`CStr`
        // case). It is the inbound half of the LLVM-C FFI spike's outbound
        // read path: `unsafe { CStr.from_ptr(p) }.to_string()` turns an
        // LLVM-owned `char*` into an owned Kāra `String`
        // (`docs/spikes/self-hosting-llvm-c-ffi.md` sub-q 4). The
        // `unsafe`-context requirement is enforced by the
        // `unsafe_op_in_unsafe_fn` lint (registry seed in `unsafe_lint.rs`),
        // mirroring `ptr.from_exposed`; the interpreter rejects it (no
        // raw-pointer representation under `karac run`). Joins the
        // special-arm family for the same `resolve_path_type`-rejection
        // reason as `String.new()` / `String.from(x)` above.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2
                && segments[0] == "CStr"
                && segments[1] == "from_ptr"
                && args.len() == 1
            {
                let arg_ty = self.infer_expr(&args[0].value);
                let expected = Type::Pointer {
                    is_mut: false,
                    inner: Box::new(Type::UInt(UIntSize::U8)),
                };
                if matches!(arg_ty, Type::Pointer { is_mut: true, ref inner } if **inner == Type::UInt(UIntSize::U8))
                {
                    // `CStr.from_ptr(errmsg)` with the `*mut u8` C filled in:
                    // the mismatch every `*mut` -> `*const` site has, with
                    // its ` as *const u8` fix (design.md § Raw pointers;
                    // example:litesql).
                    self.check_assignable(&expected, &arg_ty, args[0].value.span);
                } else if arg_ty != Type::Error && arg_ty != expected {
                    self.type_error(
                        format!(
                            "CStr.from_ptr expects a `*const u8`, but got `{}`",
                            type_display(&arg_ty)
                        ),
                        args[0].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
                let ty = Type::Ref(Box::new(Type::Named {
                    name: "CStr".to_string(),
                    args: vec![],
                }));
                self.record_expr_type(span, &ty);
                return ty;
            }
        }

        // Phase-11 Tensor literal constructor: `Tensor.from(nested array
        // literal)` — dims are inferred from the literal's nesting
        // structure at compile time (design.md § Numerical Types;
        // tracker `phase-11-stdlib-longtail.md` Tensor sub-item "`from`
        // literal constructor"). The argument must be a syntactic array
        // literal: structure (dims) comes from the syntax, leaves are
        // ordinary expressions. A local binding shadowing `Tensor` is
        // routed to method dispatch by the uppercase-receiver rewrite
        // above before this arm is reached.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2 && segments[0] == "Tensor" && segments[1] == "from" {
                return self.infer_tensor_from(args, span);
            }
        }

        // Python's `print(a, b)` and `max(xs)` (B-2026-11-20-76).
        if let Some(t) = self.python_call_habit(callee, args, span) {
            return t;
        }

        // Built-in output functions: println() / print() / eprint() / eprintln().
        // Accept 0 or 1 Display-implementing argument; return Unit.
        // Local-binding shadow guard (B-2026-08-01-26), as above.
        if let ExprKind::Identifier(name) = &callee.kind {
            if (name == "println" || name == "print" || name == "eprint" || name == "eprintln")
                && self.local_scope.lookup(name).is_none()
            {
                match args.len() {
                    0 => {}
                    1 => {
                        // A printed number is a use that fixes nothing: a
                        // binding whose literal no use has fixed yet stays
                        // open for a later argument (`let n = 100;
                        // println(n); take_i32(n)`), and defaults last
                        // (design.md §8 Literals, B-2026-11-18-13).
                        let arg_ty = self.infer_expr_open(&args[0].value);
                        if arg_ty != Type::Error
                            && self.unbound_literal_var(&arg_ty).is_none()
                            && !self.type_supports_display(&arg_ty)
                        {
                            let hint = self
                                .secret_withheld_hint(&arg_ty, "Display")
                                .map(|h| format!(": {h}"))
                                .unwrap_or_default();
                            self.type_error(
                                format!(
                                    "{}() argument must implement Display, \
                                     but '{}' does not{hint}",
                                    name,
                                    type_display(&arg_ty)
                                ),
                                args[0].value.span,
                                TypeErrorKind::TraitBoundNotSatisfied,
                            );
                        }
                    }
                    _ => {
                        self.type_error(
                            format!("{}() takes 0 or 1 argument(s), found {}", name, args.len()),
                            *span,
                            TypeErrorKind::WrongNumberOfArgs,
                        );
                        for arg in args {
                            self.infer_expr(&arg.value);
                        }
                    }
                }
                return Type::Unit;
            }
        }

        // `dbg(x)` — the identity. design.md § dbg() calls it "an identity
        // function with a side effect": it prints and hands the value straight
        // back, so `let y = dbg(compute()) + 1` reads as if the `dbg` were not
        // there. It had NO rule here at all, which did not make it untyped so
        // much as make it a UNIVERSAL CAST: the call's type was unconstrained,
        // so `let n: i64 = dbg("hello")` and `let s: String = dbg(42)` both
        // type-checked, the first binding a String into an `i64` slot and the
        // second segfaulting the compiled binary on the first read of a String
        // whose data pointer came from an integer. That is a soundness hole
        // reachable from safe code, and it is also why codegen could not lower
        // `dbg` — with no recorded type for the result there was nothing to
        // lower it to (`dbg("abc").len()` failed with "no handler for method
        // 'len'"). B-2026-08-23-16.
        //
        // Deliberately NO `Display` bound, unlike the console family above:
        // dbg renders through `Debug` (design.md § Debug trait names "`dbg(x)`
        // output" as its first consumer). Display is never required or used
        // in its place; a named type without `Debug` is refused under strict
        // check (B-2026-11-07-11).
        if let ExprKind::Identifier(name) = &callee.kind {
            if name == "dbg" && self.local_scope.lookup(name).is_none() {
                let ty = match args.len() {
                    // `dbg()` with no argument mirrors the interpreter, which
                    // evaluates to Unit rather than erroring.
                    0 => Type::Unit,
                    1 => {
                        let t = self.infer_expr(&args[0].value);
                        // B-2026-10-22-33: a function value has no `Debug`,
                        // so v2 has nothing to print for it.
                        if self.cli_lint_overrides.strict_core {
                            let mut peeled = resolve_type_var_top(&t, &self.env.substitutions);
                            while let Type::Ref(i) | Type::MutRef(i) = peeled {
                                peeled = *i;
                            }
                            let named = matches!(peeled, Type::Named { .. } | Type::Shared(_));
                            if named && !self.type_supports_debug(&peeled) {
                                // design.md §9 "Two traits, no fallback": a
                                // type with no `Debug` is refused, never
                                // printed through `Display` (B-2026-11-07-11).
                                let message = match self.secret_withheld_hint(&peeled, "Debug") {
                                    Some(hint) => {
                                        format!("dbg() argument must implement `Debug`: {hint}")
                                    }
                                    None => format!(
                                        "dbg() argument must implement `Debug`, and '{}' does \
                                         not; add `#[derive(Debug)]` to it (or to the type \
                                         argument that lacks it). dbg never falls back to \
                                         `Display` (design.md §9 Display and Debug)",
                                        type_display(&peeled)
                                    ),
                                };
                                self.type_error(
                                    message,
                                    args[0].value.span,
                                    TypeErrorKind::TraitBoundNotSatisfied,
                                );
                            } else if matches!(
                                peeled,
                                Type::Function { .. } | Type::OnceFunction { .. }
                            ) {
                                self.type_error(
                                    format!(
                                        "dbg() argument must implement Debug, but '{}' is a \
                                         function value, which has no Debug",
                                        type_display(&t)
                                    ),
                                    args[0].value.span,
                                    TypeErrorKind::TraitBoundNotSatisfied,
                                );
                            }
                        }
                        // Hand codegen the argument's static type: it renders
                        // the value through a synthesized `Debug` function and
                        // has no way to recover the type from the expression
                        // alone (B-2026-08-23-18).
                        self.dbg_arg_types
                            .insert(SpanKey::from_span(&args[0].value.span), t.clone());
                        t
                    }
                    _ => {
                        self.type_error(
                            format!("dbg() takes 0 or 1 argument(s), found {}", args.len()),
                            *span,
                            TypeErrorKind::WrongNumberOfArgs,
                        );
                        for arg in args {
                            self.infer_expr(&arg.value);
                        }
                        Type::Error
                    }
                };
                self.record_expr_type(span, &ty);
                return ty;
            }
        }

        // Look up parameter names for label validation
        let param_names: Option<Vec<Option<String>>> = match &callee.kind {
            ExprKind::Identifier(name) => self
                .env
                .functions
                .get(name)
                .map(|sig| sig.param_names.clone()),
            // B-2026-09-01-13 — resolve a two-segment path the same way
            // `callee_where_clause` does immediately below, and for the same
            // two reasons it documents. The bare-name lookup alone missed an
            // ASSOCIATED fn entirely (it lives in the impl table, not in
            // `env.functions`, under neither `f` nor `H.f`), so `param_names`
            // came back `None` and `validate_labels` was never called at all
            // — labels on a `Type.assoc_fn(..)` call were not merely
            // unchecked but IGNORED: `H.f(b: 3, a: 10)` bound positionally and
            // computed `a - b` as `3 - 10`, and `H.f(zz: 3, qq: 10)` — labels
            // naming no parameter of anything — was accepted in silence. The
            // bare spelling and the INSTANCE-method spelling both reject both.
            //
            // Impl table FIRST, never as a fallback, for the false positive
            // B-2026-08-22-11 records: the bare-name lookup keys on the last
            // segment alone, so `H.take(x)` would find an unrelated global
            // `mem.take` and validate this call's labels against THAT
            // function's parameter names.
            ExprKind::Path { segments, .. } => {
                let impl_sig = if segments.len() == 2 {
                    self.env.find_method(&segments[0], &[], &segments[1])
                } else {
                    None
                };
                match impl_sig {
                    Some(sig) => Some(sig.param_names.clone()),
                    None => segments.last().and_then(|name| {
                        self.env
                            .functions
                            .get(name)
                            .map(|sig| sig.param_names.clone())
                    }),
                }
            }
            _ => None,
        };

        // A `std.log` level call whose fields the rewrite left alone
        // (docs/library/log.md § Fields).
        if let ExprKind::Identifier(name) = &callee.kind {
            if args.len() > 1
                && self.log_level_fns.contains(name)
                && self.local_scope.lookup(name).is_none()
            {
                if let Some((msg, at)) = crate::log_calls::label_error(args) {
                    self.type_error(msg, at, TypeErrorKind::LabelMismatch);
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                    return Type::Unit;
                }
            }
        }

        // A function with named parameters (design.md § Named and default
        // parameters): the default fill already completed and ordered every
        // well-formed call, so one that reaches here unfilled is wrong, and
        // the label rules say how better than an argument count does.
        let named_key = match &callee.kind {
            ExprKind::Identifier(name) if self.local_scope.lookup(name).is_none() => {
                Some(name.clone())
            }
            ExprKind::Path { segments, .. } if segments.len() == 2 => {
                Some(format!("{}.{}", segments[0], segments[1]))
            }
            _ => None,
        };
        let named_info = named_key.and_then(|k| self.named_fns.get(&k));
        let named_diag = named_info
            .and_then(|info| crate::default_args::diagnose_named(args, info))
            .map(|(msg, at)| {
                let fix = crate::default_args::named_call_fix(args, named_info.unwrap());
                (msg, at, fix)
            });
        let named_reported = named_diag.is_some();
        if let Some((msg, at, fix)) = named_diag {
            let at = at.unwrap_or(*span);
            if !fix.is_empty() {
                self.error_fix_diffs.insert(SpanKey::from_span(&at), fix);
            }
            self.type_error(msg, at, TypeErrorKind::LabelMismatch);
        } else if let Some(ref names) = param_names {
            self.validate_labels(args, names, span);
        }

        // Const generics slice 3c: look up the callee's where-clause
        // so the regular generic-call dispatch can discharge
        // `ConstPredicate`s against inferred const-args. The
        // explicit-generic-args path (`infer_explicit_generic_args_call`)
        // already threads the where-clause; this branch covers the
        // type-inferred case (`f(arr)` where N is inferred from
        // `arr`'s type).
        // B-2026-09-02-47 — remember a two-segment path THE IMPL TABLE CLAIMS,
        // so the enclosing `impl[T: Bound]` block's own bounds can be
        // discharged once the arguments have been typed.
        //
        // `callee_where_clause` just below recovers the associated fn's OWN
        // bounds (B-2026-08-22-10 / 5514b6f). It cannot recover the impl
        // block's: measured on `impl[T: Copy] Pair[T] { fn twin(v: T) }`, the
        // recovered `FunctionSig` reports `generic_params = []` and
        // `where_clause = None` while its parameter type is `TypeParam("T")`
        // — the impl's parameter, which the signature does not declare. So the
        // two halves are recovered from two different tables, and only the
        // second needs the arguments.
        let assoc_impl_call: Option<(String, String)> = match &callee.kind {
            ExprKind::Path { segments, .. } if segments.len() == 2 => self
                .env
                .find_method(&segments[0], &[], &segments[1])
                .map(|_| (segments[0].clone(), segments[1].clone())),
            _ => None,
        };
        if let Some((t, m)) = &assoc_impl_call {
            self.check_cross_module_method_access(t, m, &callee.span);
        }

        // The free fn's own generic parameters, for a function-trait bound
        // that mentions one no parameter or return type does (`U` in
        // `fn map[U, F: MutFn(T) -> U](f: own F) -> M[F]`).
        let callee_generic_params: Option<Vec<String>> = match &callee.kind {
            ExprKind::Identifier(name) => self
                .env
                .functions
                .get(name)
                .map(|sig| sig.generic_params.clone()),
            // An associated fn's own parameters: a generic refinement's
            // synthetic `try_from` is generic in the alias's (B-2026-10-31-14).
            ExprKind::Path { segments, .. } if segments.len() == 2 => self
                .env
                .find_method(&segments[0], &[], &segments[1])
                .map(|sig| sig.generic_params.clone())
                .filter(|gp| !gp.is_empty()),
            _ => None,
        };
        let callee_where_clause: Option<WhereClause> = match &callee.kind {
            ExprKind::Identifier(name) => self
                .env
                .functions
                .get(name)
                .and_then(|sig| sig.where_clause.clone()),
            // A two-segment path is `Receiver.callee`, and the receiver half
            // decides which table holds the signature. Both orders here are
            // load-bearing, and each fixes a bug of OPPOSITE polarity.
            //
            // B-2026-08-22-10 (false NEGATIVE) — a STATIC/ASSOCIATED call
            // `Type.assoc_fn(args)` arrives here as a two-segment `Path`, and
            // an associated fn lives in the IMPL TABLE, not in `env.functions`
            // under either its bare name (`take`) or its dotted one
            // (`H.take`). Both `env.functions` lookups miss, so the clause
            // resolved to `None` and the call discharged NO bound of any class
            // — inline `[T: Marker]`, `where T: Marker` and `where I.Item = i64`
            // alike — while the free-function spelling in the same program was
            // correctly rejected. Inline param bounds are normalized into the
            // where clause at `FunctionSig` construction
            // (`normalize_bounds_into_where_clause`), which is why recovering
            // this one clause fixes all three spellings at once.
            //
            // B-2026-08-22-11 (false POSITIVE) — and the impl table must be
            // consulted FIRST, not as a fallback. The bare-name lookup keys on
            // the LAST segment alone, so `H.take(x)` found the unrelated
            // global `mem.take[T: Default]` and discharged ITS bound against
            // the argument: a valid program was rejected with
            // "`Marked` does not implement `Default`", naming a trait its
            // author never mentioned. Ordering impl-first makes the receiver
            // decide, and the bare-name lookup keeps working for the case it
            // was written for — a MODULE-qualified path like `mem.take(x)`,
            // where the receiver names no type and the impl lookup misses.
            //
            // Only `formal_generic_params` is still passed as `None` below,
            // and that is deliberate rather than an oversight: both of its
            // uses in `check_call_args_with_substitution_full` are gated on
            // `explicit_generic_args` being `Some`, which this path never
            // supplies (an explicit `H.take[i64](x)` routes through
            // `infer_explicit_generic_args_call` instead), and
            // `discharge_type_bounds` takes its param names from the
            // instantiated signature's `name_to_id` rather than from that
            // argument. Passing it here would change nothing.
            ExprKind::Path { segments, .. } => {
                // Resolve on WHETHER THE IMPL TABLE CLAIMS THE CALL, not on
                // whether the method it found happens to carry a clause. An
                // associated fn with no bounds at all must still shut the
                // bare-name fallback out — otherwise `H.take(x)` for a
                // clause-less `fn take` falls through and picks up the global
                // `mem.take[T: Default]` again, which is the same false
                // positive by a longer route.
                let impl_sig = if segments.len() == 2 {
                    self.env.find_method(&segments[0], &[], &segments[1])
                } else {
                    None
                };
                match impl_sig {
                    Some(sig) => sig.where_clause.clone(),
                    None => segments.last().and_then(|name| {
                        self.env
                            .functions
                            .get(name)
                            .and_then(|sig| sig.where_clause.clone())
                    }),
                }
            }
            _ => None,
        };

        // B-2026-08-17-26 — an IMMEDIATELY-INVOKED closure literal with
        // un-annotated params: `(|d| f(d, 1))(5)`, and the pipe spelling
        // `5 |> |d| f(d, 1)` that desugars to it.
        //
        // The call-site param solving further down (B-2026-07-12-20) already
        // solves such a param from the argument's type — but it runs AFTER the
        // closure BODY has been typed against the still-unsolved var, and the
        // body is where the error surfaces: `f(d, 1)` reports `expected 'i64',
        // found '?T0'`, and the substitution arrives too late to prevent it.
        // The param does get solved; the diagnostic was simply already written.
        //
        // This is why design.md's own escape hatch from the `_` rules — "wrap
        // in a closure — `data |> |d| f(d, d)`" — still did not compile once
        // the pipe accepted a closure right-hand side: every prescribed form is
        // un-annotated.
        //
        // Fixed by typing an ANNOTATED COPY of the closure, with each missing
        // annotation filled from the argument opposite it. That is exactly the
        // program the author would have written by hand, and the annotated
        // spelling already works end to end — so this borrows a working path
        // rather than adding an inference rule. Going through the `check_expr`
        // expectation instead does NOT work: it wants a concrete expected
        // RETURN type, and the only honest thing to put there is a fresh var,
        // which that path compares against the body's actual type rather than
        // solving ("expected '?T0', found 'i64'").
        //
        // The copy is typed at the ORIGINAL closure's span, so the resolved
        // `Fn` type lands in `expr_types` where codegen's `compile_closure`
        // reads it (B-2026-07-02-12) — the evaluators still see the author's
        // un-annotated AST and need that record to type its params.
        //
        // Narrow by construction: a closure literal, at matching arity, with
        // at least one missing annotation, and only when every argument types
        // to something concrete. Anything else falls through untouched.
        let annotated_callee: Option<Expr> = match &callee.kind {
            ExprKind::Closure {
                params: cparams,
                capture_mode,
                prefix_span,
                body,
            } if cparams.len() == args.len() && cparams.iter().any(|p| p.ty.is_none()) => {
                let arg_tys: Vec<Type> = args.iter().map(|a| self.infer_expr(&a.value)).collect();
                if arg_tys
                    .iter()
                    .all(|t| *t != Type::Error && !matches!(t, Type::TypeVar(_)))
                {
                    let filled: Vec<ClosureParam> = cparams
                        .iter()
                        .zip(arg_tys.iter())
                        .map(|(p, t)| ClosureParam {
                            pattern: p.pattern.clone(),
                            ty: p.ty.clone().or_else(|| {
                                // A string LITERAL argument types as `str`.
                                // Annotating the param `str` would then reject
                                // the body's ordinary `String` uses, so fill
                                // the owned type the literal coerces to — the
                                // annotation an author would write.
                                let t = if matches!(t, Type::Str) {
                                    Type::Named {
                                        name: "String".to_string(),
                                        args: Vec::new(),
                                    }
                                } else {
                                    t.clone()
                                };
                                Some(Self::type_to_type_expr(&t))
                            }),
                            span: p.span,
                            is_own: p.is_own,
                        })
                        .collect();
                    Some(Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span: callee.span,
                        kind: ExprKind::Closure {
                            params: filled,
                            capture_mode: *capture_mode,
                            prefix_span: *prefix_span,
                            body: body.clone(),
                        },
                    })
                } else {
                    None
                }
            }
            _ => None,
        };

        // B-2026-08-26-40 — a WRONG-ARITY call to a BUILTIN associated function
        // must not be reported as if the function did not exist.
        //
        // The builtin statics are recognized by special arms above, each guarded
        // on an exact `args.len()`. When the arity does not match, no arm fires
        // and the call falls through to `infer_expr(callee)` →
        // `resolve_path_type`, whose catch-all emits "no associated function
        // 'x' on type 'T'" — the SAME message a genuine typo produces. So
        // `String.with_capacity()` claimed the function was missing while
        // `String.with_capacity(8i64)` typechecked fine.
        //
        // That is a claim about EXISTENCE, and it points the user at the wrong
        // problem: the likely next move is to hunt for the right NAME — rename
        // the call, search the docs, file a "documented method missing" bug —
        // when the name was right and only the argument count was wrong. It
        // misleads a model reading the error just as badly, which is the
        // AI-first surface this compiler is built around.
        //
        // USER-DEFINED `impl` STATICS WERE NEVER AFFECTED: they resolve through
        // a real signature and already report "expected 2 argument(s), found 1".
        // Instance methods, builtin and user alike, were fine too. The defect is
        // specific to the builtin/baked-stdlib static path, which is why the fix
        // sits here rather than in the shared catch-all.
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2 {
                if let Some(expected) =
                    builtin_assoc_fn_arity_mismatch(&segments[0], &segments[1], args.len())
                {
                    let want = expected
                        .iter()
                        .map(|n| n.to_string())
                        .collect::<Vec<_>>()
                        .join(" or ");
                    // Report the name the USER WROTE. A fallible companion
                    // resolves through its base, and the old message leaked
                    // that: `Vec.try_with_capacity()` reported "no associated
                    // function 'with_capacity'" — a name absent from the source
                    // the user is staring at.
                    self.type_error(
                        format!(
                            "associated function '{}.{}' expects {} argument(s), found {}",
                            segments[0],
                            segments[1],
                            want,
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    return Type::Error;
                }
            }
        }

        // B-2026-09-14-3: `Col.A(3)` is the legal construction form of a
        // tuple-shaped variant, and it resolves through the very same
        // `resolve_path_type` arm that answers the ILLEGAL value form
        // `let g = Col.A`. Mark the callee so that arm can tell them apart —
        // see `infer_expr`, which passes the marker to a `Path` node only.
        self.variant_ctor_in_callee = true;
        self.fn_item_in_callee = true;
        let mut callee_ty = self.infer_expr(annotated_callee.as_ref().unwrap_or(callee));
        self.variant_ctor_in_callee = false;
        self.fn_item_in_callee = false;
        // A closure called where it is written, whose body's last call left a
        // parameter open (`(|v| v.iter().collect())(a)`, `collect`'s `C`):
        // the call's context decides it, as for a `let`-bound closure
        // (B-2026-11-10-18).
        if let ExprKind::Closure { body, .. } = &callee.kind {
            callee_ty = self.open_called_closure_result(callee_ty, body, span);
            self.record_node_type(callee.id, &callee_ty);
        }
        // A value whose type is a type parameter with a function-trait bound
        // (`f: F` with `F: MutFn(T) -> U`) is called with the bound's
        // signature.
        let peeled = match &callee_ty {
            Type::Ref(t) | Type::MutRef(t) => (**t).clone(),
            t => t.clone(),
        };
        if let Some(p) = self.type_param_name(&peeled).cloned() {
            if let Some(f) = self.enclosing_fn_bound(&p) {
                callee_ty = f;
            }
        }
        // A stored function value is called through a `ref` (design.md
        // § Function values): `for f in fs.iter() { f(10) }`
        // (B-2026-10-14-61).
        if (self.library_methods_from_source || self.cli_lint_overrides.strict_core)
            && matches!(&callee_ty, Type::Ref(_) | Type::MutRef(_))
            && matches!(peeled, Type::Function { .. } | Type::OnceFunction { .. })
        {
            callee_ty = peeled;
        }

        // Closure-VALUE call through a non-identifier callee — a struct field
        // `(h.f)(x)`, a Vec/array index `v[i](x)`, a tuple index `(t.0)(x)`,
        // etc. The parser gives the callee, the `Call`, and the root atom one
        // shared span, and `infer_expr(callee)` above recorded the callee's
        // `Fn` type at that span in `expr_types` — but the call's *result* type
        // is about to overwrite it there. Stash the callee signature in a
        // dedicated map (codegen recovers the env-first indirect-call ABI from
        // it, B-2026-06-22-4). Identifier / `Path` callees are excluded: a
        // named closure binding is dispatched via `closure_fn_types` and a free
        // fn / assoc fn is a direct call — neither needs this.
        if matches!(
            &callee_ty,
            Type::Function { .. } | Type::OnceFunction { .. }
        ) && !matches!(
            &callee.kind,
            ExprKind::Identifier(_) | ExprKind::Path { .. }
        ) {
            self.fn_value_callee_types.insert(
                SpanKey::from_span(&callee.span),
                Self::type_to_type_expr(&callee_ty),
            );
        }

        if let (Type::Function { params, .. } | Type::OnceFunction { params, .. }, Some(first)) =
            (&callee_ty, args.first())
        {
            if !matches!(&callee.kind, ExprKind::Path { .. }) {
                self.fn_value_param_types
                    .insert(SpanKey::from_span(&first.value.span), params.clone());
            }
        }

        match &callee_ty {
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
                if args.len() != params.len() && named_reported {
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                    return *return_type.clone();
                }
                if args.len() != params.len() {
                    // Phrase the expectation as a range when the callee is an
                    // unshadowed free fn with defaulted params — the call-site
                    // fill (B-2026-08-17-19) already completed every fillable
                    // call, so reaching here means a required argument is
                    // missing (or there are too many).
                    let defaulted_fn = match &callee.kind {
                        ExprKind::Identifier(name) if self.local_scope.lookup(name).is_none() => {
                            Some(name.as_str())
                        }
                        _ => None,
                    };
                    self.type_error(
                        self.arity_error_message(params.len(), args.len(), defaulted_fn)
                            + &spread_note(args),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    // Still type-check the args we have
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                    return *return_type.clone();
                }
                // Call-site-driven closure param inference (B-2026-07-12-20): a
                // param still an unsolved inference var — an un-annotated closure
                // param with no body constraint to fix it, e.g. `let id = |x| x`
                // — is solved from this monomorphic call's argument type.
                // Closures are monomorphic, so one call fixes the var (a later
                // call with a different type then mismatches, as intended).
                // Only the arg opposite a var param is inferred here (the rare
                // case); concrete params fall straight through to the normal
                // arg-check below. For the identity closure the return shares the
                // param's var, so solving the param also resolves the return. The
                // closure literal's RECORDED type (`expr_types`) is resolved
                // separately in `finalize_closure_expr_types` so codegen's
                // `fn_value_typed_exprs` sees the solved param.
                // A literal argument keeps its open variable, which the param
                // then shares, so a later use in the body fixes both and the
                // default comes only at the end of the body (design.md §8
                // Type variables; review-thread ruling 2026-11-24,
                // B-2026-11-24-15). Before, the literal was settled to `i64`
                // here, and `let y: i32 = f(2)` was a narrowing.
                for (param, arg) in params.iter().zip(args.iter()) {
                    let param_top = match param {
                        Type::TypeVar(pid) => {
                            resolve_var_compressing(*pid, &mut self.env.substitutions)
                        }
                        _ => resolve_type_var_top(param, &self.env.substitutions),
                    };
                    if let Type::TypeVar(id) = param_top {
                        if super::inference::literal_var_kind(id).is_some() {
                            continue;
                        }
                        if Self::is_number_literal_tree(&arg.value) {
                            let arg_ty = self.infer_expr_open(&arg.value);
                            if let Some((lit, _)) = self.unbound_literal_var(&arg_ty) {
                                self.env.substitutions.insert(id, Type::TypeVar(lit));
                                continue;
                            }
                            if arg_ty != Type::Error && !matches!(arg_ty, Type::TypeVar(_)) {
                                self.env.substitutions.insert(id, arg_ty);
                            }
                            continue;
                        }
                        let arg_ty = self.infer_expr(&arg.value);
                        if arg_ty != Type::Error && !matches!(arg_ty, Type::TypeVar(_)) {
                            self.env.substitutions.insert(id, arg_ty);
                        }
                    }
                }
                let params: Vec<Type> = params
                    .iter()
                    .map(|p| resolve_type_var_top(p, &self.env.substitutions))
                    .collect();
                let return_type =
                    resolve_type_var_top(return_type.as_ref(), &self.env.substitutions);
                let key = match &callee.kind {
                    ExprKind::Identifier(name) if self.local_scope.lookup(name).is_none() => {
                        Some(name.clone())
                    }
                    ExprKind::Path { segments, .. } => Some(segments.join(".")),
                    _ => None,
                };
                self.call_borrowed_fn_params = key
                    .as_deref()
                    .map(|k| self.d5_borrowed_fn_params(k))
                    .unwrap_or_default();
                self.call_mut_fn_params = key
                    .as_deref()
                    .map(|k| self.mut_fn_params(k))
                    .unwrap_or_default();
                // No receiver of its own: an enclosing method call's
                // substitution is not this call's (see the free-function
                // path above).
                let saved_receiver = self.call_bound_receiver_subs.take();
                let ret = self.check_call_args_with_substitution_full(
                    args,
                    &params,
                    &return_type,
                    span,
                    /* apply_call_site_marker = */ true,
                    None,
                    callee_generic_params.as_deref(),
                    callee_where_clause.as_ref(),
                    span,
                );
                self.call_bound_receiver_subs = saved_receiver;
                // B-2026-09-02-47 — discharge the IMPL BLOCK's bounds. Runs
                // AFTER the line above, because that is what types the
                // arguments, and the impl's type arguments are recoverable
                // only from them.
                self.discharge_assoc_impl_bounds(assoc_impl_call.as_ref(), args, &ret, span);
                ret
            }
            Type::Error => {
                // A resolved module has no value type. The silent Error
                // fallback is appropriate for an unresolved name, but a
                // direct module call (e.g. `fs(1)` after a misspelling fix)
                // needs its own diagnostic before MIR lowering.
                if let ExprKind::Identifier(name) = &callee.kind {
                    let is_module = self
                        .resolve_result
                        .resolutions
                        .get(&SpanKey::from_span(&callee.span))
                        .is_some_and(|id| {
                            matches!(
                                self.resolve_result.symbol_table.get_symbol(*id).kind,
                                crate::resolver::SymbolKind::Module
                            )
                        });
                    if is_module {
                        self.type_error(
                            format!("module '{name}' is not callable; call a function in it"),
                            callee.span,
                            TypeErrorKind::NotCallable,
                        );
                    }
                }
                for arg in args {
                    self.infer_expr(&arg.value);
                }
                Type::Error
            }
            _ => {
                self.type_error(
                    format!("type '{}' is not callable", type_display(&callee_ty)),
                    *span,
                    TypeErrorKind::NotCallable,
                );
                for arg in args {
                    self.infer_expr(&arg.value);
                }
                Type::Error
            }
        }
    }

    // ── Call-Site Mutation Marker (design.md Part 1½) ────────────

    /// Whether the program itself (not the appended library) declares a
    /// top-level `fn name`. A program's own function shadows a prelude name
    /// (design.md § The prelude), the builtin intercepts included
    /// (B-2026-10-23-10). Not in a library body at `at`, whose builtin
    /// calls are the compiler's whatever the program declares
    /// (B-2026-10-27-29).
    pub(super) fn program_defines_fn(&self, name: &str, at: &Span) -> bool {
        let library = self.program.library_start.unwrap_or(usize::MAX);
        if at.offset >= library || self.current_fn_stdlib_origin {
            return false;
        }
        self.program.items.iter().any(
            |item| matches!(item, Item::Function(f) if f.name == name && f.span.offset < library),
        )
    }

    /// Enforces the 1A call-site rule:
    ///   - Fresh binding to `mut ref T` / `mut Slice[T]` param → marker required.
    ///   - Forwarded mut-ref argument → marker not required (accept either).
    ///   - Owned / `ref T` param → marker rejected.
    ///
    /// "Forwarded" is classified by the place-expression root (or the argument's
    /// own type if it is already a mut-ref / mut-slice value — covers nested
    /// mut-ref returns like `other(wrap(mut v))`).
    pub(super) fn check_call_site_marker(&mut self, arg: &CallArg, param_ty: &Type, arg_ty: &Type) {
        let param_is_mutating = matches!(param_ty, Type::MutRef(_))
            || matches!(param_ty, Type::Slice { mutable: true, .. });

        if !param_is_mutating {
            if arg.mut_marker {
                let message = format!(
                    "`mut` marker is not legal here — parameter expects `{}` \
                     (not a mutable borrow). Remove `mut`.",
                    type_display(param_ty)
                );
                // B-2026-08-10-2, the sibling the row asked to enumerate: this
                // arm prescribes the identical single-token deletion and had
                // the identical gap.
                self.emit_marker_deletion(arg, message);
            }
            return;
        }

        let forwarded = self.is_arg_forwarded(&arg.value, arg_ty);

        // v1 (design.md § Call-site `mut` markers): every argument to a
        // mutating parameter is marked, whatever its root, so a marker on a
        // forwarded `mut ref` is the spelling, not a redundancy
        // (B-2026-10-14-25). No backend reads the marker (each lowers the
        // argument by the parameter's mode), so every pipeline takes it.
        if arg.mut_marker && forwarded {
            return;
        }

        // The v1 rule is checked where the core rules are: `karac check`
        // and `karac fix` (strict), whose fix-it adds the marker. Every MIR
        // front end checks it in the program's own code, so a program `check`
        // refuses for it does not run on `__mir-run` (B-2026-10-21-77); the
        // library text appended after it is not held to a rule `check` never
        // applies to it.
        let in_program = arg.value.span.offset < self.program.library_start.unwrap_or(usize::MAX);
        if !arg.mut_marker
            && (!forwarded
                || self.cli_lint_overrides.strict_core
                || (self.library_methods_from_source && in_program))
        {
            let message = if forwarded {
                format!(
                    "parameter expects `{}`; every argument to a mutating parameter \
                     is marked, a `mut ref` binding's included (design.md § Call-site \
                     `mut` markers). Write `mut <expr>`.",
                    type_display(param_ty)
                )
            } else {
                // Names the argument as written, as design.md's own example
                // message does, rather than a placeholder.
                format!(
                    "parameter expects `{}`; an argument to a mutating parameter \
                     carries a `mut` marker (design.md § Call-site `mut` markers). \
                     Write `mut {}`.",
                    type_display(param_ty),
                    crate::formatter::render_expr_one_line(&arg.value)
                )
            };
            // B-2026-08-17-30 — this diagnostic names its own repair in
            // imperative form ("Write `mut <expr>`.") and used to ship without
            // an edit, so `karac fix` answered "no fixable diagnostics" to a
            // message that had just spelled out the fix. Its exact inverse,
            // E0219 ("drop the `mut` marker"), carried one all along: adjacent
            // codes, the same marker, opposite directions, and only the
            // deletion was machine-applicable.
            //
            // Safe to apply where B-2026-08-17-11's E0200 was not: that one's
            // suggested repair was the UNSAFE direction, so an edit would have
            // auto-applied a trapping fix. Here there is exactly one repair,
            // no direction to choose, and no alternative that compiles.
            //
            // INSERTED AT THE ARGUMENT EXPRESSION, not at `arg.span` — the
            // same distinction `emit_marker_deletion` records below.
            // `CallArg::span` starts at the LABEL in `f(name: x)`, so an
            // insertion there would produce `f(mut name: x)`, which does not
            // parse. `arg.value.span` is the expression itself in both the
            // labeled and unlabeled shapes.
            let mut edit_span = arg.value.span;
            edit_span.length = 0;
            self.type_error_with_fix_it(
                message,
                arg.span,
                TypeErrorKind::MissingMutMarker,
                FixIt {
                    span: edit_span,
                    replacement: "mut ".to_string(),
                },
            );
        }
    }

    /// A binding handed where a raw pointer to its own type is wanted:
    /// Rust's `f(&mut out)` for a C out-parameter, which the `&` fix leaves
    /// as `f(mut out)`. The argument is the place's address, `ptr.mut(out)`
    /// (`ptr.const(x)` for a `*const`), and the fix writes it so (design.md
    /// § Raw pointers; example:litesql). `Some(param)` when it reported.
    pub(super) fn address_of_place_arg(&mut self, arg: &CallArg, param_ty: &Type) -> Option<Type> {
        let Type::Pointer { is_mut, inner } = param_ty else {
            return None;
        };
        let ExprKind::Identifier(name) = &arg.value.kind else {
            return None;
        };
        let found = self
            .local_scope
            .lookup(name)
            .map(|t| self.resolved_now(t))?;
        if found != **inner {
            return None;
        }
        let form = if *is_mut { "ptr.mut" } else { "ptr.const" };
        let from = arg
            .mut_marker_span
            .as_ref()
            .map_or(arg.value.span.offset, |m| {
                m.offset.min(arg.value.span.offset)
            });
        let end = arg.value.span.offset + arg.value.span.length;
        let span = Span {
            offset: from,
            length: end - from,
            ..arg.value.span
        };
        self.type_error_with_fix_it(
            format!(
                "expected '{}', found '{}': a pointer to `{name}` is its address, \
                 `{form}({name})`",
                type_display(param_ty),
                type_display(&found),
            ),
            arg.value.span,
            TypeErrorKind::TypeMismatch,
            FixIt {
                span,
                replacement: format!("{form}({name})"),
            },
        );
        Some(param_ty.clone())
    }

    /// Report an illegal call-site `mut` marker, carrying the machine-applicable
    /// deletion when the marker's source span is on record — B-2026-08-10-2.
    ///
    /// The edit spans the keyword AND the whitespace up to the argument
    /// expression, matching the call-site `ref` deletion (B-2026-08-05-12): a
    /// bare token-span delete leaves `f( carry)`, which is valid but makes
    /// `karac fix` output that wants a formatting pass afterwards — and a fix
    /// people have to tidy up is a fix they stop running.
    ///
    /// Falls back to the marker's own span when the expression does not start
    /// after it, and emits no edit at all when there is no marker span (every
    /// synthesized `CallArg` — desugaring, lowering, codegen call synthesis —
    /// where deleting source bytes would be meaningless). The diagnostic itself
    /// is unchanged in either case: prose first, edit only when it is exact.
    ///
    /// The marker span is read from the AST rather than derived by subtracting
    /// `arg.span.offset` from `arg.value.span.offset`. That subtraction is
    /// cheaper — it needs no new field, so none of `CallArg`'s ~50 construction
    /// sites move — but it is only correct for an UNLABELED argument:
    /// `CallArg::span` starts at the label in `f(name: mut x)`, so the same
    /// gap spans `name: mut ` and the edit would delete the label too. Deriving
    /// it that way therefore has to exclude labeled arguments and leave them
    /// with prose alone. Recording where the token actually was removes the
    /// exclusion instead of pinning it, which is the difference between a fix
    /// that covers the feature and one that covers the reported shape.
    fn emit_marker_deletion(&mut self, arg: &CallArg, message: String) {
        let Some(mut_span) = arg.mut_marker_span.as_ref() else {
            self.type_error(message, arg.span, TypeErrorKind::InvalidMutMarker);
            return;
        };
        let end = if arg.value.span.offset > mut_span.offset {
            arg.value.span.offset
        } else {
            mut_span.offset + mut_span.length
        };
        let mut edit_span = *mut_span;
        edit_span.length = end - mut_span.offset;
        self.type_error_with_fix_it(
            message,
            arg.span,
            TypeErrorKind::InvalidMutMarker,
            FixIt {
                span: edit_span,
                replacement: String::new(),
            },
        );
    }

    /// An argument is *forwarded* (already a mut-ref handed to this call) if:
    ///   (A) its own inferred type is `mut ref T` / `mut Slice[T]`, or
    ///   (B) it is a place expression whose root binding is typed
    ///       `mut ref T` / `mut Slice[T]` in the current scope.
    /// Otherwise the argument is *fresh* (owned local, temporary, literal,
    /// non-mut-ref call return, etc.).
    fn is_arg_forwarded(&self, expr: &Expr, arg_ty: &Type) -> bool {
        // B-2026-08-20-38 — a RANGE INDEX is never forwarded by (A). Its
        // `mut Slice[T]` type is minted at this very call boundary, by the
        // range-index arm of `infer_expr` reading the parameter it is being
        // passed to; the borrow is taken HERE, so the argument is fresh and the
        // marker rule applies to it exactly as it does to a bare `mut v`.
        //
        // Without this, (A) would read the type the upgrade just produced and
        // conclude the argument arrived already-mutable — inverting the rule
        // the spec line depends on: `sort_in_place(mut v[1..4])` was told
        // "this argument is already a mut-ref; drop the `mut` marker", and
        // dropping it made the sub-range read-only again.
        //
        // (B) below still speaks for a genuinely forwarded sub-range: it walks
        // through `Index` to the place root, so `s[1..2]` over a
        // `mut Slice[T]` binding forwards without a marker, as it should.
        let is_range_index = matches!(
            &expr.kind,
            ExprKind::Index { index, .. } if matches!(index.kind, ExprKind::Range { .. })
        );
        // (A) Argument's own type is already mut-ref / mut-slice.
        if !is_range_index
            && (matches!(arg_ty, Type::MutRef(_))
                || matches!(arg_ty, Type::Slice { mutable: true, .. }))
        {
            return true;
        }
        // (B) Place-expression root is a mut-ref / mut-slice binding.
        self.place_root_is_mut_borrow(expr)
    }

    fn place_root_is_mut_borrow(&self, expr: &Expr) -> bool {
        let mut e = expr;
        loop {
            match &e.kind {
                ExprKind::Identifier(name) => {
                    return matches!(
                        self.local_scope.lookup(name),
                        Some(Type::MutRef(_)) | Some(Type::Slice { mutable: true, .. })
                    );
                }
                ExprKind::SelfValue => {
                    return matches!(
                        self.local_scope.lookup("self"),
                        Some(Type::MutRef(_)) | Some(Type::Slice { mutable: true, .. })
                    );
                }
                ExprKind::FieldAccess { object, .. } => e = object,
                ExprKind::TupleIndex { object, .. } => e = object,
                ExprKind::Index { object, .. } => e = object,
                // Non-place expressions: literal, call, block, binop, etc.
                _ => return false,
            }
        }
    }

    /// `Tensor.from(nested array literal)` — phase-11 Tensor literal
    /// constructor. Dims come from the literal's *syntactic* nesting
    /// (leftmost spine establishes the rank; every sibling level is
    /// checked against it — raggedness is a compile error), the element
    /// type from the first leaf (remaining leaves are checked against
    /// it). Produces a fully concrete `Tensor[T, [d0, d1, ...]]`, so an
    /// annotated binding gets `E_SHAPE` agreement for free via
    /// `check_assignable`. Leaf array literals are always structure,
    /// never data — runtime-shaped data goes through `Tensor.zeros` /
    /// `Tensor.full` + indexed writes. Interpreter twin (same
    /// syntax-walk, since runtime `Value`s can't distinguish a nested
    /// row from a leaf `Vec`): `eval_tensor_from` in
    /// `src/interpreter/method_call_tensor.rs`.
    fn infer_tensor_from(&mut self, args: &[CallArg], span: &Span) -> Type {
        if args.len() != 1 {
            self.type_error(
                format!(
                    "Tensor.from takes exactly 1 argument (a nested array literal), found {}",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for arg in args {
                self.infer_expr(&arg.value);
            }
            return Type::Error;
        }
        let data = &args[0].value;
        if !matches!(data.kind, ExprKind::ArrayLiteral(_)) {
            self.type_error(
                "Tensor.from requires an array-literal argument — dims are inferred \
                 from the literal's nesting (`Tensor.from([[1.0, 2.0], [3.0, 4.0]])`); \
                 for runtime-shaped data use `Tensor.zeros(dims)` / `Tensor.full(dims, \
                 value)` plus indexed writes"
                    .to_string(),
                data.span,
                TypeErrorKind::TypeMismatch,
            );
            self.infer_expr(data);
            return Type::Error;
        }
        let mut dims: Vec<i64> = Vec::new();
        let mut leaves: Vec<&Expr> = Vec::new();
        if let Err((msg, err_span)) = collect_tensor_literal(data, 0, &mut dims, &mut leaves) {
            self.type_error(msg, err_span, TypeErrorKind::TypeMismatch);
            return Type::Error;
        }
        // `leaves` is non-empty by construction — empty levels error in
        // the walk above.
        // B-2026-08-05-26 — adopt the element type from the EXPECTATION when
        // there is one. Unsuffixed float literals default to `f64`, so
        // `let x: Tensor[f32, [3]] = Tensor.from([1.0, 2.0, 3.0])` inferred
        // `Tensor[f64, [3]]` purely from the first leaf and never consulted the
        // annotation — which was invisible only because generic args used to be
        // permissive about numeric width, and became a hard rejection once
        // B-2026-08-05-19 made them layout-invariant. Writing `1.0f32` always
        // worked, which is the tell that this is literal adoption and not
        // tensor arithmetic (the binop propagates the tensor's own element type
        // correctly — the original diagnosis on this row blamed the wrong site).
        //
        // The expectation is published by `check_expr` for a path-callee call,
        // which `Tensor.from` is. Peeked rather than taken: this intercept
        // returns before the generic-call path that would consume it.
        //
        // B-2026-08-08-7 — peel a `ref` / `mut ref` wrapper off the expectation
        // first. At an ARGUMENT position the published expectation is the
        // formal param's type verbatim, so a `ref Tensor[f32, [?]]` param
        // published `Ref(Tensor[..])`, the `Named { "Tensor" }` arm missed, and
        // the leaves fell back to their own default — `Tensor.from([1.0, 2.0])`
        // minted `f64` and was then rejected against the `f32` slot. The owned
        // spelling of the same param (`v: Tensor[f32, [?]]`) always worked,
        // which is the tell that the borrow wrapper is the whole difference and
        // not anything about the literal. `Tensor.from` returns a VALUE, so a
        // `ref T` expectation on it can only mean "produce a T"; peeling is
        // sound here for the same reason `contextual_scalar_collection_type`
        // peels it for a collection literal. Found via the three `#[ignore]`d
        // autograd/fresh-temp ASAN fixtures, whose leaf inputs are inline
        // `Tensor.from([…])` args to `ref Tensor` params.
        let expected_elem = self
            .pending_expected_call_return
            .as_ref()
            .filter(|(key, _)| *key == SpanKey::from_span(span))
            .map(|(_, t)| match t {
                Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
                other => other,
            })
            .and_then(|t| match t {
                Type::Named { name, args } if name == "Tensor" && args.len() == 2 => {
                    Some(args[0].clone())
                }
                _ => None,
            })
            .filter(|e| matches!(e, Type::Int(_) | Type::UInt(_) | Type::Float(_)));
        let elem_ty = match expected_elem {
            Some(e) => {
                // Every leaf is CHECKED against the expected element, so each
                // literal adopts it and a genuinely wrong leaf still errors.
                for leaf in &leaves {
                    self.check_expr(leaf, &e);
                }
                e
            }
            None => {
                let inferred = self.infer_expr(leaves[0]);
                for leaf in &leaves[1..] {
                    self.check_expr(leaf, &inferred);
                }
                inferred
            }
        };
        let ty = Type::Named {
            name: "Tensor".to_string(),
            args: vec![
                elem_ty,
                Type::Shape(
                    dims.iter()
                        .map(|&d| DimArg::Const(ConstArg::Literal(d)))
                        .collect(),
                ),
            ],
        };
        self.record_expr_type(span, &ty);
        ty
    }

    /// `Stats.<method>(xs, …)` — the S5 element-kind-aware typing of the
    /// `std.stats` free functions (see the intercept in [`Self::infer_call`]
    /// for the rationale). The result table by element kind:
    ///
    /// | method | `Slice[f64]` | `Slice[i64]` |
    /// |---|---|---|
    /// | `sum` / `prod` | `f64` | `i64` (element-typed) |
    /// | `mean`/`variance`/`stddev`/`median`/`percentile` | `f64` | `f64` (promotes) |
    /// | `min` / `max` | `Option[f64]` | `Option[i64]` |
    /// | `argmin` / `argmax` | `Option[i64]` | `Option[i64]` |
    /// | `sort` | `Vec[f64]` | `Vec[i64]` |
    /// | `argsort` | `Vec[i64]` | `Vec[i64]` |
    ///
    /// Any other element kind (`i32`/`u8`/`f32`/…) is a hard error: the
    /// interpreter evaluates ints at i64 and floats at f64, so a narrower
    /// element can't be width-faithful on both surfaces until the
    /// interpreter width-laxity class (B-2026-07-01-3) is resolved — and
    /// before this intercept those calls silently produced denormal garbage
    /// under `karac build`. The chosen kind is recorded in
    /// `stats_elem_types` at the call span for codegen.
    fn infer_stats_call(&mut self, method: &str, args: &[CallArg], span: &Span) -> Type {
        use super::types::FloatSize;
        let f64_t = Type::Float(FloatSize::F64);
        let i64_t = Type::Int(IntSize::I64);
        let opt = |t: Type| Type::Named {
            name: "Option".to_string(),
            args: vec![t],
        };
        let vec_of = |t: Type| Type::Named {
            name: "Vec".to_string(),
            args: vec![t],
        };

        // Arity: `percentile(xs, p)` is binary; everything else is unary.
        let nargs = if method == "percentile" { 2 } else { 1 };
        if args.len() != nargs {
            self.type_error(
                format!(
                    "Stats.{method} expects {nargs} argument(s), got {}",
                    args.len()
                ),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
            for arg in args {
                self.infer_expr(&arg.value);
            }
            return Type::Error;
        }

        let arg_ty = self.infer_expr(&args[0].value);
        // Unwrap a borrow; extract the element from Vec / Slice / Array.
        let core = match &arg_ty {
            Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
            other => other,
        };
        let elem = match core {
            Type::Named { name, args } if name == "Vec" && args.len() == 1 => Some(&args[0]),
            Type::Slice { element, .. } => Some(element.as_ref()),
            Type::Array { element, .. } => Some(element.as_ref()),
            _ => None,
        };
        let is_int = match elem {
            Some(Type::Int(IntSize::I64)) => true,
            Some(Type::Float(FloatSize::F64)) => false,
            // An unresolved element (`vec![]` pending inference) keeps the
            // pre-S5 posture: the f64 signature.
            Some(Type::TypeVar(_)) | Some(Type::Error) => false,
            Some(other_elem) => {
                self.type_error(
                    format!(
                        "Stats.{method} supports f64 and i64 slice elements, found \
                         '{}' — convert the elements to f64 or i64 first",
                        type_display(other_elem)
                    ),
                    args[0].value.span,
                    TypeErrorKind::TypeMismatch,
                );
                for arg in args.iter().skip(1) {
                    self.infer_expr(&arg.value);
                }
                return Type::Error;
            }
            None => {
                if arg_ty != Type::Error {
                    self.type_error(
                        format!(
                            "Stats.{method} expects a Slice[f64] or Slice[i64] argument, \
                             found '{}'",
                            type_display(&arg_ty)
                        ),
                        args[0].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
                for arg in args.iter().skip(1) {
                    self.infer_expr(&arg.value);
                }
                return Type::Error;
            }
        };

        // `percentile(xs, p)` — `p` is an f64 in [0, 100] (range checked at
        // runtime); an int literal coerces.
        if method == "percentile" {
            let p_ty = self.infer_expr(&args[1].value);
            self.check_assignable(&f64_t, &p_ty, args[1].value.span);
        }

        // Record the element kind for codegen (the reduction's LLVM element
        // type — the buffer would otherwise be read as f64 regardless).
        let elem_te = Self::type_to_type_expr(if is_int { &i64_t } else { &f64_t });
        self.stats_elem_types
            .insert(SpanKey(span.offset, span.length), elem_te);

        let ty = match method {
            "sum" | "prod" => {
                if is_int {
                    i64_t
                } else {
                    f64_t
                }
            }
            "mean" | "variance" | "stddev" | "median" | "percentile" => f64_t,
            "min" | "max" => opt(if is_int { i64_t } else { f64_t }),
            "argmin" | "argmax" => opt(i64_t),
            "sort" => vec_of(if is_int { i64_t } else { f64_t }),
            "argsort" => vec_of(i64_t),
            _ => unreachable!("infer_stats_call gate lists exactly the Stats methods"),
        };
        self.record_expr_type(span, &ty);
        ty
    }
}

/// Classify an `Atomic[T]` inner type for atomic eligibility. Returns
/// `Some(human-readable kind)` when `T` is a *definitively concrete*
/// non-eligible type (so the caller can reject with a clear message), and
/// `None` when `T` is eligible (`bool`, `i32`, `i64`, `u32`, `u64`, per
/// library/concurrency.md § Atomics) OR when `T` is not yet pinned down —
/// an unresolved inference var, a generic type parameter, an opaque
/// existential / associated-type projection, or an error type. Deferring
/// the uncertain cases keeps the guard from false-positiving inside a
/// generic body (`fn f[T](x: T) { Atomic.new(x) }`); a truly-bad
/// monomorphization is still caught downstream by codegen.
pub(super) fn atomic_ineligible_inner_kind(ty: &Type) -> Option<&'static str> {
    use super::types::{IntSize, UIntSize};
    match ty {
        // Eligible — library/concurrency.md § Atomics: `bool`, `i32`, `i64`,
        // `u32` and `u64` (B-2026-11-07-21).
        Type::Int(IntSize::I32 | IntSize::I64)
        | Type::UInt(UIntSize::U32 | UIntSize::U64)
        | Type::Bool => None,
        Type::Int(IntSize::I128) | Type::UInt(UIntSize::U128) => Some("a 128-bit integer"),
        Type::Int(_) | Type::UInt(_) => Some("an integer of this width"),
        // design.md §11: the language makes no thread-safety claim about a
        // raw pointer; its data is transferred, not shared.
        Type::Pointer { .. } => Some("a raw pointer"),
        // Not-yet-known — defer, do not reject.
        Type::TypeVar(_)
        | Type::TypeParam(_)
        | Type::Error
        | Type::AssocProjection { .. }
        | Type::Existential { .. } => None,
        // Concrete but ineligible — name the shape for the diagnostic.
        Type::Float(_) => Some("a floating-point type"),
        Type::Char => Some("`char`"),
        Type::Str => Some("a string type"),
        Type::Tuple(_) => Some("a tuple"),
        Type::Array { .. } => Some("an array"),
        Type::Vector { .. } => Some("a SIMD vector"),
        Type::Slice { .. } => Some("a slice"),
        Type::Shared(_) => Some("a shared struct"),
        Type::Rc(_) => Some("an `Rc[T]`"),
        Type::Arc(_) => Some("an `Arc[T]`"),
        Type::Function { .. } | Type::OnceFunction { .. } => Some("a function type"),
        Type::Ref(_) | Type::MutRef(_) => Some("a reference type"),
        Type::Weak(_) => Some("a `weak` reference"),
        Type::Named { name, .. } if name == "String" => Some("a string type"),
        // Any other concrete named type (a plain struct / enum) is ineligible.
        Type::Named { .. } => Some("a struct or enum type"),
        // Unit / Never / shape-kinded and any future variant — reject by
        // default (the safe direction: a new eligible type must be added to
        // the eligible arm above explicitly, never silently allowed here).
        _ => Some("this type"),
    }
}

/// Recursive walk for `Tensor.from`'s literal argument. The leftmost
/// spine *establishes* `dims` (first visit at each depth pushes its
/// length); every other visit *checks* against the established entry —
/// length mismatch or nesting-depth mismatch is raggedness. Leaf
/// expressions (non-array-literal elements) are collected in C-order;
/// the caller infers their types. Errors carry the user-facing message
/// plus the offending sub-literal's span.
fn collect_tensor_literal<'e>(
    expr: &'e Expr,
    depth: usize,
    dims: &mut Vec<i64>,
    leaves: &mut Vec<&'e Expr>,
) -> Result<(), (String, Span)> {
    let ExprKind::ArrayLiteral(elements) = &expr.kind else {
        // Reached only on a depth mismatch where an established deeper
        // dim expects nesting but this element is a scalar expression.
        return Err((
            format!(
                "ragged tensor literal: expected a nested level at depth {} \
                 (rank established as {} by the first element), found a scalar",
                depth,
                dims.len()
            ),
            expr.span,
        ));
    };
    if elements.is_empty() {
        return Err((
            "cannot infer tensor dims from an empty literal level — \
             zero-size tensors go through `Tensor.zeros(dims)`"
                .to_string(),
            expr.span,
        ));
    }
    let len = elements.len() as i64;
    let first_visit = dims.len() == depth;
    if first_visit {
        dims.push(len);
    } else if dims[depth] != len {
        return Err((
            format!(
                "ragged tensor literal: level at depth {} has {} element(s), expected {}",
                depth, len, dims[depth]
            ),
            expr.span,
        ));
    }
    let nested = if first_visit {
        // Establishing visit — nesting is whatever the elements say,
        // but mixing scalars and arrays in one level is ragged.
        let any_array = elements
            .iter()
            .any(|e| matches!(e.kind, ExprKind::ArrayLiteral(_)));
        let all_array = elements
            .iter()
            .all(|e| matches!(e.kind, ExprKind::ArrayLiteral(_)));
        if any_array && !all_array {
            return Err((
                "ragged tensor literal: level mixes scalar and nested elements".to_string(),
                expr.span,
            ));
        }
        any_array
    } else {
        // Revisit — the established rank dictates whether this level
        // holds rows or leaves.
        let expect_nested = dims.len() > depth + 1;
        if !expect_nested {
            if let Some(arr) = elements
                .iter()
                .find(|e| matches!(e.kind, ExprKind::ArrayLiteral(_)))
            {
                return Err((
                    format!(
                        "ragged tensor literal: expected a scalar leaf at depth {} \
                         (rank established as {} by the first element), found a nested level",
                        depth + 1,
                        dims.len()
                    ),
                    arr.span,
                ));
            }
        }
        expect_nested
    };
    if nested {
        for elem in elements {
            collect_tensor_literal(elem, depth + 1, dims, leaves)?;
        }
    } else {
        leaves.extend(elements.iter());
    }
    Ok(())
}

/// Valid arities for the BUILTIN associated functions, for diagnostics only.
/// B-2026-08-26-40.
///
/// The builtin statics have no signature the typechecker can consult — each is
/// an ad-hoc arm guarded on an exact `args.len()` — so producing "expects N,
/// found M" needs the N stated somewhere. This is that somewhere, and it is
/// deliberately diagnostic-only: it never admits a call, it only decides which
/// MESSAGE a call that has already failed to match any arm receives.
///
/// DRIFT IS BOUNDED BY CONSTRUCTION, which is what makes a hand-maintained
/// table acceptable here. A MISSING entry degrades to the previous behaviour
/// (the catch-all "no associated function"), so forgetting one costs nothing
/// new. A WRONG entry is the only harmful case — it would announce an arity
/// for a function that does not exist — and
/// `builtin_assoc_fn_arity_table_matches_the_compiler` pins every row against
/// the real compiler, failing if an entry stops resolving at a listed arity.
/// The table was not written from the arms by hand: it was MEASURED by probing
/// each candidate across arities 0..=3 and recording which ones the
/// typechecker accepts.
const BUILTIN_ASSOC_FN_ARITIES: &[(&str, &str, &[usize])] = &[
    ("String", "new", &[0]),
    ("String", "with_capacity", &[1]),
    ("Vec", "new", &[0]),
    ("Vec", "with_capacity", &[1]),
    ("Vec", "filled", &[2]),
    ("Vec", "from_slice", &[1]),
    ("Vec", "from_iter", &[1]),
    ("VecDeque", "new", &[0]),
    ("VecDeque", "with_capacity", &[1]),
    ("Map", "new", &[0]),
    ("Set", "new", &[0]),
    ("SortedSet", "new", &[0]),
    ("SortedMap", "new", &[0]),
];

/// `Some(valid_arities)` when `ty::member` is a known builtin associated
/// function that does NOT accept `found` arguments; `None` when it accepts
/// them, or when the name is not a builtin static at all (in which case the
/// existing "no associated function" path is correct and keeps running).
///
/// A leading `try_` is stripped for the lookup: a fallible companion resolves
/// through its base and shares its arity. The caller reports the name as the
/// user spelled it.
fn builtin_assoc_fn_arity_mismatch(ty: &str, member: &str, found: usize) -> Option<Vec<usize>> {
    let base = member.strip_prefix("try_").unwrap_or(member);
    let (_, _, arities) = BUILTIN_ASSOC_FN_ARITIES
        .iter()
        .find(|(t, n, _)| *t == ty && *n == base)?;
    if arities.contains(&found) {
        None
    } else {
        Some(arities.to_vec())
    }
}

impl super::TypeChecker<'_> {
    /// Resolve a direct `T.from(x)` / `T.try_from(x)` by the ARGUMENT's type
    /// when `T` carries more than one impl of that conversion trait, and record
    /// the winning impl's dispatch segment for lowering. B-2026-08-27-1.
    ///
    /// Returns `None` — leaving the call on exactly the path it takes today —
    /// unless the `(target, member)` group genuinely collides. That gate is what
    /// keeps this additive: a single-impl program is untouched, and so is every
    /// BUILTIN `from` surface (numeric widening, `char.try_from`, `F64.from`,
    /// enum `from_tag`), none of which registers two user impls on one target.
    fn infer_multi_impl_conversion_call(
        &mut self,
        type_name: &str,
        member: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Option<Type> {
        let trait_name = match member {
            "from" => "From",
            "try_from" => "TryFrom",
            _ => return None,
        };
        // A type parameter's `T.from(x)` is its bound's (B-2026-11-08-78).
        if self.type_param_in_scope(type_name) {
            return None;
        }
        // Collect first (owned), so the immutable borrow of `env` ends before
        // `infer_expr` needs `&mut self`.
        let sources: Vec<Type> = self
            .env
            .impls
            .iter()
            .filter(|imp| {
                imp.target_type == type_name
                    && imp.trait_name.as_deref() == Some(trait_name)
                    && imp.methods.contains_key(member)
            })
            .filter_map(|imp| imp.methods.get(member)?.params.first().cloned())
            .collect();
        if sources.len() < 2 {
            return None;
        }
        let arg_ty = self.infer_expr(&args[0].value);
        if arg_ty == Type::Error {
            return Some(Type::Error);
        }
        let find = |t: &Type| {
            if trait_name == "From" {
                self.env.find_from_impl(t, type_name, &[])
            } else {
                self.env.find_tryfrom_impl(t, type_name, &[])
            }
        };
        // A `String` (a literal among them) passes as the `Str` parameter of
        // an `impl From[Str]`, as at any call (design.md § Strings;
        // example:litesql's `Value.from("text")`).
        let str_view = Type::Named {
            name: "StringSlice".to_string(),
            args: vec![],
        };
        let resolved = find(&arg_ty)
            .or_else(|| {
                super::exprs::is_string_place_type(&arg_ty)
                    .then(|| find(&str_view))
                    .flatten()
            })
            .map(|imp| {
                (
                    imp.target_span,
                    imp.methods.get(member).map(|s| s.return_type.clone()),
                )
            });
        let Some((target_span, ret)) = resolved else {
            // Name every source type that DOES convert. The pre-fix message
            // reported the first impl's parameter as if it were the only one,
            // which is what made a legal call look like a type error.
            let mut available: Vec<String> = sources.iter().map(type_display).collect();
            available.sort();
            self.type_error(
                format!(
                    "no `impl {}[{}] for {}` is in scope; `{}` converts from {}",
                    trait_name,
                    type_display(&arg_ty),
                    type_name,
                    type_name,
                    available
                        .iter()
                        .map(|s| format!("`{s}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                *span,
                TypeErrorKind::TypeMismatch,
            );
            return Some(Type::Error);
        };
        let seg = self.resolved_impl_dispatch_segment(target_span, type_name);
        self.assoc_conversion_dispatch
            .insert(SpanKey::from_span(span), seg);
        Some(ret.unwrap_or(Type::Error))
    }
}

impl super::TypeChecker<'_> {
    /// `T.f(args)` on a concrete type `T` with no inherent `f`, where two or
    /// more different traits `T` implements declare `f` without `self`:
    /// reports [`TypeErrorKind::AmbiguousAssocFn`] with one `Trait.f` form
    /// per candidate and returns `Some(Type::Error)`. `None` otherwise, which
    /// leaves the call to the ordinary path.
    fn ambiguous_concrete_assoc_call(
        &mut self,
        type_name: &str,
        member: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Option<Type> {
        if self.local_scope.lookup(type_name).is_some() || self.type_param_in_scope(type_name) {
            return None;
        }
        let type_name = self.unaliased_type_name(type_name);
        let mut traits: Vec<String> = Vec::new();
        for imp in &self.env.impls {
            if imp.target_type != type_name || !imp.methods.contains_key(member) {
                continue;
            }
            // An inherent `f` is found first, so the call is not ambiguous.
            let tr = imp.trait_name.as_deref()?;
            if !traits.iter().any(|t| t == tr) {
                traits.push(tr.to_string());
            }
        }
        traits.retain(|t| {
            self.find_trait_method(t, member)
                .is_some_and(|m| m.self_param.is_none())
        });
        if traits.len() < 2 {
            return None;
        }
        for arg in args {
            self.infer_expr(&arg.value);
        }
        let forms = traits
            .iter()
            .map(|t| format!("`{t}.{member}(..)`"))
            .collect::<Vec<_>>()
            .join(", ");
        self.type_error(
            format!(
                "ambiguous associated function '{member}' on type '{type_name}': declared by \
                 {} traits it implements. Name the trait: {forms}, with the type taken from \
                 the expected type (`let x: {type_name} = ...`).",
                traits.len(),
            ),
            *span,
            TypeErrorKind::AmbiguousAssocFn,
        );
        Some(Type::Error)
    }
}

impl super::TypeChecker<'_> {
    /// `T.f(args)` where `T` has two or more impls of one trait declaring the
    /// associated function `f` (no `self`), told apart by `f`'s parameter
    /// types: typed as the one impl the arguments fit. `None`, leaving the
    /// call to the ordinary path, unless such a group exists; `From` and
    /// `TryFrom` are [`Self::infer_multi_impl_conversion_call`]'s.
    fn infer_multi_impl_assoc_call(
        &mut self,
        type_name: &str,
        member: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Option<Type> {
        if matches!(member, "from" | "try_from")
            || self.local_scope.lookup(type_name).is_some()
            || self.type_param_in_scope(type_name)
        {
            return None;
        }
        let type_name = self.unaliased_type_name(type_name);
        let mut groups: std::collections::BTreeMap<String, Vec<(Vec<Type>, Type)>> =
            std::collections::BTreeMap::new();
        for imp in &self.env.impls {
            let Some(tr) = imp.trait_name.as_deref() else {
                continue;
            };
            if imp.target_type != type_name {
                continue;
            }
            let Some(sig) = imp.methods.get(member) else {
                continue;
            };
            if sig.params.len() != args.len() || !sig.generic_params.is_empty() {
                continue;
            }
            groups
                .entry(tr.to_string())
                .or_default()
                .push((sig.params.clone(), sig.return_type.clone()));
        }
        // One trait, implemented more than once, whose `member` takes no `self`.
        let mut multi = groups.into_iter().filter(|(_, v)| v.len() >= 2);
        let (trait_name, cands) = multi.next()?;
        if multi.next().is_some() {
            return None;
        }
        if self
            .find_trait_method(&trait_name, member)
            .is_none_or(|m| m.self_param.is_some())
        {
            return None;
        }
        let arg_tys: Vec<Type> = args.iter().map(|a| self.infer_expr(&a.value)).collect();
        if arg_tys.contains(&Type::Error) {
            return Some(Type::Error);
        }
        let takes = |p: &Type, a: &Type| {
            super::env::conversion_param_takes(p, a)
                || matches!(a, Type::Ref(inner) if super::env::conversion_param_takes(p, inner))
        };
        let fits: Vec<&(Vec<Type>, Type)> = cands
            .iter()
            .filter(|(ps, _)| ps.iter().zip(&arg_tys).all(|(p, a)| takes(p, a)))
            .collect();
        if let [(_, ret)] = fits.as_slice() {
            return Some(ret.clone());
        }
        let mut available: Vec<String> = cands
            .iter()
            .map(|(ps, _)| {
                // As written: a bare parameter is a borrow under D5.
                let ps: Vec<String> = ps
                    .iter()
                    .map(|p| match p {
                        Type::Ref(inner) => type_display(inner),
                        p => type_display(p),
                    })
                    .collect();
                format!("`{member}({})`", ps.join(", "))
            })
            .collect();
        available.sort();
        let given: Vec<String> = arg_tys.iter().map(type_display).collect();
        self.type_error(
            format!(
                "{} `{trait_name}` impl of `{type_name}` has a `{member}` taking ({}); \
                 its impls take {}",
                if fits.is_empty() {
                    "no"
                } else {
                    "more than one"
                },
                given.join(", "),
                available.join(", ")
            ),
            *span,
            TypeErrorKind::TypeMismatch,
        );
        Some(Type::Error)
    }
}

/// The value of an integer literal, negated or not.
fn literal_int(e: &Expr) -> Option<i128> {
    match &e.kind {
        ExprKind::Integer(n, _) => Some(*n),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => match &operand.kind {
            ExprKind::Integer(n, _) => Some(-*n),
            _ => None,
        },
        _ => None,
    }
}

/// Whether `sig` is the library's `channel[T](cap: i64) -> (Sender[T],
/// Receiver[T])` rather than a program's own `channel`, when the library
/// text is not appended and so is not renamed out of its way.
fn is_library_channel(sig: &super::env::FunctionSig) -> bool {
    let end = |name: &str| Type::Named {
        name: name.to_string(),
        args: vec![Type::TypeParam("T".to_string())],
    };
    sig.generic_params == ["T"]
        && sig.params == [Type::Int(IntSize::I64)]
        && sig.return_type == Type::Tuple(vec![end("Sender"), end("Receiver")])
}

/// The payloads of the `Some(e)` results a closure body can end in, through
/// blocks, `if`/`else` branches and `match` arms (B-2026-11-15-34's
/// `successors` seed check).
fn collect_some_payloads<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
    match &e.kind {
        ExprKind::Block(b) => {
            if let Some(t) = b.final_expr.as_deref() {
                collect_some_payloads(t, out);
            }
        }
        ExprKind::If {
            then_block,
            else_branch,
            ..
        }
        | ExprKind::IfLet {
            then_block,
            else_branch,
            ..
        } => {
            if let Some(t) = then_block.final_expr.as_deref() {
                collect_some_payloads(t, out);
            }
            if let Some(e) = else_branch.as_deref() {
                collect_some_payloads(e, out);
            }
        }
        ExprKind::Match { arms, .. } => {
            for arm in arms {
                collect_some_payloads(&arm.body, out);
            }
        }
        ExprKind::Call { callee, args }
            if args.len() == 1
                && matches!(&callee.kind, ExprKind::Identifier(s) if s == "Some") =>
        {
            out.push(&args[0].value);
        }
        _ => {}
    }
}

/// A wrong-count call one of whose arguments is `..e` reads as call-site
/// spread, a deferred feature, so its message says so (B-2026-11-25-71).
fn spread_note(args: &[CallArg]) -> String {
    let spreads = args.iter().any(|a| {
        matches!(
            &a.value.kind,
            ExprKind::Range {
                start: None,
                end: Some(_),
                inclusive: false
            }
        )
    });
    if spreads {
        "; `..e` in an argument list is call-site spread, which is deferred \
         (docs/deferred.md § Call-Site Spread) and not in 0.8: pass each value"
            .to_string()
    } else {
        String::new()
    }
}
