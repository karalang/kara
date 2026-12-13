//! Identifier-receiver method dispatch — module-path and type-path calls.
//!
//! Seventh slice of the `infer_method_call` decomposition
//! ([`docs/spikes/state-decomposition-codegen-methodcall.md`]). Handles the
//! calls whose receiver is a bare `Identifier` rather than a value, which
//! the regular receiver pipeline would misread as a variable:
//!
//! - the strict-provenance `ptr` module — `ptr.addr(p)`,
//!   `ptr.with_addr(p, a)`, `ptr.from_exposed(a)` (design.md § Pointer
//!   Provenance). These route through the generic-aware dispatch path,
//!   because every entry is parameterised over `T` and the non-generic
//!   `check_assignable` loop would silently accept any argument shape
//!   against a `*const T` slot;
//! - the remaining prelude-module surfaces reached by module name;
//! - type-receiver associated calls — `T.method(args)` where `T` names a
//!   struct, enum or primitive, including the `From` special case, where
//!   the argument's source type disambiguates between several
//!   `impl From[X] for T`.
//!
//! Each is skipped when a local binding shadows the name: the prelude
//! modules are registered as `SymbolKind::Module`, but local scope wins by
//! name resolution, mirroring the spec's prelude-shadow rule.
//!
//! The block order is load-bearing — `infer_method_call` is a
//! first-match-wins chain, so these guards keep the exact relative order
//! they had inline, and the function is called from the same position in
//! that chain.
//!
//! Lives in a sibling `impl<'a> super::TypeChecker<'a>` block.

use crate::ast::*;
use crate::resolver::SpanKey;
use crate::token::Span;

use super::env::{FunctionSig, ImplInfo};
use super::inference::substitute_type_params;
use super::types::{type_display, ConstArg, FloatSize, IntSize, SubstValue, Type, UIntSize};
use super::{FixIt, TypeErrorKind};
use std::collections::HashMap;

impl<'a> super::TypeChecker<'a> {
    /// Type a method call whose receiver is a bare identifier naming a
    /// module or a type.
    ///
    /// Returns `Some(ty)` when this surface claims the call (including
    /// `Some(Type::Error)` when it claims it but the call is ill-formed and
    /// a diagnostic has been emitted), and `None` when the receiver is an
    /// ordinary value expression that later links in the
    /// `infer_method_call` chain should handle.
    pub(super) fn try_identifier_receiver_method(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Option<Type> {
        // Strict-provenance `ptr` module — `ptr.addr(p)`, `ptr.with_addr(p, a)`,
        // `ptr.from_exposed(a)`, etc. (design.md § Pointer Provenance, v60
        // item 20). Routes through the generic-aware dispatch path because
        // every entry is parameterised over `T`: the bare `infer_method_call`
        // arms below (the `env` arm) use a non-generic `check_assignable`
        // loop which would silently accept any argument shape against a
        // `*const T` slot — `(Type::TypeParam(_), _) => true` in
        // `types_compatible`. The `check_call_args_with_substitution_full`
        // path instantiates `T` to a fresh metavar so the outer `*const ?T`
        // shape unifies properly against the supplied argument's type.
        //
        // Skipped when a local binding shadows `ptr` — the prelude module
        // is registered with `SymbolKind::Module` but local-scope wins
        // by name resolution, mirroring the spec's prelude-shadow rule.
        if let ExprKind::Identifier(mod_name) = &object.kind {
            // `cpu.supports("avx2") -> bool` — the runtime CPU-feature probe
            // (design.md § Multiversioning; the `#[multiversion]` dispatch
            // primitive). One String feature-name argument. Recognised as a
            // namespace intrinsic only when no local binding shadows `cpu`
            // (same prelude-shadow rule as `ptr.const`).
            if mod_name == "cpu" && self.local_scope.lookup("cpu").is_none() && method == "supports"
            {
                if args.len() != 1 {
                    self.type_error(
                        format!(
                            "'cpu.supports' expects 1 argument (a feature-name string), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                } else {
                    let at = self.infer_expr(&args[0].value);
                    if !matches!(at, Type::Str) {
                        self.type_error(
                            "'cpu.supports' expects a String feature name — e.g. \
                             `cpu.supports(\"avx2\")`"
                                .to_string(),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                return Some(Type::Bool);
            }
            // `process.id() -> i64` (time-random-env.md § process.id): no
            // argument, the same shadow rule.
            if mod_name == "process"
                && self.local_scope.lookup("process").is_none()
                && method == "id"
            {
                if !args.is_empty() {
                    self.type_error(
                        format!("'process.id' expects 0 argument(s), found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                }
                return Some(Type::Int(IntSize::I64));
            }
            if mod_name == "ptr"
                && self.local_scope.lookup("ptr").is_none()
                && (method == "const" || method == "mut")
            {
                return Some(self.infer_ptr_construction(method, args, span));
            }
            // The read-only queries take either kind of raw pointer, as in
            // Rust: `ptr.is_null(p)` of the `*mut CFile` `fopen` returns
            // (design.md §15; FF2). Nothing is weakened: the pointer is
            // only read.
            if mod_name == "ptr"
                && self.local_scope.lookup("ptr").is_none()
                && matches!(method, "is_null" | "addr" | "expose")
                && args.len() == 1
            {
                let at = self.infer_expr(&args[0].value);
                if !matches!(at, Type::Pointer { .. } | Type::Error | Type::TypeVar(_)) {
                    self.type_error(
                        format!(
                            "'ptr.{method}' expects a raw pointer (`*const T` or `*mut T`), \
                             found '{}'",
                            type_display(&at)
                        ),
                        args[0].value.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
                return Some(if method == "is_null" {
                    Type::Bool
                } else {
                    Type::UInt(UIntSize::Usize)
                });
            }
            if mod_name == "ptr" && self.local_scope.lookup("ptr").is_none() {
                let dotted = format!("ptr.{}", method);
                if let Some(sig) = self.env.functions.get(&dotted).cloned() {
                    if args.len() != sig.params.len() {
                        self.type_error(
                            format!(
                                "'{}.{}' expects {} argument(s), found {}",
                                mod_name,
                                method,
                                sig.params.len(),
                                args.len()
                            ),
                            *span,
                            TypeErrorKind::WrongNumberOfArgs,
                        );
                        for arg in args {
                            self.infer_expr(&arg.value);
                        }
                        return Some(sig.return_type);
                    }
                    // A module function has no receiver: an enclosing method
                    // call's substitution is not its own.
                    let saved_receiver = self.call_bound_receiver_subs.take();
                    let ret = self.check_call_args_with_substitution_full(
                        args,
                        &sig.params,
                        &sig.return_type,
                        span,
                        false,
                        None,
                        Some(&sig.generic_params),
                        sig.where_clause.as_ref(),
                        span,
                    );
                    self.call_bound_receiver_subs = saved_receiver;
                    return Some(ret);
                }
            }
        }

        // Lowercase stdlib module aliases: `env.args()`, `clock.now()`,
        // `stdout.println(s)`, `fs.write(p, c)`, … These use lowercase module
        // names (design.md § I/O), distinct from the capitalized resource
        // names used by the effect system. Map each lowercase module to its
        // capitalized resource equivalent so the shared method signatures are
        // found — first in the baked-impl table (`env.impls`, where the
        // slice-2 migration moved the I/O resource methods), then in
        // `env.functions` for any future entries that can't be expressed as
        // impl methods. Resolving through the baked impl is what gives the
        // call its exact return type (e.g. `Result[String, IoError]`), which
        // flows into `pattern_binding_types` so a `match` arm binds the Ok
        // payload at the right width — mirrors the resolver `push`, the
        // interpreter alias map, and codegen's `ambient_resource_for_alias`.
        if let ExprKind::Identifier(mod_name) = &object.kind {
            let resource_name = match mod_name.as_str() {
                "env" => Some("Env"),
                "clock" => Some("Clock"),
                "rand" => Some("RandomSource"),
                "stdin" => Some("Stdin"),
                "stdout" => Some("Stdout"),
                "stderr" => Some("Stderr"),
                "fs" => Some("FileSystem"),
                _ => None,
            }
            .filter(|_| self.local_scope.lookup(mod_name).is_none());
            if let Some(resource) = resource_name {
                let impl_sig = self.env.impls.iter().find_map(|imp| {
                    // Lowercase-module dispatch (`env.args()`) targets
                    // ambient resource impls registered with empty
                    // target_args; specialized variants of these don't
                    // exist today.
                    if imp.target_type == resource && imp.target_args.is_empty() {
                        imp.methods.get(method).cloned()
                    } else {
                        None
                    }
                });
                let dotted = format!("{}.{}", resource, method);
                let sig_opt = impl_sig.or_else(|| self.env.functions.get(&dotted).cloned());
                if let Some(sig) = sig_opt {
                    if args.len() != sig.params.len() {
                        self.type_error(
                            format!(
                                "'{}.{}' expects {} argument(s), found {}",
                                mod_name,
                                method,
                                sig.params.len(),
                                args.len()
                            ),
                            *span,
                            TypeErrorKind::WrongNumberOfArgs,
                        );
                        for arg in args {
                            self.infer_expr(&arg.value);
                        }
                        return Some(sig.return_type);
                    }
                    for (k, (arg, param_ty)) in args.iter().zip(sig.params.iter()).enumerate() {
                        let at = self.infer_expr(&arg.value);
                        // design.md § Strings: a `String` passes as a `Str`
                        // parameter at a call boundary (`fs.write(path, text)`
                        // with `String`s, B-2026-10-14-44).
                        let str_view = super::exprs::is_str_view(param_ty)
                            && super::exprs::is_string_place_type(&at);
                        // Rust's `fs::write(path, bytes)` takes any bytes;
                        // Kāra's `fs.write` takes text, and bytes go through
                        // `fs.write_bytes` (B-2026-11-27-94).
                        if mod_name == "fs" && method == "write" && k == 1 && is_bytes(&at) {
                            let from = object.span.offset + object.span.length + 1;
                            self.type_error_with_fix_it(
                                format!(
                                    "`fs.write` writes text (a `Str`), and this is `{}`: \
                                     Rust's `fs::write` of bytes is `fs.write_bytes`",
                                    type_display(&at)
                                ),
                                arg.value.span,
                                TypeErrorKind::TypeMismatch,
                                super::FixIt {
                                    span: Span {
                                        offset: from,
                                        length: method.len(),
                                        ..*span
                                    },
                                    replacement: "write_bytes".to_string(),
                                },
                            );
                            continue;
                        }
                        if !str_view {
                            self.check_assignable(param_ty, &at, arg.value.span);
                        }
                        self.warn_partial_move_of_drop_struct(&arg.value, param_ty);
                    }
                    return Some(sig.return_type);
                }
                // A program's own `Stdout`/`Stdin`/`Stderr` type hides the
                // baked resource impl from library code; the stream
                // surface is fixed, so type it directly (B-2026-12-04-70).
                let stream_ret = match (resource, method) {
                    ("Stdout" | "Stderr", "print" | "println" | "flush") => Some(Type::Unit),
                    ("Stdin", "read_line" | "read_to_string") => Some(Type::Named {
                        name: "Result".to_string(),
                        args: vec![
                            Type::Str,
                            Type::Named {
                                name: "IoError".to_string(),
                                args: Vec::new(),
                            },
                        ],
                    }),
                    ("Stdin", "lines") => Some(Type::Named {
                        name: "StdinLines".to_string(),
                        args: Vec::new(),
                    }),
                    _ => None,
                };
                if let Some(ret) = stream_ret {
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                    return Some(ret);
                }
                // B-2026-10-14-55: the library declares every method an
                // ambient resource has, so any other name is a typo, not a
                // call to type later.
                if self.library_methods_from_source {
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                    // Rust's `fs::read(path)` reads the file's bytes, which
                    // Kāra's `fs.read_bytes` does (B-2026-11-27-94).
                    let twin = match (mod_name.as_str(), method) {
                        ("fs", "read") => Some("read_bytes"),
                        _ => None,
                    };
                    let from = object.span.offset + object.span.length + 1;
                    let contiguous = args
                        .first()
                        .is_some_and(|a| a.value.span.offset == from + method.len() + 1);
                    match twin.filter(|_| contiguous) {
                        Some(twin) => self.type_error_with_fix_it(
                            format!(
                                "no method '{method}' on '{resource}' (the `{mod_name}` \
                                 resource): Rust's `fs::read` is `{mod_name}.{twin}`, which \
                                 returns the file's bytes as a `Vec[u8]`"
                            ),
                            *span,
                            TypeErrorKind::NoMethodFound,
                            super::FixIt {
                                span: Span {
                                    offset: from,
                                    length: method.len(),
                                    ..*span
                                },
                                replacement: twin.to_string(),
                            },
                        ),
                        None => self.type_error(
                            format!(
                                "no method '{method}' on '{resource}' (the `{mod_name}` resource)"
                            ),
                            *span,
                            TypeErrorKind::NoMethodFound,
                        ),
                    }
                    return Some(Type::Error);
                }
            }
        }

        // Type-receiver associated calls: `T.method(args)` where `T` is a
        // type name (struct, enum, or primitive). The parser produces a
        // MethodCall with `object = Identifier("T")`; the regular receiver
        // pipeline below would treat `T` as a value and fail.
        //
        // From dispatch is special-cased — the source type of the argument
        // disambiguates between multiple `impl From[X] for T` impls.
        // A local or a type parameter of the name is that, not the type: a
        // library `comptime T: Type` parameter, or `fn mk[T: Default]()`'s
        // `T.default()`, beside a program's `struct T` (B-2026-11-08-78).
        if let ExprKind::Identifier(type_name) = &object.kind {
            let is_known_type = self.local_scope.lookup(type_name).is_none()
                && !self.type_param_in_scope(type_name)
                && (self.env.structs.contains_key(type_name)
                || self.env.enums.contains_key(type_name)
                // B-2026-08-30-40 — the canonical primitive list, not a
                // longhand copy of it. This spelling stopped at `f32`/`f64` and
                // omitted `i128`, `u128`, `f16` and `bf16`, so a path call on
                // any of those four was never recognized as a TYPE receiver at
                // all: `f16.from(x)`, `f16.parse(s)` and `i128.parse(s)` fell
                // through to the identifier-in-value-position diagnostic and
                // were rejected with "'f16' is a type, not a function — a
                // numeric conversion is the cast `x as f16`", advice that has
                // nothing to do with what was written. The same call at `f32`
                // RESOLVES and then fails on its own merits ("no associated
                // function 'parse' on type 'f32'"), which is the contrast that
                // makes this a namespace gap rather than a missing member.
                //
                // `PRELUDE_PRIMITIVES` is the list every other module reads
                // (`is_known_type_name` among them) and it carries all four, so
                // taking it directly both fixes the omission and stops this copy
                // drifting again — the same recurrence B-2026-08-30-25 records
                // for the width list in `method_callee_type_name`.
                || crate::prelude::PRELUDE_PRIMITIVES.contains(&type_name.as_str()));
            if is_known_type {
                // Comptime `Type` reflection (substrate 2): `MyType.name()`,
                // `.fields()`, `.variants()`, `.is_struct()`, … The reflection
                // API is fixed by the language and only valid at comptime (a
                // `Type` value cannot exist at runtime). Reserve the reflection
                // method names when inside a comptime context; outside it, fall
                // through so an identically-named user associated fn still
                // resolves. Spec: deferred.md § Comptime — Reflection API.
                if Self::is_reflection_method(method) && self.comptime_depth > 0 {
                    let ty = self.infer_type_reflection_method(method, args, span);
                    self.record_expr_type(span, &ty);
                    return Some(ty);
                }
                // Cancel-narrowing side-table: record `Type.method` for this
                // call site so codegen can elide the par-branch cancel check
                // when the resolved callee is provably non-effectful.
                self.record_method_callee(
                    SpanKey::from_span(span),
                    format!("{}.{}", type_name, method),
                );
                // `f64.parse(s: String) -> Option[f64]`. Unlike the integer
                // parses (which ride the untyped-primitive-assoc passthrough —
                // their payload is i64, so the Option element defaulting to i64
                // happens to be correct), float parse MUST be typed: the some-
                // payload holds the f64 bit pattern, and without an
                // `Option[f64]` element type the match binding extracts those
                // bits as an i64 and prints garbage. Phase-8 floor for the
                // self-hosting lexer's float literals (f32.parse is deferred —
                // its narrower payload width needs its own runtime path).
                // B-2026-10-12-6: on the library, a number type's `parse` is
                // `Result[Self, ParseError]` (docs/library/core-types.md §
                // Parsing). The error type is the library's, named through
                // its helper's signature, so a program's own `ParseError`
                // does not capture it.
                if method == "parse" {
                    // `usize.parse(s)`, as `karac fix` spells Rust's
                    // `s.parse()` into a `Result<usize, _>`, is a written
                    // `usize` too: when the signature it returns through
                    // becomes `i64`, the parse does with it, or the two
                    // disagree (B-2026-12-03-24).
                    if (type_name == "usize" || type_name == "isize")
                        && object.span.offset < self.program.library_start.unwrap_or(usize::MAX)
                        && object.span.length == type_name.len()
                    {
                        self.written_pointer_ints
                            .insert(object.span.offset, object.span);
                    }
                    if let Some(ty) = self.library_parse_result(type_name.as_str()) {
                        for arg in args {
                            self.infer_expr(&arg.value);
                        }
                        return Some(ty);
                    }
                }
                if method == "parse" && type_name == "f64" {
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                    let f64_ty = self
                        .primitive_type("f64")
                        .expect("f64 is a known primitive");
                    return Some(Type::Named {
                        name: "Option".to_string(),
                        args: vec![f64_ty],
                    });
                }
                // Integer `<int>.parse(s) -> Option[<int>]` and
                // `<int>.from_str_radix(s, radix) -> Option[<int>]`. These rode
                // the untyped-primitive-assoc passthrough (payload defaulting to
                // i64 — value-correct), but an UNANNOTATED `let o = i64.parse(s)`
                // then left the match-bound `Some(v)` without a concrete element
                // type, so `v.to_string()` / further method dispatch on `v` fell
                // through in codegen (the dispatch key is the typechecker-recorded
                // receiver type — blocker #11). Typing the result explicitly
                // (mirrors the `f64.parse` arm above) records `Option[<int>]` so
                // the binding's element type reaches dispatch; the annotated form
                // (`let o: Option[i64] = …`) already worked.
                if (method == "parse" || method == "from_str_radix")
                    && matches!(
                        type_name.as_str(),
                        "i8" | "i16"
                            | "i32"
                            | "i64"
                            | "i128"
                            | "u8"
                            | "u16"
                            | "u32"
                            | "u64"
                            | "u128"
                            | "usize"
                            | "isize"
                    )
                {
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                    if let Some(int_ty) = self.primitive_type(type_name.as_str()) {
                        return Some(Type::Named {
                            name: "Option".to_string(),
                            args: vec![int_ty],
                        });
                    }
                }
                // `<int>.from_ne_bytes(b)` and its `le` / `be` forms: the
                // integer whose bytes, in that order, are `b`, an
                // `Array[u8, N]` of the type's byte width, as Rust's. The
                // inverses of `x.to_ne_bytes()` and its forms
                // (B-2026-11-10-45).
                if matches!(method, "from_ne_bytes" | "from_le_bytes" | "from_be_bytes") {
                    let width = match type_name.as_str() {
                        "i8" | "u8" => Some(1),
                        "i16" | "u16" => Some(2),
                        "i32" | "u32" => Some(4),
                        // The target's pointer width (B-2026-11-16-324).
                        "isize" | "usize" if crate::target::active_target_is_wasm() => Some(4),
                        "i64" | "u64" | "isize" | "usize" => Some(8),
                        "i128" | "u128" => Some(16),
                        _ => None,
                    };
                    if let Some(width) = width {
                        if args.len() != 1 {
                            self.type_error(
                                format!(
                                    "{type_name}.{method} expects 1 argument, an `Array[u8, {width}]`, got {}",
                                    args.len()
                                ),
                                *span,
                                TypeErrorKind::WrongNumberOfArgs,
                            );
                            return Some(Type::Error);
                        }
                        let want = Type::Array {
                            element: Box::new(Type::UInt(UIntSize::U8)),
                            size: ConstArg::Literal(width),
                        };
                        // Rust's `u16::from_be_bytes([hi, lo])`: a list
                        // literal is checked against the array it must be,
                        // as an annotated `let` checks it (B-2026-11-11-23).
                        if matches!(args[0].value.kind, ExprKind::ArrayLiteral(_)) {
                            self.check_expr(&args[0].value, &want);
                            return self.primitive_type(type_name.as_str());
                        }
                        let arg_ty = match self.infer_expr(&args[0].value) {
                            Type::Ref(inner) => *inner,
                            t => t,
                        };
                        let fits = match &arg_ty {
                            Type::Error => true,
                            // A length only this parameter fixes, as of
                            // `b.try_into_array().unwrap()` (B-2026-11-15-77).
                            Type::Array {
                                element,
                                size: size @ ConstArg::ConstVar(_),
                            } if matches!(**element, Type::UInt(UIntSize::U8)) => {
                                super::inference::unify_const_args(
                                    size,
                                    &ConstArg::Literal(width),
                                    &mut self.env.const_substitutions,
                                )
                            }
                            Type::Array { element, size } => {
                                matches!(**element, Type::UInt(UIntSize::U8))
                                    && matches!(size, ConstArg::Literal(n) if *n == width)
                            }
                            _ => false,
                        };
                        if !fits {
                            self.type_error(
                                format!(
                                    "{type_name}.{method} expects an `Array[u8, {width}]`, got `{}`",
                                    type_display(&arg_ty)
                                ),
                                args[0].value.span,
                                TypeErrorKind::TypeMismatch,
                            );
                            return Some(Type::Error);
                        }
                        return self.primitive_type(type_name.as_str());
                    }
                }
                // `<int>.checked_from(f: f64) -> Option[<int>]`: `None` for NaN
                // or a value out of the type's range, else the value truncated
                // toward zero (docs/library/core-types.md § Float to integer;
                // B-2026-10-21-65). An `f32` argument widens.
                if method == "checked_from"
                    && matches!(
                        type_name.as_str(),
                        "i8" | "i16"
                            | "i32"
                            | "i64"
                            | "i128"
                            | "u8"
                            | "u16"
                            | "u32"
                            | "u64"
                            | "u128"
                            | "usize"
                            | "isize"
                    )
                {
                    if args.len() != 1 {
                        self.type_error(
                            format!(
                                "{type_name}.checked_from expects 1 argument, got {}",
                                args.len()
                            ),
                            *span,
                            TypeErrorKind::WrongNumberOfArgs,
                        );
                        return Some(Type::Error);
                    }
                    let arg_ty = match self.infer_expr(&args[0].value) {
                        Type::Ref(inner) if matches!(*inner, Type::Float(_)) => *inner,
                        t => t,
                    };
                    if !matches!(arg_ty, Type::Float(_) | Type::Error) {
                        self.type_error(
                            format!(
                                "{type_name}.checked_from expects an `f64` or `f32`, got `{}`",
                                type_display(&arg_ty)
                            ),
                            *span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                    let int_ty = self.primitive_type(type_name.as_str())?;
                    return Some(Type::Named {
                        name: "Option".to_string(),
                        args: vec![int_ty],
                    });
                }
                // `char.try_from(n: <int>) -> Result[char, i64]` — fallible
                // codepoint→char conversion (blocker #10; the
                // `E_INT_AS_CHAR` rejection of `n as char` points here). Not
                // every integer is a valid Unicode scalar (the surrogate range
                // `0xD800..=0xDFFF` and values above `0x10FFFF` are rejected),
                // so the result is a `Result`; the `Err` payload is the
                // offending codepoint value (`i64`) — no dedicated error enum
                // needed (the error type is unspecified at the language level).
                if method == "try_from" && type_name == "char" {
                    if args.len() != 1 {
                        self.type_error(
                            format!("char.try_from expects 1 argument, got {}", args.len()),
                            *span,
                            TypeErrorKind::WrongNumberOfArgs,
                        );
                        return Some(Type::Error);
                    }
                    let arg_ty = self.infer_expr(&args[0].value);
                    // A borrowed integer (`x` of `for x in v.iter()`) reads as
                    // its value (B-2026-10-18-33).
                    let arg_ty = match arg_ty {
                        Type::Ref(inner) if matches!(*inner, Type::Int(_) | Type::UInt(_)) => {
                            *inner
                        }
                        t => t,
                    };
                    if !matches!(arg_ty, Type::Int(_) | Type::UInt(_) | Type::Error) {
                        self.type_error(
                            format!(
                                "char.try_from expects an integer codepoint, got `{}`",
                                type_display(&arg_ty)
                            ),
                            *span,
                            TypeErrorKind::TypeMismatch,
                        );
                        return Some(Type::Error);
                    }
                    let char_ty = self
                        .primitive_type("char")
                        .expect("char is a known primitive");
                    let i64_ty = self
                        .primitive_type("i64")
                        .expect("i64 is a known primitive");
                    return Some(Type::Named {
                        name: "Result".to_string(),
                        args: vec![char_ty, i64_ty],
                    });
                }
                // `char.from_digit(num: u32, radix: u32) -> Option[char]`,
                // Rust's inverse of `c.to_digit(radix)`: `Some` of `0`..`9`
                // or `a`..`z` for a digit below the radix, `None` above it,
                // and a panic for a radix outside 2..=36 (kata 2081). Both
                // arguments are `u32`, as `to_digit`'s radix is.
                if method == "from_digit" && type_name == "char" {
                    if args.len() != 2 {
                        self.type_error(
                            format!(
                                "char.from_digit expects 2 arguments, a digit and a radix, got {}",
                                args.len()
                            ),
                            *span,
                            TypeErrorKind::WrongNumberOfArgs,
                        );
                        return Some(Type::Error);
                    }
                    let u32_ty = Type::UInt(UIntSize::U32);
                    for (arg, what) in args.iter().zip(["digit", "radix"]) {
                        let arg = &arg.value;
                        let arg_ty = self.infer_expr(arg);
                        if matches!(&arg.kind, ExprKind::Integer(_, None)) {
                            self.record_expr_type(&arg.span, &u32_ty);
                        } else if arg_ty != Type::Error && arg_ty != u32_ty {
                            let message = format!(
                                "char.from_digit expects a {what} of type `u32`, got `{}` \
                                 (cast with `as u32`)",
                                type_display(&arg_ty)
                            );
                            self.cast_argument_error(message, arg, &arg_ty, "u32");
                            return Some(Type::Error);
                        }
                    }
                    let char_ty = self
                        .primitive_type("char")
                        .expect("char is a known primitive");
                    return Some(Type::Named {
                        name: "Option".to_string(),
                        args: vec![char_ty],
                    });
                }
                if method == "from" && args.len() == 1 {
                    let arg_ty = self.infer_expr(&args[0].value);
                    if arg_ty == Type::Error {
                        return Some(Type::Error);
                    }
                    if let Some(imp) = self.env.find_from_impl(&arg_ty, type_name, &[]) {
                        return Some(
                            imp.methods
                                .get("from")
                                .map(|sig| sig.return_type.clone())
                                .unwrap_or(Type::Error),
                        );
                    }
                    self.type_error(
                        format!(
                            "no `impl From[{}] for {}` is in scope",
                            type_display(&arg_ty),
                            type_name
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Some(Type::Error);
                }
                // Numeric narrowing / sign-changing `T.try_from(x: <int>) ->
                // Result[T, String]` for an integer target `T` (design.md
                // § Conversion Traits — "fails if out of range"). Dispatch
                // mirrors the `from` arm above: the registered built-in TryFrom
                // impls (env_build) disambiguate on the source type, and the
                // arm returns the impl's `Result[T, String]` return type. `char`
                // has its own `try_from` arm above; refinement / distinct-type
                // `try_from` target their own names, so this only fires for the
                // primitive integer targets and never shadows them.
                if method == "try_from"
                    && matches!(
                        type_name.as_str(),
                        "i8" | "i16"
                            | "i32"
                            | "i64"
                            | "u8"
                            | "u16"
                            | "u32"
                            | "u64"
                            | "usize"
                            | "isize"
                    )
                {
                    if args.len() != 1 {
                        self.type_error(
                            format!(
                                "{}.try_from expects 1 argument, got {}",
                                type_name,
                                args.len()
                            ),
                            *span,
                            TypeErrorKind::WrongNumberOfArgs,
                        );
                        return Some(Type::Error);
                    }
                    let arg_ty = self.infer_expr(&args[0].value);
                    if arg_ty == Type::Error {
                        return Some(Type::Error);
                    }
                    if let Some(imp) = self.env.find_tryfrom_impl(&arg_ty, type_name, &[]) {
                        return Some(
                            imp.methods
                                .get("try_from")
                                .map(|sig| sig.return_type.clone())
                                .unwrap_or(Type::Error),
                        );
                    }
                    self.type_error(
                        format!(
                            "`{}.try_from` expects an integer argument, got `{}`",
                            type_name,
                            type_display(&arg_ty)
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return Some(Type::Error);
                }
                // `<C-like #[repr(intN)] enum>.try_from(v) ->
                // Result[Enum, DiscriminantError[intN]]` — design.md § Enum
                // Discriminant Runtime Surface (B-2026-08-21-26). The inbound
                // twin of `.discriminant()`: the same folded table read
                // backwards, value -> variant.
                //
                // Placed before the general associated-call lookup so the
                // generated conversion cannot be shadowed, matching where
                // `.discriminant()` sits on the instance chain. The primitive
                // `try_from` arms above key on primitive `type_name`s and the
                // `char` arm on `char`, so none of them can collide with an
                // enum name here.
                if method == "try_from" && self.env.enums.contains_key(type_name) {
                    return Some(self.infer_enum_try_from(type_name, args, span));
                }
                // General associated call: look up the method on the target
                // type with inherent-beats-trait priority per design.md
                // § Method Resolution Step 3. Multi-inherent / multi-trait
                // ambiguity detection (Step 4) is deferred.
                if let Some(mut sig) = self.env.find_method(type_name, &[], method).cloned() {
                    self.check_cross_module_method_access(type_name, method, span);
                    // A trait's default body is written against `Self`, which
                    // is the implementing type (design.md § Declarations and
                    // impls); a struct receiver gets it substituted on its
                    // own path, a primitive here (B-2026-11-20-114).
                    if let Some(self_ty) = self.primitive_type(type_name) {
                        for p in &mut sig.params {
                            *p = Self::resolve_self_in_type(p.clone(), &self_ty);
                        }
                        sig.return_type = Self::resolve_self_in_type(sig.return_type, &self_ty);
                    }
                    if args.len() != sig.params.len() {
                        self.type_error(
                            format!(
                                "method '{}' expects {} argument(s), found {}",
                                method,
                                sig.params.len(),
                                args.len()
                            ),
                            *span,
                            TypeErrorKind::WrongNumberOfArgs,
                        );
                        for arg in args {
                            self.infer_expr(&arg.value);
                        }
                        return Some(sig.return_type);
                    }
                    for (arg, param) in args.iter().zip(sig.params.iter()) {
                        let arg_ty = self.infer_expr(&arg.value);
                        self.check_assignable(param, &arg_ty, arg.value.span);
                        self.warn_partial_move_of_drop_struct(&arg.value, param);
                    }
                    return Some(sig.return_type);
                }
                // Unresolved associated call on a SCALAR PRIMITIVE — reject
                // here rather than fall through. A primitive type has no
                // user-extensible `impl` surface, and every valid primitive
                // associated fn (`parse` / `from_str_radix` / `from` /
                // `try_from`, plus the `.MAX` / `.MIN` field accesses handled
                // elsewhere) has an explicit arm above, so an unresolved one is
                // genuinely undefined. Without this, `i64.max_value()` (a
                // Rust-ism — Kāra spells it `i64.MAX`) passed `karac check`
                // clean and then panicked the tree-walk interpreter
                // (`eval_expr` treated the `i64` receiver as an undefined
                // variable → `unreachable!`) or failed codegen with a raw
                // "no handler for method" — a green-check-then-crash
                // (B-2026-07-22-10). Struct / enum / `String` receivers keep
                // the fall-through (they may still resolve downstream).
                // B-2026-08-30-40 — the same canonical list as the gate
                // above, MINUS `String`. This is the arm that turns a
                // recognized type receiver with no such member into the clean
                // "no associated function 'X' on type 'T'" rejection, and the
                // comment above it says why `String` is excluded: struct / enum
                // / `String` receivers keep the fall-through because they may
                // still resolve downstream. `PRELUDE_PRIMITIVES` includes
                // `String`, so the exclusion is spelled out rather than left to
                // the reader to notice.
                //
                // Without the widening the four reduced-precision / 128-bit
                // widths never reached here either, so even once the gate above
                // admits them they would fall through to a worse message. The
                // two sites have to move together.
                // design.md § `Default`: `T.default()` on a scalar, `String`
                // or a standard collection is its zero or empty value
                // (B-2026-10-13-27). A library impl of `default` won above.
                if method == "default" && args.is_empty() {
                    if let Some(t) = self.builtin_default_type(type_name) {
                        return Some(t);
                    }
                }
                if crate::prelude::PRELUDE_PRIMITIVES.contains(&type_name.as_str())
                    && type_name != "String"
                {
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                    // B-2026-10-05-72 — name the Kāra spelling of the
                    // Rust associated functions authors reach for first. The
                    // bare "no associated function" read as if the operation
                    // did not exist, and `char.try_from` is not something a
                    // reader finds by guessing.
                    // B-2026-10-15-58: Rust's `f64.from_bits(bits)` is the
                    // integer method `bits.bits_as_f64()` here, the inverse
                    // of `x.to_bits()`; the rewrite is the fix.
                    if matches!(type_name.as_str(), "f64" | "f32")
                        && method == "from_bits"
                        && args.len() == 1
                    {
                        let to = format!("bits_as_{type_name}");
                        let arg = &args[0].value;
                        let rendered = crate::formatter::render_expr(arg);
                        let receiver = match arg.kind {
                            ExprKind::Identifier(_)
                            | ExprKind::Call { .. }
                            | ExprKind::MethodCall { .. }
                            | ExprKind::FieldAccess { .. } => rendered,
                            _ => format!("({rendered})"),
                        };
                        self.type_error_with_fix_it(
                            format!(
                                "no associated function 'from_bits' on type '{type_name}': an \
                                 integer's bits are reinterpreted as a float with the integer \
                                 method `bits.{to}()`, the inverse of `x.to_bits()`"
                            ),
                            *span,
                            TypeErrorKind::NoMethodFound,
                            FixIt {
                                span: *span,
                                replacement: format!("{receiver}.{to}()"),
                            },
                        );
                        return Some(if type_name == "f64" {
                            Type::Float(FloatSize::F64)
                        } else {
                            Type::Float(FloatSize::F32)
                        });
                    }
                    // Kata 2129: Rust's `char::from_u32(n)` is an `Option`;
                    // `char.try_from(n).ok()` is the same value here, so the
                    // rewrite is the fix wherever the call stands.
                    if type_name == "char" && method == "from_u32" && args.len() == 1 {
                        let rendered = crate::formatter::render_expr(&args[0].value);
                        self.type_error_with_fix_it(
                            "no associated function 'from_u32' on type 'char'; write \
                             `char.try_from(n)`, which takes a `u32` code point and returns \
                             a `Result`, and `.ok()` makes it the `Option` Rust's \
                             `from_u32` returns"
                                .to_string(),
                            *span,
                            TypeErrorKind::NoMethodFound,
                            FixIt {
                                span: *span,
                                replacement: format!("char.try_from({rendered}).ok()"),
                            },
                        );
                        return Some(Type::Named {
                            name: "Option".to_string(),
                            args: vec![Type::Char],
                        });
                    }
                    let is_int = type_name.starts_with('i') || type_name.starts_with('u');
                    let hint = match (type_name.as_str(), method) {
                        (_, "max_value") if is_int => format!("; write `{type_name}.MAX`"),
                        (_, "min_value") if is_int => format!("; write `{type_name}.MIN`"),
                        (_, "Parse" | "TryParse" | "parseInt" | "valueOf") => format!(
                            "; that is C#'s and Java's: Kāra parses with `{type_name}.parse(s)`, \
                             a `Result` that is `Err` where they throw"
                        ),
                        ("char", "from_u32") => "; write `char.try_from(n)`, which takes a \
                             `u32` code point and returns a `Result`"
                            .to_string(),
                        _ => String::new(),
                    };
                    self.type_error(
                        format!("no associated function '{method}' on type '{type_name}'{hint}"),
                        *span,
                        TypeErrorKind::NoMethodFound,
                    );
                    return Some(Type::Error);
                }
                // Known type but no matching method — fall through so the
                // existing "method not found" diagnostic fires below.
            }
        }
        None
    }

    /// Type a concrete-type UFCS call — `TypeName[Args].method(..)`.
    ///
    /// The parser disambiguates this to a single-segment
    /// `Path { generic_args: Some(..) }` receiver; dispatch routes through
    /// `find_methods_with_args` so impl-level bounds discharge against the
    /// explicit type-args, then substitutes each impl-level generic param
    /// with its concrete arg before validating the call arguments.
    ///
    /// Returns `None` when the receiver is not such a path, leaving the
    /// call to later links in the `infer_method_call` chain.
    /// Type of `<enum>.try_from(v)` — design.md § Enum Discriminant Runtime
    /// Surface's auto-generated `impl TryFrom[intN] for Foo`
    /// (B-2026-08-21-26).
    ///
    /// The spec grants this to C-like enums with a DECLARED `#[repr(intN)]`
    /// and to no others, so there are two distinct refusals rather than one
    /// generic "no method", and each names the reason the spec gives:
    ///
    ///   * a PAYLOAD enum is absent from the discriminant table by
    ///     construction (`record_enum_discriminant_surface` skips it), because
    ///     the compiler may elide or move its tag — same v1 restriction that
    ///     excludes it from `.discriminant()`;
    ///   * a C-like enum with NO `#[repr]` is in the table (its variants take
    ///     declaration positions) but `repr_declared` is false. `.discriminant()`
    ///     is still granted there — reading a local property is fine — but the
    ///     INBOUND direction is not, because the compiler-chosen discriminant
    ///     space is not stable across versions, so a value that maps today may
    ///     not tomorrow. That asymmetry is the spec's, and it is why the table
    ///     records `repr_declared` at all.
    pub(super) fn infer_enum_try_from(
        &mut self,
        type_name: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let Some(disc) = self.enum_discriminants.get(type_name).cloned() else {
            for arg in args {
                self.infer_expr(&arg.value);
            }
            self.type_error(
                format!(
                    "'{type_name}' has payload-carrying variants, and `try_from` is generated \
                     for C-like (payload-free) enums only — the compiler may elide, reorder or \
                     move a payload enum's tag, so there is no stable integer to convert from. \
                     Write an explicit `fn from_tag(v: u8) -> Option[{type_name}]` with a \
                     `match` instead"
                ),
                *span,
                TypeErrorKind::NoMethodFound,
            );
            return Type::Error;
        };
        if !disc.repr_declared {
            for arg in args {
                self.infer_expr(&arg.value);
            }
            self.type_error(
                format!(
                    "'{type_name}' has no `#[repr(intN)]`, and `try_from` is generated only for \
                     enums that declare one — without it the discriminant values are chosen by \
                     the compiler and may shift between versions, so converting an integer back \
                     to a variant would be reading a number nobody promised. Add \
                     `#[repr(u8)]` (or the width you mean) to '{type_name}', or write an \
                     explicit `match`. `.discriminant()` is still available: reading the current \
                     value is a local property, but round-tripping through it is not"
                ),
                *span,
                TypeErrorKind::NoMethodFound,
            );
            return Type::Error;
        }
        if args.len() != 1 {
            self.type_error(
                format!(
                    "{type_name}.try_from expects 1 argument, got {}",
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
        let repr_ty = Self::int_type_named(&disc.repr);
        // An unsuffixed literal (`E.try_from(9)`, `E.try_from(-5)`) is a
        // value of the repr type, as at any other parameter of that type
        // (B-2026-11-16-237); a typed value must already be one.
        let a = &args[0].value;
        let literal = match &a.kind {
            ExprKind::Integer(_, None) => true,
            ExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => matches!(operand.kind, ExprKind::Integer(_, None)),
            _ => false,
        };
        let arg_ty = if literal {
            match self.check_expr(a, &repr_ty) {
                Type::Error => Type::Error,
                _ => {
                    self.record_expr_type(&a.span, &repr_ty);
                    repr_ty.clone()
                }
            }
        } else {
            self.infer_expr(a)
        };
        if arg_ty == Type::Error {
            return Type::Error;
        }
        // The argument must be the repr type EXACTLY, and this is checked here
        // rather than left to `check_assignable`, which admits the mismatch
        // silently. A narrower integer would widen and a wider one would
        // truncate, and either turns "is this a declared variant?" into a
        // question about a different value than the caller asked about — the
        // one thing a conversion whose entire job is range-checking must not
        // do quietly.
        let arg_bare = Self::peel_refs_for_try_from(&arg_ty);
        if arg_bare != repr_ty {
            self.type_error(
                format!(
                    "`{type_name}.try_from` expects its `#[repr]` type `{}`, got `{}` — an \
                     implicit conversion here would range-check a DIFFERENT value than the one \
                     passed. Write `{} as {}` if that is what you mean",
                    disc.repr,
                    type_display(&arg_ty),
                    type_display(&arg_ty),
                    disc.repr,
                ),
                args[0].value.span,
                TypeErrorKind::TypeMismatch,
            );
            return Type::Error;
        }
        Type::Named {
            name: "Result".to_string(),
            args: vec![
                Type::Named {
                    name: type_name.to_string(),
                    args: Vec::new(),
                },
                Type::Named {
                    name: "DiscriminantError".to_string(),
                    args: vec![repr_ty],
                },
            ],
        }
    }

    /// `ref`/`mut ref` peeled off an argument type, so a borrowed integer is
    /// compared at its bare width rather than rejected for its binding mode.
    /// The type `T.default()` builds when `T` names a scalar, `String` or a
    /// standard collection (B-2026-10-13-27), with fresh variables for a
    /// collection's element types.
    /// `Result[T, ParseError]` for `T.parse(s)` on the library, where `T`
    /// is a number type with a native parse: the error type is the second
    /// argument of the library helper's result (B-2026-10-12-6). `None`
    /// off the library, or for a type the helpers do not cover.
    pub(super) fn library_parse_result(&self, type_name: &str) -> Option<Type> {
        if !self.library_methods_from_source {
            return None;
        }
        let helper = match type_name {
            "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8" | "u16" | "u32" | "u64"
            | "u128" | "usize" => "parse_result_int",
            "f32" | "f64" => "parse_result_float",
            _ => return None,
        };
        let Type::Named { name, args } = &self.env.functions.get(helper)?.return_type else {
            return None;
        };
        if name != "Result" || args.len() != 2 {
            return None;
        }
        Some(Type::Named {
            name: "Result".to_string(),
            args: vec![self.primitive_type(type_name)?, args[1].clone()],
        })
    }

    pub(super) fn builtin_default_type(&mut self, type_name: &str) -> Option<Type> {
        if let Some(t) = self.primitive_type(type_name) {
            return matches!(
                t,
                Type::Int(_) | Type::UInt(_) | Type::Float(_) | Type::Bool | Type::Char | Type::Str
            )
            .then_some(t);
        }
        // A `Map` / `Set`'s last slot is its hasher, inferred like the rest
        // (B-2026-10-25-31).
        let arity = match type_name {
            "Vec" | "VecDeque" | "SortedSet" | "Option" => 1,
            "Set" | "SortedMap" => 2,
            "Map" => 3,
            _ => return None,
        };
        let args = (0..arity).map(|_| self.env.fresh_type_var()).collect();
        Some(Type::Named {
            name: type_name.to_string(),
            args,
        })
    }

    fn peel_refs_for_try_from(t: &Type) -> Type {
        match t {
            Type::Ref(inner) | Type::MutRef(inner) => Self::peel_refs_for_try_from(inner),
            other => other.clone(),
        }
    }

    /// The `Type` for a repr head name from the discriminant table. The table
    /// only ever holds the eight integer heads plus the conservative `u32`
    /// default, so the fallback is unreachable rather than lossy.
    fn int_type_named(repr: &str) -> Type {
        match repr {
            "i8" => Type::Int(IntSize::I8),
            "i16" => Type::Int(IntSize::I16),
            "i32" => Type::Int(IntSize::I32),
            "i64" => Type::Int(IntSize::I64),
            "u8" => Type::UInt(UIntSize::U8),
            "u16" => Type::UInt(UIntSize::U16),
            "u64" => Type::UInt(UIntSize::U64),
            _ => Type::UInt(UIntSize::U32),
        }
    }

    pub(super) fn try_path_receiver_method(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Option<Type> {
        // The parser disambiguates `TypeName[…].method(` to a single-segment
        // `Path { generic_args: Some(...) }` object; here we route through
        // `find_methods_with_args` so impl-level bounds discharge against
        // the explicit type-args, then substitute each impl-level generic
        // param with its concrete arg in the sig before validating call args.
        // (Sub-item 5B of `phase-4-interpreter.md` § method resolution;
        // canonical entry at `phase-2-parser-ast.md` § "Path expression with
        // generic args — concrete-type UFCS support".)
        if let ExprKind::Path {
            segments,
            generic_args: Some(generic_args),
        } = &object.kind
        {
            if segments.len() == 1 {
                let type_name = segments[0].clone();
                self.check_container_hasher_at(&type_name, object.span);
                // Concrete-type UFCS at slice 1b widens generic_args to
                // `Vec<GenericArg>`; the dispatch surface still consumes
                // type args only — const-arg binding for UFCS calls
                // lands when slice 3's call-site solver threads the
                // substitution through. Const-args at this position are
                // ignored for dispatch but still parsed so the shape
                // round-trips cleanly.
                //
                // A type with `const` parameters has its arguments lowered
                // by position, the enclosing item's parameters in scope
                // (`Buf[i64, M]` inside `impl[const M: i64] ..`): dispatch
                // reads the type positions, and the impl's parameters bind
                // all of them, so `Buf[i64, 3].fill(7)` returns the
                // `Array[i64, 3]` its `-> Array[T, N]` names
                // (B-2026-11-27-9).
                let const_positions = self.env.const_param_positions.get(&type_name).cloned();
                let positional: Option<Vec<Type>> = match &const_positions {
                    Some(ps) if ps.iter().any(|&c| c) && ps.len() == generic_args.len() => {
                        let scope = self
                            .node_generic_frames
                            .get(self.current_generic_frame as usize)
                            .cloned()
                            .unwrap_or_default();
                        let all = self.lower_generic_args_named(
                            &Some(generic_args.clone()),
                            &scope,
                            Some(&type_name),
                        );
                        (all.len() == ps.len()).then_some(all)
                    }
                    _ => None,
                };
                let mut target_args: Vec<Type> = match (&positional, &const_positions) {
                    (Some(all), Some(ps)) => all
                        .iter()
                        .zip(ps)
                        .filter(|(_, &c)| !c)
                        .map(|(t, _)| t.clone())
                        .collect(),
                    _ => generic_args
                        .iter()
                        .filter_map(|a| match a {
                            GenericArg::Type(t) => Some(self.lower_type_expr(t, &[])),
                            GenericArg::Const(_) => None,
                            // Shape args are ignored for dispatch (Dim/Shape
                            // kind system lands in Phase 11 Q1).
                            GenericArg::Shape(_) => None,
                        })
                        .collect(),
                };
                // `Map[K, V, H].new()`: the hasher the parser took off the
                // receiver is the type's last argument (B-2026-10-25-31).
                if crate::typechecker::types::hasher_slot(&type_name) == Some(target_args.len()) {
                    target_args.extend(self.recorded_hasher(object.span, &[]));
                }
                self.record_method_callee(
                    SpanKey::from_span(span),
                    format!("{}.{}", type_name, method),
                );
                let candidates: Vec<(ImplInfo, FunctionSig)> = self
                    .env
                    .find_methods_with_args(&type_name, &target_args, method)
                    .into_iter()
                    .map(|(imp, sig)| (imp.clone_without_methods(), sig.clone()))
                    .collect();
                if let [(imp, _)] = candidates.as_slice() {
                    if imp.trait_name.is_none() {
                        self.check_cross_module_method_access(&type_name, method, span);
                    }
                }
                // Slice 5C of the method-resolution CR — see
                // `phase-4-interpreter.md` § method-resolution sub-item 5C.
                // `find_methods_with_args` already applies the inherent-
                // beats-trait priority partition + bounds-discharge filter
                // (slices 1 + 3); a length-≥2 result here means multiple
                // candidates of the same priority tier survived. The
                // user must pick a specific UFCS form (`TraitName.method(...)`)
                // to disambiguate. Mirrors slice 3's receiver-form
                // `AmbiguousMethod` (E0239) but uses `AmbiguousAssocFn`
                // (E0233) to match slice 3.5 and slice 5A's framing —
                // type-prefixed dispatch is the natural disambiguation
                // form for UFCS.
                if candidates.len() > 1 {
                    let receiver_display = if target_args.is_empty() {
                        type_name.clone()
                    } else {
                        format!(
                            "{}[{}]",
                            type_name,
                            target_args
                                .iter()
                                .map(type_display)
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    };
                    let candidate_lines: Vec<String> = candidates
                        .iter()
                        .map(|(imp, sig)| {
                            let dispatcher = imp
                                .trait_name
                                .clone()
                                .unwrap_or_else(|| imp.target_type.clone());
                            let subs: HashMap<String, SubstValue> = imp
                                .generic_params
                                .as_ref()
                                .map(|gp| {
                                    gp.params
                                        .iter()
                                        .zip(target_args.iter())
                                        .map(|(p, t)| (p.name.clone(), SubstValue::Type(t.clone())))
                                        .collect()
                                })
                                .unwrap_or_default();
                            let params_display = sig
                                .params
                                .iter()
                                .map(|p| type_display(&substitute_type_params(p, &subs)))
                                .collect::<Vec<_>>()
                                .join(", ");
                            let return_display =
                                type_display(&substitute_type_params(&sig.return_type, &subs));
                            format!(
                                "    `{}.{}({})` -> {}{}",
                                dispatcher,
                                method,
                                params_display,
                                return_display,
                                self.impl_method_effects_text(imp, method),
                            )
                        })
                        .collect();
                    self.type_error(
                        format!(
                            "ambiguous method '{}' on `{}`: \
                             multiple candidates apply. Use UFCS to disambiguate:\n{}",
                            method,
                            receiver_display,
                            candidate_lines.join("\n"),
                        ),
                        *span,
                        TypeErrorKind::AmbiguousAssocFn,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                    return Some(Type::Error);
                }
                let target_args: Vec<Type> = positional.unwrap_or(target_args);
                // `Set[i64].from_iter(it)` names no hasher: the default one,
                // which an impl over any hasher binds its `H` to
                // (B-2026-11-21-3).
                let target_args: Vec<Type> = match super::types::hasher_slot(&type_name) {
                    Some(n) if target_args.len() == n => {
                        let mut padded = target_args.to_vec();
                        padded.push(super::types::default_hasher());
                        padded
                    }
                    _ => target_args.to_vec(),
                };
                if let Some((imp, sig)) = candidates.first() {
                    let subs: HashMap<String, SubstValue> = imp
                        .generic_params
                        .as_ref()
                        .map(|gp| {
                            gp.params
                                .iter()
                                .zip(target_args.iter())
                                .map(|(p, t)| (p.name.clone(), SubstValue::Type(t.clone())))
                                .collect()
                        })
                        .unwrap_or_default();
                    let param_types: Vec<Type> = sig
                        .params
                        .iter()
                        .map(|p| substitute_type_params(p, &subs))
                        .collect();
                    let return_ty = substitute_type_params(&sig.return_type, &subs);
                    if args.len() != param_types.len() {
                        self.type_error(
                            format!(
                                "method '{}' expects {} argument(s), found {}",
                                method,
                                param_types.len(),
                                args.len()
                            ),
                            *span,
                            TypeErrorKind::WrongNumberOfArgs,
                        );
                        for arg in args {
                            self.infer_expr(&arg.value);
                        }
                        return Some(return_ty);
                    }
                    let solutions: HashMap<String, Type> = imp
                        .generic_params
                        .as_ref()
                        .map(|gp| {
                            gp.params
                                .iter()
                                .zip(target_args.iter())
                                .map(|(p, t)| (p.name.clone(), t.clone()))
                                .collect()
                        })
                        .unwrap_or_default();
                    // A method with parameters of its own (`from_iter[I]` of
                    // `Vec[String].from_iter(it)`) solves them from the
                    // arguments, as the unqualified call does, its bounds
                    // reading the impl's parameters the receiver pinned
                    // (B-2026-10-29-40).
                    if sig
                        .generic_params
                        .iter()
                        .any(|g| !solutions.contains_key(g))
                    {
                        let saved = self.call_bound_receiver_subs.replace(subs.clone());
                        let ret = self.check_call_args_with_substitution_full(
                            args,
                            &param_types,
                            &return_ty,
                            span,
                            /* apply_call_site_marker = */ false,
                            None,
                            Some(&sig.generic_params),
                            sig.where_clause.as_ref(),
                            span,
                        );
                        self.call_bound_receiver_subs = saved;
                        self.record_call_type_subs(span, &solutions);
                        return Some(ret);
                    }
                    for (arg, param) in args.iter().zip(param_types.iter()) {
                        let arg_ty = self.infer_expr(&arg.value);
                        self.check_assignable(param, &arg_ty, arg.value.span);
                        self.warn_partial_move_of_drop_struct(&arg.value, param);
                    }
                    // B-2026-09-25-20 — record the pinned impl params as this
                    // call's instantiation frame, exactly as `infer_call` does
                    // for the unqualified `Ho.mk(x)`. Codegen re-forms
                    // `Ho[R].mk(x)` into that two-segment call at THIS span and
                    // reads the frame to name `T`; with no frame it fell back to
                    // a structural mangle whose monomorph skipped the entry deep
                    // copy, so the callee and the caller's argument temp both
                    // freed one heap field.
                    self.record_call_type_subs(span, &solutions);
                    return Some(return_ty);
                }
                // No matching impl-table entry. A BUILT-IN container's
                // associated functions do not live in `env.impls` at all: the
                // unqualified `Vec.new()` parses as a CALL over a two-segment
                // path (`Path(["Vec", "new"])`) and is answered by
                // `infer_call`'s constructor arm, which hands back
                // `Vec[<fresh type var>]` and lets inference settle the
                // element. The qualified `Vec[i64].new()` parses as a
                // METHOD CALL whose receiver is a one-segment path carrying
                // generic args, so it never reached that arm and died here
                // instead (B-2026-08-22-17).
                //
                // That was harmless while the qualified form was a niche
                // spelling. B-2026-08-21-53 made it THE documented way to pin a
                // type, at which point the spec was telling users to write a
                // form that failed on `Vec`, `Map` and `Channel` — the types
                // most likely to need pinning, since their element cannot
                // always be inferred from context.
                //
                // So delegate rather than re-implement: rebuild the call in the
                // two-segment form the builtin arm already understands, infer
                // it, and then PIN the result's inferred args to the ones the
                // user wrote by unifying against the receiver's own type. That
                // keeps one implementation of every builtin constructor
                // (`new`, `with_capacity`, the fallible `try_*` companions,
                // `Channel`'s tuple return) instead of a second copy that
                // would drift from the first.
                // B-2026-09-12-16 — a USER ENUM's variant constructor, which
                // needs the identical delegation for the identical reason.
                //
                // `Option` and `Result` are in `is_builtin_container_head`, so
                // `Option[R].Some(x)` has been accepted here all along; a user
                // enum was refused only because its name is not in that list.
                // That is the whole of the seeded-vs-user split the row
                // measured — not, as it guessed, a separate arm upstream
                // accepting the seeded pair.
                //
                // It matters beyond ergonomics: B-2026-08-21-53 made the
                // qualified form THE documented way to pin type arguments, and
                // a user enum with a payload had no way to spell the pin at all
                // — `Ho.Full(x)` takes whatever inference gives it and
                // `Ho[R].Full(x)` was rejected.
                //
                // The gate is a POSITIVE test (the receiver names an enum and
                // the method names one of its variants), not a fallthrough, for
                // the reason `is_builtin_container_head`'s own doc gives:
                // a failed delegation reports against the name it rebuilt, so
                // speculatively delegating an unknown head would emit a
                // diagnostic about a name the user did not write instead of the
                // focused `no method` message below.
                let is_user_enum_variant_ctor = self
                    .env
                    .enums
                    .get(type_name.as_str())
                    .is_some_and(|e| e.variants.iter().any(|(v, _)| v == method));
                if is_builtin_container_head(&type_name) || is_user_enum_variant_ctor {
                    let delegated_callee = Expr {
                        id: crate::ids::NodeId::DUMMY,
                        kind: ExprKind::Path {
                            segments: vec![type_name.clone(), method.to_string()],
                            generic_args: None,
                        },
                        span: object.span,
                    };
                    let ret = self.infer_call(&delegated_callee, args, span);
                    if ret == Type::Error {
                        // The builtin arm already reported against its own
                        // name; adding a second diagnostic for the same call
                        // would only be noise.
                        return Some(Type::Error);
                    }
                    // Pin the explicit args by UNIFYING, not by checking. The
                    // constructor hands back `Vec[?T0]`, and binding `?T0` to
                    // the `i64` the user wrote is the entire point of the
                    // qualified spelling — `check_assignable` would instead
                    // report `expected 'Vec[i64]', found 'Vec[?T0]'`, which is
                    // exactly the metavar it is supposed to be solving.
                    //
                    // A pin the constructor cannot satisfy (`String[i64].new()`,
                    // or the wrong arity) fails unification and is reported
                    // here, so a nonsense qualification is still rejected.
                    if !target_args.is_empty() {
                        let pinned = Type::Named {
                            name: type_name.clone(),
                            args: target_args.clone(),
                        };
                        // The constructor of `Map[K, V, H]` builds a table
                        // with that hasher: its result takes `H`.
                        let ret = match (ret, crate::typechecker::types::hasher_slot(&type_name)) {
                            (Type::Named { name, mut args }, Some(base))
                                if name == type_name
                                    && args.len() == base
                                    && target_args.len() == base + 1 =>
                            {
                                args.push(target_args[base].clone());
                                Type::Named { name, args }
                            }
                            (ret, _) => ret,
                        };
                        // `Channel[i64].new()` is why this is two-step. Most
                        // builtin constructors return a value NAMED after the
                        // head (`Vec.new() -> Vec[?T]`), so unifying
                        // `Head[args]` against the result binds the metavars
                        // directly. `Channel.new()` does not: it returns
                        // `(Sender[?T], Receiver[?T])`, where the head name
                        // appears nowhere and the pinned element sits inside a
                        // tuple. Unifying against `Channel[i64]` there reports a
                        // mismatch on a call that is perfectly well-formed.
                        //
                        // So fall back to pairing the explicit args with the
                        // result's own free metavars in order. One distinct
                        // metavar shared by `Sender` and `Receiver` pairs with
                        // the single `i64`, and binding it once fixes both —
                        // which is exactly the meaning of `Channel[i64]`.
                        let head_named = matches!(
                            &ret,
                            Type::Named { name, .. } if *name == type_name
                        );
                        let pinned_ok = if head_named {
                            crate::typechecker::inference::unify_types(
                                &pinned,
                                &ret,
                                &mut self.env.substitutions,
                                &mut self.env.const_substitutions,
                            )
                        } else {
                            let vars = ordered_free_type_vars(&ret);
                            vars.len() == target_args.len()
                                && vars.iter().zip(target_args.iter()).all(|(v, t)| {
                                    crate::typechecker::inference::unify_types(
                                        v,
                                        t,
                                        &mut self.env.substitutions,
                                        &mut self.env.const_substitutions,
                                    )
                                })
                        };
                        if !pinned_ok {
                            self.type_error(
                                format!(
                                    "cannot construct `{}` as `{}`",
                                    type_display(&ret),
                                    type_display(&pinned)
                                ),
                                *span,
                                TypeErrorKind::TypeMismatch,
                            );
                            return Some(Type::Error);
                        }
                        // The expression's type is the CONSTRUCTOR's result, not
                        // the receiver spelling: `Channel[i64].new()` evaluates
                        // to `(Sender[i64], Receiver[i64])`, and handing back
                        // `Channel[i64]` would make the tuple destructuring
                        // below it fail. `pinned` is returned only when the head
                        // genuinely names the result type.
                        if head_named {
                            return Some(pinned);
                        }
                        // The name maps only supply display names for vars
                        // that stay UNRESOLVED; these came from
                        // `env.fresh_type_var()` and were just bound, so there
                        // are no names to carry and empty maps are correct.
                        return Some(crate::typechecker::inference::resolve_type_vars(
                            &ret,
                            &self.env.substitutions,
                            &HashMap::new(),
                            &self.env.const_substitutions,
                            &HashMap::new(),
                        ));
                    }
                    return Some(ret);
                }
                // B-2026-11-14-6 — name the receiver as written, and point a
                // `Vec` constructor on `Array[T, N]` at the repeat literal.
                let receiver = receiver_as_written(&type_name, generic_args, &target_args);
                let mut message = format!("no method '{method}' on `{receiver}`");
                let mut fix_it = None;
                if type_name == "Array" && matches!(method, "filled" | "new" | "with_capacity") {
                    // The length as written; only a literal one is fixed,
                    // since a named constant may not be in scope as a value.
                    let (len, len_literal) = match generic_args.get(1) {
                        Some(GenericArg::Const(e)) => match &e.kind {
                            ExprKind::Integer(n, _) => (Some(n.to_string()), true),
                            ExprKind::Identifier(n) => (Some(n.clone()), false),
                            _ => (None, false),
                        },
                        // A named constant parses in type position.
                        Some(GenericArg::Type(t)) => match &t.kind {
                            TypeKind::Path(p) if p.segments.len() == 1 => {
                                (Some(p.segments[0].clone()), false)
                            }
                            _ => (None, false),
                        },
                        _ => (None, false),
                    };
                    let elem = (method == "filled" && args.len() == 1)
                        .then(|| target_args.first())
                        .flatten()
                        .and_then(|t| repeat_element_text(&args[0].value, t));
                    let shown = format!(
                        "[{}; {}]",
                        elem.as_deref().unwrap_or("v"),
                        len.as_deref().unwrap_or("N")
                    );
                    message.push_str(&format!(
                        ": `{receiver}` is a fixed array, built with the repeat literal \
                         `[v; N]` (here `{shown}`); `Vec.filled(n, v)` is the growable form"
                    ));
                    if elem.is_some() && len_literal {
                        fix_it = Some(FixIt {
                            span: *span,
                            replacement: shown,
                        });
                    }
                }
                match fix_it {
                    Some(fix) => self.type_error_with_fix_it(
                        message,
                        *span,
                        TypeErrorKind::NoMethodFound,
                        fix,
                    ),
                    None => self.type_error(message, *span, TypeErrorKind::NoMethodFound),
                }
                for arg in args {
                    self.infer_expr(&arg.value);
                }
                return Some(Type::Error);
            }
        }
        None
    }
}

/// Built-in container heads whose associated functions are answered by
/// `infer_call`'s constructor arms rather than by an `env.impls` entry, so a
/// qualified `Head[Args].method(..)` call has to be routed there instead of
/// resolved against the impl table (B-2026-08-22-17).
///
/// Kept as an explicit list rather than "try the delegation and see": a failed
/// delegation emits its own diagnostic, so speculatively delegating an unknown
/// head would report against a name the user did not write before this arm
/// could produce its own focused message.
fn is_builtin_container_head(name: &str) -> bool {
    matches!(
        name,
        "Vec"
            | "VecDeque"
            | "Map"
            | "SortedMap"
            | "Set"
            | "SortedSet"
            | "String"
            | "Channel"
            | "Option"
            | "Result"
            | "Atomic"
            | "Mutex"
    )
}

/// Free metavars of `ty` in first-appearance order, deduplicated.
///
/// Used to pin a qualified builtin constructor whose result is not named after
/// the head — `Channel.new() -> (Sender[?T], Receiver[?T])`. Order and dedup
/// both matter: `Channel[i64]` supplies ONE argument for ONE distinct metavar
/// that occurs twice, and pairing positionally without dedup would see two.
fn ordered_free_type_vars(ty: &Type) -> Vec<Type> {
    fn walk(t: &Type, out: &mut Vec<Type>) {
        match t {
            Type::TypeVar(id) => {
                if !out.iter().any(|s| matches!(s, Type::TypeVar(i) if i == id)) {
                    out.push(t.clone());
                }
            }
            Type::Named { args, .. } => args.iter().for_each(|a| walk(a, out)),
            Type::Ref(i) | Type::MutRef(i) => walk(i, out),
            Type::Tuple(ts) => ts.iter().for_each(|t| walk(t, out)),
            Type::Array { element, .. } | Type::Slice { element, .. } => walk(element, out),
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
                params.iter().for_each(|p| walk(p, out));
                walk(return_type, out);
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(ty, &mut out);
    out
}

/// `Array[i64, 26]` as the user wrote it: type arguments through
/// `type_display`, a literal or named constant argument verbatim.
fn receiver_as_written(type_name: &str, generic_args: &[GenericArg], types: &[Type]) -> String {
    let mut types = types.iter();
    let parts: Vec<String> = generic_args
        .iter()
        .map(|a| match a {
            GenericArg::Type(_) => types.next().map_or_else(|| "_".to_string(), type_display),
            GenericArg::Const(e) => match &e.kind {
                ExprKind::Integer(n, _) => n.to_string(),
                ExprKind::Identifier(n) => n.clone(),
                _ => "…".to_string(),
            },
            GenericArg::Shape(_) => "[…]".to_string(),
        })
        .collect();
    format!("{type_name}[{}]", parts.join(", "))
}

/// The element of the `[v; N]` that replaces `Array[T, N].filled(v)`, when it
/// can be rendered from the AST and keeps the element type `T`: an unsuffixed
/// integer literal takes `T`'s suffix unless `T` is the default `i64`.
fn repeat_element_text(arg: &Expr, elem: &Type) -> Option<String> {
    match &arg.kind {
        ExprKind::Integer(v, Some(s)) => Some(format!("{v}{}", format!("{s:?}").to_lowercase())),
        ExprKind::Integer(v, None) => match elem {
            Type::Int(IntSize::I64) => Some(v.to_string()),
            Type::Int(_) | Type::UInt(_) => Some(format!("{v}{}", type_display(elem))),
            _ => None,
        },
        ExprKind::Bool(b) if matches!(elem, Type::Bool) => Some(b.to_string()),
        // A named value is repeated by copy, so only a scalar element is
        // offered; `[s; 3]` of a `String` would be refused.
        ExprKind::Identifier(n)
            if matches!(
                elem,
                Type::Int(_) | Type::UInt(_) | Type::Float(_) | Type::Bool | Type::Char
            ) =>
        {
            Some(n.clone())
        }
        _ => None,
    }
}

/// `Vec[u8]`, `Array[u8, N]` or `Slice[u8]`, through any references: bytes
/// a Rust `fs::write` would take.
fn is_bytes(t: &Type) -> bool {
    let mut t = t;
    while let Type::Ref(inner) | Type::MutRef(inner) = t {
        t = inner;
    }
    let byte = |e: &Type| matches!(e, Type::UInt(UIntSize::U8));
    match t {
        Type::Named { name, args } if name == "Vec" && args.len() == 1 => byte(&args[0]),
        Type::Array { element, .. } | Type::Slice { element, .. } => byte(element),
        _ => false,
    }
}
