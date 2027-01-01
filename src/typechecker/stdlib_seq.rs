//! String / slice method-inference dispatch.
//!
//! Houses sort-comparator and sort-key-closure validation plus the
//! per-method return-type synthesizers for `String` and `Slice[T]`
//! (read-only and mutable surfaces both).

use crate::ast::*;
use crate::token::Span;

use super::types::{type_display, IntSize, Type, UIntSize};
use super::TypeErrorKind;

/// A `String`-valued argument, possibly behind a `ref` / `mut ref` borrow.
///
/// String methods that read their argument's bytes (`push_str`, `contains`,
/// `starts_with`) accept an owned `String` *or* a borrow of one — the callee
/// only copies/scans the bytes, so there is no ownership reason to demand a
/// move. This is squarely the self-hosted lexer's shape: it appends borrowed
/// keyword/identifier text into an output buffer and prefix-checks against
/// borrowed source slices, so a bare `Type::Str`-only check rejected the
/// lexer's natural call sites (surfaced by kata-katas #722 remove-comments,
/// whose `buffer.push_str(name)` with `name: ref String` was rejected by
/// `karac build` while `karac run` only warned).
pub(super) fn is_str_like(ty: &Type) -> bool {
    match ty {
        Type::Str | Type::Error => true,
        // `StringSlice` is a borrowed view over a `String`'s UTF-8 bytes
        // (same `{ptr,len,cap}` layout, `cap == 0`), so it is accepted
        // anywhere a String substring/separator argument is — `contains`,
        // `split`, `starts_with`, `find` (design.md § StringSlice).
        Type::Named { name, .. } if name == "StringSlice" => true,
        Type::Ref(inner) | Type::MutRef(inner) => is_str_like(inner),
        _ => false,
    }
}

/// `String`'s building methods (docs/library/strings.md § Building: `String`
/// only), which a `Str` view does not have (B-2026-11-06-31).
pub(crate) const STRING_BUILDING_METHODS: &[&str] = &[
    "clear", "extend", "pop", "push", "push_str", "reserve", "truncate",
];
impl<'a> super::TypeChecker<'a> {
    /// Validate a `sort_by` / `sorted_by` comparator argument against the
    /// `Fn(elem, elem) -> Ordering` shape. Pushes the expected function
    /// type down into the closure via `check_expr` so closure-parameter
    /// types are inferred from the element type rather than left as fresh
    /// metavars (today's silent-fall-through path) — a wrong-shape
    /// comparator (`xs.sort_by(|a| a)`, `xs.sort_by(|a, b| a)`, or a
    /// `Fn` value of the wrong arity / return type) now produces a
    /// TypeMismatch at the closure expression instead of runtime-panicking
    /// when the interpreter invokes it with two args / consumes the
    /// non-Ordering return.
    pub(super) fn check_sort_comparator(
        &mut self,
        elem: &Type,
        arg: &CallArg,
        method: &str,
        span: &Span,
    ) {
        let expected = Type::Function {
            cross_task: Default::default(),
            params: vec![elem.clone(), elem.clone()],
            return_type: Box::new(Type::Named {
                name: "Ordering".to_string(),
                args: Vec::new(),
            }),
        };
        let _ = (method, span); // method / span carried for future diagnostic refinement
        self.check_expr(&arg.value, &expected);
    }

    /// Validate a `sort_by_key` / `sorted_by_key` key-function argument
    /// against `Fn(elem) -> K` and verify the inferred `K` satisfies `Ord`.
    /// `K` is a fresh metavar pushed down through `check_expr`; once the
    /// closure body unifies it to a concrete type, an Ord bound check
    /// rejects key types (raw floats, function values, etc.) that lack
    /// total ordering. Generic `K` (still a TypeVar after resolution)
    /// flows through without an Ord assertion — the bound will be
    /// rechecked at monomorphization.
    pub(super) fn check_sort_key_closure(
        &mut self,
        elem: &Type,
        arg: &CallArg,
        method: &str,
        span: &Span,
    ) {
        // `Fn(elem) -> K` where K is a placeholder the closure body solves.
        // Use `Type::TypeParam` not `Type::TypeVar`: `types_compatible` treats
        // TypeParam permissively so the `check_assignable` step doesn't fire
        // a spurious "expected K, found <body_ty>" diagnostic. After
        // `check_expr` returns the inferred closure type, read the resolved
        // body type out of the Function shape and check the Ord bound on it.
        // Pattern lifted from `Iterator.map`'s pushdown at infer_iterator_method.
        let placeholder = Type::TypeParam("__sort_by_key_K".to_string());
        let expected = Type::Function {
            cross_task: Default::default(),
            params: vec![elem.clone()],
            return_type: Box::new(placeholder),
        };
        let actual_ty = self.check_expr(&arg.value, &expected);
        let resolved_k = match actual_ty {
            Type::Function { return_type, .. } | Type::OnceFunction { return_type, .. } => {
                *return_type
            }
            _ => return,
        };
        // Float keys are accepted for `sort_by_key` specifically, even
        // though `type_supports_ord` returns false for them (floats fail Eq
        // under standard IEEE 754 semantics — NaN ≠ NaN). The codegen
        // lowering dispatches float keys to a `karac_float_cmp` runtime
        // call that uses bit-level total-order semantics (the equivalent
        // of Rust's `f64::total_cmp` / `f32::total_cmp`: sign-flip the bit
        // pattern, compare as i64) — that gives a well-defined ordering
        // for every float including NaNs without forcing the typechecker
        // to widen `Ord` for other Ord consumers (derive checks,
        // SortedSet, etc.). Documented as a sort_by_key-scoped concession
        // in docs/implementation_checklist/phase-7-codegen.md.
        let key_is_float = matches!(resolved_k, Type::Float(_));
        if !matches!(
            resolved_k,
            Type::TypeParam(_) | Type::TypeVar(_) | Type::Error
        ) && !key_is_float
            && !self.type_supports_ord(&resolved_k)
        {
            self.type_error(
                format!(
                    "{}: key closure return type '{}' does not implement Ord",
                    method,
                    type_display(&resolved_k)
                ),
                *span,
                TypeErrorKind::TraitBoundNotSatisfied,
            );
        }
    }

    /// Infer the return type of a method call on `String` (`Type::Str`).
    /// Called from `infer_method_call` when the object type is `Type::Str`.
    pub(super) fn infer_str_method(&mut self, method: &str, args: &[CallArg], span: &Span) -> Type {
        self.infer_text_method("String", method, args, span)
    }

    /// A building method (docs/library/strings.md § Building: `String`
    /// only) called on a `Str` view: refused, with the conversion that gives
    /// an owned `String` to build on (B-2026-11-06-31). Every backend has
    /// only `String`'s, so check is where this has to stop.
    pub(super) fn infer_str_view_method(
        &mut self,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        if STRING_BUILDING_METHODS.contains(&method) {
            self.type_error(
                format!(
                    "no method '{method}' on type 'Str': a `Str` is a read-only view, and \
                     `{method}` is one of `String`'s building methods; call `.to_string()` \
                     first for an owned `String` (library/strings.md)"
                ),
                *span,
                TypeErrorKind::NoMethodFound,
            );
            for arg in args {
                self.infer_expr(&arg.value);
            }
            return Type::Error;
        }
        self.infer_text_method("Str", method, args, span)
    }

    /// The shared `String` / `Str` method surface; `type_name` is the
    /// receiver as an unknown-method diagnostic names it.
    fn infer_text_method(
        &mut self,
        type_name: &str,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        match method {
            // `s.as_ptr()`: the address of the first of its UTF-8 bytes,
            // with no NUL after them (design.md §15; FF2): a C string
            // still goes through `CString`.
            "as_ptr" => {
                if !args.is_empty() {
                    self.type_error(
                        format!("'as_ptr' takes no arguments, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                Type::Pointer {
                    is_mut: false,
                    inner: Box::new(Type::UInt(UIntSize::U8)),
                }
            }
            // `s.as_str()`: the whole string as a `Str` view
            // (docs/library/strings.md).
            "as_str" => {
                if !args.is_empty() {
                    self.type_error(
                        format!("'as_str' takes no arguments, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                Type::Named {
                    name: "StringSlice".to_string(),
                    args: vec![],
                }
            }
            // `String.to_string()` / `.clone()` → owning copy (`String`). The
            // `Display` trait gives every type a `to_string`; on `String`
            // itself it is the identity copy. Both take no arguments.
            "to_string" | "clone" => {
                if !args.is_empty() {
                    self.type_error(
                        format!("'{method}' takes no arguments"),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                Type::Str
            }
            // `String.to_cstring(ref self) -> Result[CString, NulError]`
            // (design.md § C-String Literals). Copies the receiver's bytes into
            // a fresh owning `CString` buffer with an appended trailing NUL —
            // unless the receiver carries an interior NUL byte, which C would
            // truncate at, in which case it is `Err(NulError.InteriorNul)`. The
            // outbound counterpart of `CStr.to_string()`; both cross the
            // UTF-8 ↔ C-bytes boundary explicitly (no coercion). Codegen lowers
            // it via `karac_runtime_string_to_cstring`; the interpreter scans for
            // an interior NUL and yields a `Value::CString`.
            "to_cstring" => {
                if !args.is_empty() {
                    self.type_error(
                        "'to_cstring' takes no arguments".to_string(),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                // Record the `String.to_cstring` callee so codegen routes it
                // precisely (the same hardcoded-arm pattern as `CStr.<method>`),
                // rather than by method name alone — which would hijack a user
                // type's own `to_cstring` method.
                self.record_method_callee(
                    crate::resolver::SpanKey::from_span(span),
                    "String.to_cstring".to_string(),
                );
                Type::Named {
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
                }
            }
            // Length / emptiness predicates — runtime ships these and the
            // interpreter dispatches them; the typechecker enumeration was
            // catching up per the source comment below. Surfaced 2026-05-22
            // when the `resolve_path_type` rejection of unknown
            // `Type.method(...)` calls made the silent `Type::Error`
            // propagation from `String.from(...)` stop short-circuiting
            // these (downstream `s.len()` started hitting `require_known_method`
            // instead of inheriting Type::Error). Wired here so they pass
            // typecheck cleanly without lint noise.
            "len" => {
                if !args.is_empty() {
                    self.type_error(
                        "'len' takes no arguments".to_string(),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                Type::Int(IntSize::I64)
            }
            "is_empty" => {
                if !args.is_empty() {
                    self.type_error(
                        "'is_empty' takes no arguments".to_string(),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                Type::Bool
            }
            "char_count" => {
                // char_count() -> i64 — O(n) count of Unicode scalar values
                // (design.md § String), the Unicode-aware companion of `len()`'s
                // O(1) byte count. Runtime decodes + counts; interp uses Rust's
                // `chars().count()`.
                if !args.is_empty() {
                    self.type_error(
                        "'char_count' takes no arguments".to_string(),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                Type::Int(IntSize::I64)
            }
            "char_at" => {
                // char_at(i: i64) -> Option[char] — the i-th Unicode scalar
                // value, O(n), `None` past the end (design.md § String:
                // `s[i]` is a compile error; the explicit method makes the O(n)
                // cost visible). The pair to `len()`/`bytes()`'s O(1) byte access.
                if args.len() != 1 {
                    self.type_error(
                        format!("'char_at' expects 1 argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let arg_ty = self.infer_expr(&args[0].value);
                    if !is_integer_argument(&arg_ty) {
                        self.type_error(
                            format!(
                                "'char_at' expects an integer index, found '{}'",
                                type_display(&arg_ty)
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                Type::Named {
                    name: "Option".to_string(),
                    args: vec![Type::Char],
                }
            }
            "contains" => {
                // contains(substr: String) -> bool — runtime ships substring
                // search; the typechecker just enforces the arg shape.
                if args.len() != 1 {
                    self.type_error(
                        format!("'contains' expects 1 argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let arg_ty = self.infer_expr(&args[0].value);
                    if self.char_pattern_for_str(Some("contains"), &args[0].value, &arg_ty) {
                    } else if !is_str_like(&arg_ty) {
                        self.type_error(
                            format!(
                                "'contains' expects a String substring, found '{}'",
                                type_display(&arg_ty)
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                Type::Bool
            }
            "count" => {
                // count(substr: String) -> i64 — non-overlapping occurrences (B-2026-12-24-4).
                if args.len() != 1 {
                    self.type_error(
                        format!("'count' expects 1 argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let arg_ty = self.infer_expr(&args[0].value);
                    if self.char_pattern_for_str(Some("count"), &args[0].value, &arg_ty) {
                    } else if !is_str_like(&arg_ty) {
                        self.type_error(
                            format!(
                                "'count' expects a String substring, found '{}'",
                                type_display(&arg_ty)
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                Type::Int(IntSize::I64)
            }
            "cmp" => {
                // cmp(other: String) -> Ordering — the total byte-lexicographic
                // order, i.e. the method form of the `<`/`>` operators (which
                // already lower through `karac_string_cmp`). `impl Ord for
                // String` IS registered in env_build, but String's method
                // dispatch is a closed list that never consulted the trait
                // impl, so `s.cmp(t)` hard-errored under `karac check`/`build`
                // while `karac run` merely warned-and-computed it — a run/check
                // divergence (bug-ledger B-2026-06-30-13). The interpreter and
                // codegen both compare via the same `karac_string_cmp` byte
                // order that `Vec[String].sort` / `binary_search` use, so the
                // method agrees with the operators and across backends.
                if args.len() != 1 {
                    self.type_error(
                        format!("'cmp' expects 1 argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let arg_ty = self.infer_expr(&args[0].value);
                    if !is_str_like(&arg_ty) {
                        self.type_error(
                            format!(
                                "'cmp' expects a String argument, found '{}'",
                                type_display(&arg_ty)
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                Type::Named {
                    name: "Ordering".to_string(),
                    args: Vec::new(),
                }
            }
            "sorted" => {
                if !args.is_empty() {
                    self.type_error(
                        "'sorted' takes no arguments".to_string(),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                Type::Str
            }
            "sorted_by" => {
                // sorted_by(cmp: Fn(Char, Char) -> Ordering) -> String
                if args.len() != 1 {
                    self.type_error(
                        format!("'sorted_by' expects 1 argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    self.check_sort_comparator(&Type::Char, &args[0], "sorted_by", span);
                }
                Type::Str
            }
            "chars" => {
                // chars() -> Iterator[char]. Peer of design.md § Character type
                // (line 2299): `for c in s` and `s.chars()` both iterate the
                // string's Unicode scalar values. Tree-walk interpreter
                // implements the same in eval_method_call's "chars" arm; a
                // for-loop on a bare String falls back through the same path.
                if !args.is_empty() {
                    self.type_error(
                        "'chars' takes no arguments".to_string(),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                Type::Named {
                    name: "Iterator".to_string(),
                    args: vec![Type::Char],
                }
            }
            "bytes" => {
                // bytes() -> Slice[u8]. design.md § Character type:
                // `s[i]` is rejected with a help suggesting
                // `s.bytes()[i]` for O(1) byte-positional access, vs
                // `s.char_at(i)` for the O(n) Unicode-aware form.
                // Zero-copy view over the String's UTF-8 storage —
                // String's runtime layout is `{ptr, len, cap}`, so a
                // `Slice[u8]` is just the first two fields. Used by
                // ASCII-input katas (atoi #8) to drop the O(n)
                // `Vec[char]` snapshot pattern.
                if !args.is_empty() {
                    self.type_error(
                        "'bytes' takes no arguments".to_string(),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                Type::Slice {
                    element: Box::new(Type::UInt(UIntSize::U8)),
                    mutable: false,
                }
            }
            "split" => {
                // split(sep: String | char) -> Vec[String]. Splits the
                // receiver on every (non-overlapping) occurrence of the
                // separator and returns the pieces, including leading/trailing
                // empty pieces (Rust `str::split` semantics). An empty receiver
                // yields a single empty piece; the separator may be a one-char
                // literal (`line.split(',')`) or a String (`s.split("::")`).
                // Surfaced by examples/weave (CSV ETL) — the canonical
                // row-tokenizing primitive a real pipeline reaches for first;
                // word_count.kara already assumed it existed.
                if args.len() != 1 {
                    self.type_error(
                        format!("'split' expects 1 argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let arg_ty = self.infer_expr(&args[0].value);
                    if !is_str_like(&arg_ty) && !is_char_arg(&arg_ty) {
                        self.type_error(
                            format!(
                                "'split' expects a String or char separator, found '{}'",
                                type_display(&arg_ty)
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                Type::Named {
                    name: "Vec".to_string(),
                    args: vec![Type::Str],
                }
            }
            "windows" => {
                // windows(n: i64) -> Vec[String]. Owned sliding char windows.
                if args.len() != 1 {
                    self.type_error(
                        format!("'windows' expects 1 argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let n_ty = self.infer_expr(&args[0].value);
                    self.check_i64_arg(&args[0].value, &n_ty);
                }
                Type::Named {
                    name: "Vec".to_string(),
                    args: vec![Type::Str],
                }
            }
            "lines" => {
                // lines() -> Vec[String]. Splits the receiver into lines at
                // `\n`, stripping a trailing `\r` from each (so `\r\n` endings
                // are handled) and NOT emitting a final empty line for a
                // trailing newline — Rust `str::lines` semantics. No argument.
                self.expect_no_args("String.lines", args, span);
                Type::Named {
                    name: "Vec".to_string(),
                    args: vec![Type::Str],
                }
            }
            "split_whitespace" => {
                // split_whitespace() -> Vec[String]. Splits on runs of Unicode
                // whitespace with no leading/trailing/repeated empty pieces
                // (Rust `str::split_whitespace`). No argument.
                self.expect_no_args("String.split_whitespace", args, span);
                Type::Named {
                    name: "Vec".to_string(),
                    args: vec![Type::Str],
                }
            }
            "starts_with" | "ends_with" => {
                // starts_with(prefix: String) / ends_with(suffix: String) -> bool.
                // True iff the receiver's bytes begin / end with the argument's.
                if args.len() != 1 {
                    self.type_error(
                        format!("'{method}' expects 1 argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let arg_ty = self.infer_expr(&args[0].value);
                    if self.char_pattern_for_str(Some(method), &args[0].value, &arg_ty) {
                    } else if !is_str_like(&arg_ty) {
                        self.type_error(
                            format!(
                                "'{method}' expects a String argument, found '{}'",
                                type_display(&arg_ty)
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                Type::Bool
            }
            // `a.eq_ignore_ascii_case(b)`, Rust's `str` method: the same
            // byte length, and each byte equal once put in ASCII lower case
            // (review ruling 2026-11-25, B-2026-11-25-81).
            "eq_ignore_ascii_case" => {
                if args.len() != 1 {
                    self.type_error(
                        format!("'{method}' expects 1 argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let arg_ty = self.infer_expr(&args[0].value);
                    if !is_str_like(&arg_ty) {
                        self.type_error(
                            format!(
                                "'{method}' expects a String argument, found '{}'",
                                type_display(&arg_ty)
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                Type::Bool
            }
            "substring" => {
                // substring(start: i64) -> String  — bytes from `start` to end.
                // substring(start: i64, end: i64) -> String — bytes in the
                // half-open byte range `[start, end)`. Out-of-range / negative
                // / inverted bounds saturate to an empty String. Both indices
                // are byte offsets (matching the `bytes()` view), so the
                // self-hosted lexer can extract `token_text` via
                // `source.substring(start, current)`.
                if args.len() != 1 && args.len() != 2 {
                    self.type_error(
                        format!("'substring' expects 1 or 2 arguments, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    for arg in args {
                        let arg_ty = self.infer_expr(&arg.value);
                        if !is_integer_argument(&arg_ty) {
                            self.type_error(
                                format!(
                                    "'substring' expects integer byte indices, found '{}'",
                                    type_display(&arg_ty)
                                ),
                                arg.value.span,
                                TypeErrorKind::TypeMismatch,
                            );
                        }
                    }
                }
                Type::Str
            }
            "repeat" => {
                // repeat(n: i64) -> String — the receiver concatenated `n`
                // times (`"ab".repeat(3) == "ababab"`); `n <= 0` yields an
                // empty String. Analog of Rust's `str::repeat`. Surfaced by
                // kata-katas #394 decode-string, whose `k[encoded]` decode is a
                // repeat storm; the self-hosted lexer wants it for counted
                // constructs too. Allocating String→String, same arg shape as
                // `substring`'s indices.
                if args.len() != 1 {
                    self.type_error(
                        format!("'repeat' expects 1 argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let arg_ty = self.infer_expr(&args[0].value);
                    if !is_integer_argument(&arg_ty) {
                        // A Rust `usize` count (`c.to_string().repeat(n)` over
                        // a `Vec<(char, usize)>`, kata 1209) meets Kāra's
                        // `i64` counts: the program's written `usize`s are
                        // fixed to `i64` (pointer_ints.rs).
                        let count = match &arg_ty {
                            Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
                            other => other,
                        };
                        self.note_pointer_int_mix(count, &Type::Int(IntSize::I64));
                        self.type_error(
                            format!(
                                "'repeat' expects an integer count, found '{}'",
                                type_display(&arg_ty)
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                Type::Str
            }
            "trim" | "trim_start" | "trim_end" | "to_lowercase" | "to_uppercase"
            | "to_ascii_lowercase" | "to_ascii_uppercase" | "capitalize" => {
                // trim() -> String: a fresh owned copy with leading/trailing
                // Unicode whitespace removed (Rust `str::trim`, owned rather
                // than a borrowed view). trim_start()/trim_end() strip only the
                // leading / trailing whitespace. to_lowercase()/to_uppercase()
                // -> String: full Unicode case mapping (Rust
                // `str::to_{lower,upper}case`, which can change byte length —
                // `ß`→`SS`). All allocate a new String and match the
                // interpreter's Rust-stdlib semantics exactly (codegen routes
                // through `karac_string_{trim,trim_start,trim_end,to_lowercase,
                // to_uppercase}` so the two backends never diverge).
                if !args.is_empty() {
                    self.type_error(
                        format!("'{method}' takes no arguments, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                }
                Type::Str
            }
            "normalize" => {
                // normalize(form: NormalizationForm) -> String: a fresh owned
                // String in the requested Unicode normalization form — the
                // normalization-aware comparison design.md § Strings (Equality)
                // points at, since `==` compares raw UTF-8 bytes and NFC/NFD
                // spellings of the same text are different byte strings
                // (B-2026-08-20-41).
                //
                // Both backends normalize through the SAME `icu_normalizer`
                // version — the interpreter in-process, codegen via
                // `karac_unicode_normalize` from the opt-in
                // `libkarac_runtime_unicode.a` — so they agree by construction,
                // the rule the Arrow IPC twin and the `to_lowercase` family
                // already follow.
                //
                // The `form` argument is CHECKED here rather than deferred to
                // codegen (the looser `MemoryOrdering` posture): it is an
                // ordinary prelude enum with no implicit default, so a wrong
                // type has a precise span available at typecheck time.
                if args.len() != 1 {
                    self.type_error(
                        format!(
                            "'normalize' expects one NormalizationForm argument \
                             (Nfc / Nfd / Nfkc / Nfkd), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let arg_ty = self.infer_expr(&args[0].value);
                    // A borrowed form is read as one: the enum is `Copy`,
                    // and a bare parameter of it borrows (B-2026-12-03-42).
                    let is_form = matches!(
                        Self::peel_borrow(&arg_ty),
                        Type::Named { name, .. } if name == "NormalizationForm"
                    ) || matches!(arg_ty, Type::Error);
                    if !is_form {
                        self.type_error(
                            format!(
                                "'normalize' expects a NormalizationForm (Nfc / Nfd / Nfkc / \
                                 Nfkd), found '{}'",
                                type_display(&arg_ty)
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                Type::Str
            }
            "replace" => {
                // replace(from: String, to: String) -> String: every
                // non-overlapping occurrence of `from` replaced with `to`
                // (Rust `str::replace`). Allocating String→String. Both
                // arguments are String/str-like. (SIMD `Vector.replace` is a
                // distinct lane-replace handled on the vector receiver path.)
                if args.len() != 2 {
                    self.type_error(
                        format!(
                            "'replace' expects 2 arguments (from, to), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    for (i, arg) in args.iter().enumerate() {
                        let arg_ty = self.infer_expr(&arg.value);
                        // A char, as Rust's `s.replace(c, "")` takes one, gets
                        // the same `c.to_string()` fix as `find` and
                        // `contains` (B-2026-11-09-25).
                        let method = (i == 0).then_some("replace");
                        if self.char_pattern_for_str(method, &arg.value, &arg_ty) {
                            continue;
                        }
                        if !is_str_like(&arg_ty) && arg_ty != Type::Error {
                            self.type_error(
                                format!(
                                    "'replace' expects String arguments, found '{}'",
                                    type_display(&arg_ty)
                                ),
                                arg.value.span,
                                TypeErrorKind::TypeMismatch,
                            );
                        }
                    }
                }
                Type::Str
            }
            "replacen" => {
                // replacen(from: String, to: String, n: i64) -> String: the
                // first `n` non-overlapping occurrences of `from` replaced with
                // `to` (Rust `str::replacen`). Allocating String→String. The
                // first two arguments are String/str-like, the third an integer
                // count. Codegen routes through `karac_string_replacen`.
                if args.len() != 3 {
                    self.type_error(
                        format!(
                            "'replacen' expects 3 arguments (from, to, n), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    for (i, arg) in args.iter().enumerate() {
                        let arg_ty = self.infer_expr(&arg.value);
                        if i < 2 {
                            let method = (i == 0).then_some("replacen");
                            if self.char_pattern_for_str(method, &arg.value, &arg_ty) {
                                continue;
                            }
                            if !is_str_like(&arg_ty) && arg_ty != Type::Error {
                                self.type_error(
                                    format!(
                                        "'replacen' expects String arguments, found '{}'",
                                        type_display(&arg_ty)
                                    ),
                                    arg.value.span,
                                    TypeErrorKind::TypeMismatch,
                                );
                            }
                        } else if !matches!(arg_ty, Type::Int(_) | Type::UInt(_) | Type::Error) {
                            self.type_error(
                                format!(
                                    "'replacen' expects an integer count, found '{}'",
                                    type_display(&arg_ty)
                                ),
                                arg.value.span,
                                TypeErrorKind::TypeMismatch,
                            );
                        }
                    }
                }
                Type::Str
            }
            "strip_prefix" | "strip_suffix" => {
                // strip_prefix(p: String) -> Option[String] / strip_suffix(s) →
                // Option[String] (Rust `str::strip_{prefix,suffix}`, but owning
                // the remainder copy rather than borrowing a `&str`). `Some(rest)`
                // when the receiver starts/ends with the argument (rest is the
                // remaining bytes, possibly empty), else `None`. Completes the
                // `starts_with`/`ends_with` family. Codegen routes through
                // `karac_string_strip_{prefix,suffix}` + an `Option[String]` wrap.
                if args.len() != 1 {
                    self.type_error(
                        format!("'{method}' expects 1 argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let arg_ty = self.infer_expr(&args[0].value);
                    if !is_str_like(&arg_ty) && arg_ty != Type::Error {
                        self.type_error(
                            format!(
                                "'{method}' expects a String argument, found '{}'",
                                type_display(&arg_ty)
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                Type::Named {
                    name: "Option".to_string(),
                    args: vec![Type::Str],
                }
            }
            "clear" => {
                // clear() -> (): empties the string, keeping its capacity
                // (docs/library/strings.md).
                if !args.is_empty() {
                    self.type_error(
                        format!("'clear' takes no arguments, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                Type::Unit
            }
            "pop" => {
                // pop() -> Option[char]: removes the last char
                // (B-2026-10-19-2, docs/library/strings.md).
                if !args.is_empty() {
                    self.type_error(
                        format!("'pop' takes no arguments, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                }
                Type::Named {
                    name: "Option".to_string(),
                    args: vec![Type::Char],
                }
            }
            "truncate" => {
                // truncate(n: i64) -> (): keeps the first `n` bytes; panics
                // when byte `n` is inside a char (B-2026-10-19-2).
                if args.len() != 1 {
                    self.type_error(
                        format!("'truncate' expects 1 argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let arg_ty = self.infer_expr(&args[0].value);
                    if !is_integer_argument(&arg_ty) {
                        self.type_error(
                            format!(
                                "'truncate' expects an integer length, found '{}'",
                                type_display(&arg_ty)
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                Type::Unit
            }
            "push_str" => {
                // push_str(other: String) -> (). Mutating append; receiver
                // must be a mutable binding (ownership.rs classifies this
                // as MutRef so the let-mut / mut-ref check fires there).
                // Codegen lives in src/codegen/vec_method.rs (`push_str` arm) —
                // the typechecker arm only validates the arg shape and
                // surfaces the unit return type.
                if args.len() != 1 {
                    self.type_error(
                        format!("'push_str' expects 1 argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let arg_ty = self.infer_expr(&args[0].value);
                    if !is_str_like(&arg_ty) {
                        self.type_error(
                            format!(
                                "'push_str' expects a String argument, found '{}'",
                                type_display(&arg_ty)
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                Type::Unit
            }
            // B-2026-08-26-22 — `String.reserve(additional)`. design.md
            // § Fallible Allocation's panicking/fallible table names it and its
            // `try_reserve` twin; the twin derives for free once this base
            // exists, because `fallible_alloc.rs` already lists `reserve` in
            // `TRY_ALLOC_INSTANCE_BASES`.
            //
            // NO `String.capacity()` COMPANION, deliberately, and the reason is
            // a measured difference between the two backends rather than an
            // oversight. `Vec.capacity()` exists (B-2026-08-25-20) because the
            // interpreter mutates a `Value::Array` IN PLACE through its `Rc`,
            // so a reservation survives later pushes. A `Value::String` is
            // CLONE-ON-WRITE — every mutating arm clones and calls
            // `write_back_receiver` — so a reservation is discarded by the very
            // next `push_str`, while codegen's `{ptr,len,cap}` keeps it.
            // Exposing `capacity()` here would ship a guaranteed run-vs-build
            // divergence for `s.reserve(100); s.push_str("x"); s.capacity()`.
            // `reserve` itself stays honest under that model: it is a hint with
            // no observable semantics beyond leaving the string unchanged.
            "reserve" => {
                if args.len() != 1 {
                    self.type_error(
                        format!(
                            "'reserve' expects 1 argument (additional bytes), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let at = self.infer_expr(&args[0].value);
                    self.check_i64_arg(&args[0].value, &at);
                }
                Type::Unit
            }
            "push" => {
                // push(c: char) -> (). Mutating append of a single Unicode
                // scalar value, UTF-8 encoded into the receiver's byte
                // buffer (1–4 bytes per call). Peer of `push_str` and
                // analog of Rust's `String::push`. Surfaced 2026-05-25
                // by kata-katas/leetcode/71-simplify-path, whose natural
                // shape is per-output-char append — using `f"{out}{c}"`
                // self-append was O(n²); push(c) is amortized O(1) per
                // call.
                if args.len() != 1 {
                    self.type_error(
                        format!("'push' expects 1 argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let arg_ty = self.infer_expr(&args[0].value);
                    if !is_char_arg(&arg_ty) {
                        // An integer is neither a Unicode scalar nor its decimal
                        // spelling. Give both intended conversions as help, not
                        // an automatic narrowing cast or a semantic rewrite.
                        // B-2026-12-31-1 (kata 3723).
                        let hint = if super::types::is_integer(&arg_ty) {
                            " — for a known decimal digit (0..=9), use `char.from_digit(d as u32, 10)` and handle its Option; to append the integer's decimal text, use `push_str(d.to_string())`".to_owned()
                        } else {
                            Self::wrapper_unwrap_hint(&Type::Char, &arg_ty)
                        };
                        self.type_error(
                            format!(
                                "'push' expects a Char argument, found '{}'{}",
                                type_display(&arg_ty),
                                hint
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                Type::Unit
            }
            "find" | "index_of" | "find_from" => {
                // find(needle: String | char) -> Option[i64] — byte offset of
                // the first occurrence of `needle`, or `None`. The companion of
                // `slice` for the canonical `first_word` shape (design.md §
                // StringSlice). Same separator-arg shape as `split` (String or
                // one-char literal). Codegen + interp search the UTF-8 bytes.
                let want = if method == "find_from" { 2 } else { 1 };
                if args.len() != want {
                    self.type_error(
                        if method == "find_from" {
                            format!("'{method}' expects 2 arguments, found {}", args.len())
                        } else {
                            format!("'{method}' expects 1 argument, found {}", args.len())
                        },
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let arg_ty = self.infer_expr(&args[0].value);
                    if self.char_pattern_for_str(Some(method), &args[0].value, &arg_ty) {
                    } else if !is_str_like(&arg_ty) && !is_char_arg(&arg_ty) {
                        self.type_error(
                            format!(
                                "'{method}' takes a `Str` pattern, found '{}'",
                                type_display(&arg_ty)
                            ),
                            args[0].value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                    if method == "find_from" && args.len() == 2 {
                        let from_ty = self.infer_expr(&args[1].value);
                        self.check_i64_arg(&args[1].value, &from_ty);
                    }
                }
                Type::Named {
                    name: "Option".to_string(),
                    args: vec![Type::Int(IntSize::I64)],
                }
            }
            "slice" => {
                // slice(start: i64, end: i64) -> StringSlice — a zero-copy
                // borrowed view over the half-open byte range `[start, end)`
                // of the receiver, pointing into its buffer (no allocation).
                // The v1 `StringSlice` producer (design.md § StringSlice). The
                // returned view borrows from the receiver; source pinning
                // (ownership) ensures it can't outlive it. Distinct from
                // `substring`, which copies into an owned `String`.
                if args.len() != 2 {
                    self.type_error(
                        format!("'slice' expects 2 arguments, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    for arg in args {
                        let arg_ty = self.infer_expr(&arg.value);
                        if !is_integer_argument(&arg_ty) {
                            self.type_error(
                                format!(
                                    "'slice' expects integer byte indices, found '{}'",
                                    type_display(&arg_ty)
                                ),
                                arg.value.span,
                                TypeErrorKind::TypeMismatch,
                            );
                        }
                    }
                }
                Type::Named {
                    name: "StringSlice".to_string(),
                    args: Vec::new(),
                }
            }
            // `s.parse()` reaches here only when no expected `Option[T]`
            // names the target (`try_apply_parse_coercion` takes the
            // annotated forms): say how to name it (B-2026-10-12-5).
            "parse" if args.is_empty() => {
                // A later use may still name the target (`let x: i64 =
                // s.parse().unwrap();`): the error waits for the end of the
                // check, which writes the call `i64.parse(s)` then
                // (`report_untargeted_parses`, kata 1058).
                let target = self.env.fresh_type_var();
                self.untargeted_parses.push((*span, target.clone()));
                // Typed as the `T.parse(s)` that fix writes, a
                // `Result[T, ParseError]`, so Rust's `s.parse().map_err(f)?`
                // and `s.parse()?` reach the target through the rest of the
                // expression and get the fix, where an `Option` stopped at
                // "no method 'map_err'" (B-2026-11-23-61).
                match self.library_parse_result("i64") {
                    Some(Type::Named { name, mut args }) if args.len() == 2 => {
                        args[0] = target;
                        Type::Named { name, args }
                    }
                    _ => Type::Named {
                        name: "Option".to_string(),
                        args: vec![target],
                    },
                }
            }
            // Unknown string method — typo-suggestion diagnostic if close to
            // a known name.
            // The candidates are every name this match answers
            // (B-2026-10-19-3: `s.trimm()` named no `trim`).
            _ => self.require_known_method(
                type_name,
                method,
                super::expr_method_call::STRING_BUILTIN_METHODS,
                args,
                span,
            ),
        }
    }

    /// Infer the return type of a method call on `CStr` (receiver `ref CStr`
    /// — the type of a `c"..."` literal). The borrowed surface per
    /// design.md § C-String Literals: `as_ptr` is the language's first safe
    /// pointer-producer (`*const u8` into the literal's rodata bytes), and
    /// the introspection trio (`len` / `is_empty` / `as_bytes`) reports the
    /// source bytes excluding the trailing NUL. The owning `CString` type
    /// and the `to_string` / `to_string_slice` conversions are the
    /// remaining Phase-8 surface (tracked in phase-8-stdlib-floor.md).
    pub(super) fn infer_cstr_method(
        &mut self,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let require_no_args = |s: &mut Self, name: &str| {
            if !args.is_empty() {
                s.type_error(
                    format!("'{}' takes no arguments", name),
                    *span,
                    TypeErrorKind::WrongNumberOfArgs,
                );
            }
        };
        match method {
            "as_ptr" => {
                require_no_args(self, "as_ptr");
                Type::Pointer {
                    is_mut: false,
                    inner: Box::new(Type::UInt(UIntSize::U8)),
                }
            }
            "len" => {
                require_no_args(self, "len");
                Type::Int(IntSize::I64)
            }
            "is_empty" => {
                require_no_args(self, "is_empty");
                Type::Bool
            }
            // `bytes` is strings.md's name; `as_bytes` the earlier one
            // (B-2026-10-21-31).
            "bytes" | "as_bytes" => {
                require_no_args(self, method);
                Type::Slice {
                    element: Box::new(Type::UInt(UIntSize::U8)),
                    mutable: false,
                }
            }
            // `CStr.to_string() -> Result[String, Utf8Error]` — the outbound
            // half of the `char*` read path (FFI/host-fn boundary; the LLVM-C
            // self-hosting port reads `char*` error messages this way). Mirrors
            // `String.from_utf8`'s return shape (UTF-8-validating). Codegen +
            // the `karac_runtime_cstr_to_string` extern lower it for `karac
            // build`; the interpreter validates via `String.from_utf8` semantics.
            "to_string" => {
                require_no_args(self, "to_string");
                Type::Named {
                    name: "Result".to_string(),
                    args: vec![
                        Type::Str,
                        Type::Named {
                            name: "Utf8Error".to_string(),
                            args: vec![],
                        },
                    ],
                }
            }
            // `CStr.to_string_lossy() -> String`: each bad UTF-8 sequence
            // becomes U+FFFD, as `String.from_utf8_lossy` (strings.md § C
            // strings; review ruling 2026-12-02).
            "to_string_lossy" => {
                require_no_args(self, "to_string_lossy");
                Type::Str
            }
            // `CStr.to_string_slice() -> Result[StringSlice, Utf8Error]` — the
            // zero-copy sibling of `to_string`. Validates UTF-8 but yields a
            // borrowed `StringSlice` view over the receiver's bytes (no owning
            // copy); the borrow is tied to the `ref self` receiver, so the
            // view (and its `c"..."`-literal-static or `from_ptr`-borrowed
            // source) must outlive it. Codegen builds the `{ptr,len,cap=0}`
            // view; the interpreter validates via `String.from_utf8` semantics.
            // `to_str` is strings.md's name (B-2026-10-21-31).
            "to_str" | "to_string_slice" => {
                require_no_args(self, method);
                Type::Named {
                    name: "Result".to_string(),
                    args: vec![
                        Type::Named {
                            name: "StringSlice".to_string(),
                            args: vec![],
                        },
                        Type::Named {
                            name: "Utf8Error".to_string(),
                            args: vec![],
                        },
                    ],
                }
            }
            _ => self.require_known_method(
                "CStr",
                method,
                &[
                    "as_ptr",
                    "bytes",
                    "is_empty",
                    "len",
                    "to_str",
                    "to_string",
                    "to_string_lossy",
                ],
                args,
                span,
            ),
        }
    }

    /// Infer the return type of a method call on the owning `CString`
    /// (design.md § C-String Literals, "Owning `CString`"). Same introspection
    /// surface as the borrowed `CStr` — `as_ptr` (`*const u8` at the buffer's
    /// NUL-terminated bytes), `len` / `is_empty` / `as_bytes` reporting the
    /// source bytes excluding the trailing NUL — but no `to_string` /
    /// `to_string_slice` (those convert C bytes back to UTF-8; a `CString` is
    /// already an owned buffer the programmer built from a `String`, so the
    /// round-trip has no use here). The distinction from `CStr` is ownership,
    /// not surface: a `CString` owns its heap buffer and drops it, whereas a
    /// `CStr` borrows.
    pub(super) fn infer_cstring_method(
        &mut self,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let require_no_args = |s: &mut Self, name: &str| {
            if !args.is_empty() {
                s.type_error(
                    format!("'{}' takes no arguments", name),
                    *span,
                    TypeErrorKind::WrongNumberOfArgs,
                );
            }
        };
        match method {
            "as_ptr" => {
                require_no_args(self, "as_ptr");
                Type::Pointer {
                    is_mut: false,
                    inner: Box::new(Type::UInt(UIntSize::U8)),
                }
            }
            "len" => {
                require_no_args(self, "len");
                Type::Int(IntSize::I64)
            }
            "is_empty" => {
                require_no_args(self, "is_empty");
                Type::Bool
            }
            // `bytes` is strings.md's name; `as_bytes` the earlier one
            // (B-2026-10-21-31).
            "bytes" | "as_bytes" => {
                require_no_args(self, method);
                Type::Slice {
                    element: Box::new(Type::UInt(UIntSize::U8)),
                    mutable: false,
                }
            }
            // `CString` owns what `ref CStr` borrows, with the same reading
            // surface (strings.md; B-2026-11-06-32).
            "to_str" | "to_string" | "to_string_slice" | "to_string_lossy" => {
                self.infer_cstr_method(method, args, span)
            }
            _ => self.require_known_method(
                "CString",
                method,
                &[
                    "as_ptr",
                    "bytes",
                    "is_empty",
                    "len",
                    "to_str",
                    "to_string",
                    "to_string_lossy",
                ],
                args,
                span,
            ),
        }
    }

    /// Infer the return type of a method call on a `Slice[T]` or `mut Slice[T]`.
    /// Handles the full read-only surface and the mutation-only surface for
    /// `mut Slice[T]`. Called from `infer_method_call` when the object type is
    /// `Type::Slice`.
    /// `try_into_array()` on a sequence of `elem`: `Option[Array[elem, ?N]]`,
    /// its length a const variable the expected type fixes, as an annotated
    /// `let`, a parameter or a return type does (B-2026-11-15-77). The
    /// elements are copied, so `elem` must be `Copy`, as Rust's
    /// `TryFrom<&[T]> for [T; N]` asks.
    pub(super) fn infer_try_into_array(
        &mut self,
        elem: &Type,
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        self.expect_no_args("try_into_array", args, span);
        let resolved = self.resolved_now(elem);
        if !super::exprs::contains_type_var(&resolved)
            && !matches!(resolved, Type::Error)
            && !self.is_copy_type_during_check(&resolved)
        {
            self.type_error(
                format!(
                    "`try_into_array()` copies the elements into an array, so they must be \
                     `Copy`, and `{}` is not; `to_vec()` clones them into a `Vec`",
                    type_display(&resolved)
                ),
                *span,
                TypeErrorKind::TraitBoundNotSatisfied,
            );
        }
        let id = super::types::ConstVarId(self.env.next_const_var);
        self.env.next_const_var += 1;
        self.unsolved_array_lens.push((*span, id));
        Type::Named {
            name: "Option".to_string(),
            args: vec![Type::Array {
                element: Box::new(elem.clone()),
                size: super::types::ConstArg::ConstVar(id),
            }],
        }
    }

    pub(super) fn infer_slice_method(
        &mut self,
        element: &Type,
        mutable: bool,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Type {
        let elem = element.clone();
        // Rust's `split_mut` / `chunks_mut` family (B-2026-12-02-4).
        let slice_ty = Type::Slice {
            element: Box::new(elem.clone()),
            mutable,
        };
        if let Some(t) = self.reject_rust_mut_runs(method, args, span, &slice_ty) {
            return t;
        }
        // get/first/last return a BORROW of the element — `Option[ref T]`
        // (design.md § Feature 4 Part 3 — Option[ref T] accessors). At runtime
        // the borrow is a by-value alias of the element with codegen cleanup
        // suppressed (`scrutinee_is_borrow_call`); the `ref` makes the no-move
        // contract honest at the type level, so the typechecker rejects moving
        // the bound payload into an owned position.
        let option_elem = Type::Named {
            name: "Option".to_string(),
            args: vec![Type::Ref(Box::new(elem.clone()))],
        };
        let option_i64 = Type::Named {
            name: "Option".to_string(),
            args: vec![Type::Int(IntSize::I64)],
        };
        let slice_elem = Type::Slice {
            element: Box::new(elem.clone()),
            mutable: false,
        };
        let vec_slice = Type::Named {
            name: "Vec".to_string(),
            args: vec![slice_elem.clone()],
        };

        match method {
            // Read-only methods (available on both Slice[T] and mut Slice[T])
            "len" => {
                if !args.is_empty() {
                    self.type_error(
                        "Slice.len() takes no arguments".to_string(),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                Type::Int(IntSize::I64)
            }
            "is_empty" => {
                if !args.is_empty() {
                    self.type_error(
                        "Slice.is_empty() takes no arguments".to_string(),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                Type::Bool
            }
            "first" => {
                if !args.is_empty() {
                    self.type_error(
                        "Slice.first() takes no arguments".to_string(),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                option_elem
            }
            "last" => {
                self.expect_optional_index_arg("Slice.last", args, span);
                option_elem
            }
            // `cmp(other: Slice[T]) -> Ordering`: the lexicographic order
            // collections.md § Slice gives a slice, the method form of `<` on
            // two slices (which already lowers through the sequence
            // comparator). `b[x..].cmp(b[y..])` in a suffix sort (kata 1062).
            "cmp" => {
                if args.len() != 1 {
                    self.type_error(
                        format!("'cmp' expects 1 argument, found {}", args.len()),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let arg_ty = self.infer_expr(&args[0].value);
                    self.check_assignable(&slice_elem, &arg_ty, args[0].value.span);
                }
                self.require_ord_element(&elem, "Slice", "cmp", span);
                Type::Named {
                    name: "Ordering".to_string(),
                    args: Vec::new(),
                }
            }
            // The `Slice` twin of `Vec.is_sorted` (B-2026-08-21-10) — same
            // no-args, same total-order gate.
            "is_sorted" => {
                self.expect_no_args("Slice.is_sorted", args, span);
                self.require_ord_element(&elem, "Slice", "is_sorted", span);
                Type::Bool
            }
            "get" => {
                for arg in args {
                    let at = self.infer_expr(&arg.value);
                    self.check_i64_arg(&arg.value, &at);
                }
                option_elem
            }
            // `Slice[T].get_unchecked(i: i64) -> ref T` — unsafe direct-index
            // read (design.md § Bounds checks and `get_unchecked`), a view of
            // the element (no `Option` wrap, no bounds check). It returned `T`
            // by value until B-2026-11-14-37, so the spec's own
            // `*xs.get_unchecked(k * stride)` was refused. The
            // escape hatch for hot scanners (e.g. KMP `needle[j]`, where `j`
            // rewinds via the LPS table — provably in-range but not
            // compiler-provable). UB on out-of-range; must be called in an
            // `unsafe` block — enforced via the `("Slice", "get_unchecked")`
            // seed in `unsafe_lint::build_unsafe_fn_registry`. Mirrors
            // `Vec.get_unchecked`. See phase-7-codegen.md § BCE table-range tier.
            "get_unchecked" => {
                for arg in args {
                    let at = self.infer_expr(&arg.value);
                    self.check_i64_arg(&arg.value, &at);
                }
                Type::Ref(Box::new(elem))
            }
            "contains" => {
                for arg in args {
                    let at = self.infer_needle(&arg.value, &elem);
                    // B-2026-08-14-1 — reject an implicit NARROWING into the
                    // element slot. See the `Set` arms in `stdlib_map.rs` for
                    // why infer-then-compare misses it.
                    self.check_int_widening_coercion(&arg.value, &elem, &at);
                    // B-2026-08-14-12 — and the float-narrowing sibling,
                    // so an element slot rejects `f64 -> f32` exactly as a
                    // scalar `let` does.
                    self.check_float_narrowing_coercion(&arg.value, &elem, &at);
                    // B-2026-08-14-6 — the int-to-float sibling; see
                    // `Vec.push`. A lookup PROBE needs it as much as a store:
                    // an unconverted `Int` needle never matches a `Float`
                    // element.
                    self.record_float_coercion(&arg.value, &elem, &at);
                    // B-2026-08-15-22 — `contains` is a PROBE: it scans for the
                    // needle and never keeps it, so a BORROWED needle is exactly
                    // as usable as an owned one. Comparing the raw `at` rejected
                    // `v.contains(s)` for a `s: ref String` with "expected
                    // 'String', found 'ref String'", which made the predicate
                    // unwritable in a closure over a `ref` param — while the
                    // String-receiver siblings already accepted it, since
                    // `is_str_like` peels `Ref`/`MutRef`. This brings the
                    // container arms into line with them.
                    //
                    // Peeled ONLY for the assignability comparison: the three
                    // numeric-coercion checks above keep the raw type, so a
                    // borrowed numeric needle behaves exactly as it did before
                    // and no coercion is recorded against a reference.
                    let probe_at = match &at {
                        Type::Ref(inner) | Type::MutRef(inner) => (**inner).clone(),
                        other => other.clone(),
                    };
                    if self.is_elem_view(&elem, &probe_at) {
                        continue;
                    }
                    self.check_assignable(&elem, &probe_at, arg.value.span);
                }
                Type::Bool
            }
            "binary_search" => {
                for arg in args {
                    let at = self.infer_needle(&arg.value, &elem);
                    // B-2026-08-14-1 — reject an implicit NARROWING into the
                    // element slot. See the `Set` arms in `stdlib_map.rs` for
                    // why infer-then-compare misses it.
                    self.check_int_widening_coercion(&arg.value, &elem, &at);
                    // B-2026-08-14-12 — and the float-narrowing sibling,
                    // so an element slot rejects `f64 -> f32` exactly as a
                    // scalar `let` does.
                    self.check_float_narrowing_coercion(&arg.value, &elem, &at);
                    // B-2026-08-14-6 — the int-to-float sibling; see
                    // `Vec.push`. A lookup PROBE needs it as much as a store:
                    // an unconverted `Int` needle never matches a `Float`
                    // element.
                    self.record_float_coercion(&arg.value, &elem, &at);
                    // B-2026-08-19-21 — `binary_search` is a PROBE (design.md
                    // spells it `needle: ref T`), so it peels for the
                    // assignability comparison exactly as `contains` does.
                    let probe_at = crate::typechecker::peel_probe_ref(&at);
                    if self.is_elem_view(&elem, &probe_at) {
                        continue;
                    }
                    self.check_assignable(&elem, &probe_at, arg.value.span);
                }
                // B-2026-08-11-7 — binary search is only meaningful over a
                // total order (and over data sorted by it). Not named in the
                // row; found ungated while fixing its siblings.
                self.require_ord_element(&elem, "Slice", "binary_search", span);
                option_i64
            }
            "split_at" => {
                for arg in args {
                    let at = self.infer_expr(&arg.value);
                    self.check_i64_arg(&arg.value, &at);
                }
                Type::Tuple(vec![slice_elem.clone(), slice_elem])
            }
            // B-2026-08-10-4 — the mutable partition (design.md
            // "`split_at_mut` — disjoint mutable partition"). Same index
            // arithmetic as `split_at`, but both halves come back
            // `mut Slice[T]`, which is what makes an in-place top-up of a
            // partly-filled buffer expressible at all.
            //
            // No aliasing annotation is needed and none is checked here: the
            // spec's argument is that disjointness is STRUCTURAL — the halves
            // are `[0, mid)` and `[mid, len)`, so the "one mutable view at a
            // time" rule is satisfied by construction rather than by proof.
            "split_at_mut" => {
                if !mutable {
                    self.read_only_slice_method_error("split_at_mut", object, span);
                }
                for arg in args {
                    let at = self.infer_expr(&arg.value);
                    self.check_i64_arg(&arg.value, &at);
                }
                let mut_slice = Type::Slice {
                    element: Box::new(elem.clone()),
                    mutable: true,
                };
                Type::Tuple(vec![mut_slice.clone(), mut_slice])
            }
            "chunks" | "windows" => {
                for arg in args {
                    let at = self.infer_expr(&arg.value);
                    self.check_i64_arg(&arg.value, &at);
                }
                vec_slice
            }
            // B-2026-08-14-20 — `Slice[T].to_vec() -> Vec[T]`, the
            // borrowed-view-to-owned-container bridge. Every other `Slice`
            // method either reads the view or produces another view; without
            // this one there is no way back to an owned container at all, so a
            // program holding the result of any `Slice`-returning accessor
            // (`s.bytes()`, `v.as_slice()`, `v[a..b]`, a `chunks` / `windows`
            // element) had to hand-roll a push loop to feed an owned-`Vec`
            // consumer. Answered for `mut Slice[T]` too: copying OUT of a
            // mutable view is as sound as copying out of a read-only one.
            // `s.try_into_array()`: the elements as an `Array[T, N]`, `None`
            // when the length is not `N`; `N` comes from the expected type
            // only (B-2026-11-15-77, library/collections.md § `Slice[T]`).
            "try_into_array" => self.infer_try_into_array(&elem, args, span),
            "to_vec" => {
                if !args.is_empty() {
                    self.type_error(
                        "Slice.to_vec() takes no arguments".to_string(),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                let vec = Type::Named {
                    name: "Vec".to_string(),
                    args: vec![elem.clone()],
                };
                self.require_elements_clone(".to_vec()", &vec, span);
                vec
            }
            // Mutation methods (require mut Slice[T])
            "sort" | "sort_desc" | "reverse" => {
                if !mutable {
                    self.read_only_slice_method_error(method, object, span);
                }
                if !args.is_empty() {
                    self.type_error(
                        format!("Slice.{}() takes no arguments", method),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                // B-2026-08-11-7 — the Slice twin of the Vec `sort` gate. This
                // arm checked mutability only. `reverse` shares it but needs
                // no order, so gate on the method name rather than splitting
                // the (longer) mutability/arity preamble.
                if matches!(method, "sort" | "sort_desc") {
                    self.require_ord_element(&elem, "Slice", method, span);
                }
                Type::Unit
            }
            "sort_by" => {
                if !mutable {
                    self.read_only_slice_method_error("sort_by", object, span);
                }
                if args.len() != 1 {
                    self.type_error(
                        format!(
                            "Slice.sort_by() expects 1 argument (comparator closure), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    self.check_sort_comparator(&elem, &args[0], "sort_by", span);
                }
                Type::Unit
            }
            "sort_by_key" => {
                if !mutable {
                    self.read_only_slice_method_error("sort_by_key", object, span);
                }
                if args.len() != 1 {
                    self.type_error(
                        format!(
                            "Slice.sort_by_key() expects 1 argument (key closure), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    self.check_sort_key_closure(&elem, &args[0], "sort_by_key", span);
                }
                Type::Unit
            }
            "fill" => {
                if !mutable {
                    self.read_only_slice_method_error("fill", object, span);
                }
                for arg in args {
                    // `fill` clones its argument into every slot, so it
                    // borrows it (collections.md; B-2026-11-26-70).
                    let at = self.infer_expr(&arg.value);
                    let at = crate::typechecker::peel_probe_ref(&at);
                    // B-2026-08-14-1 — reject an implicit NARROWING into the
                    // element slot. See the `Set` arms in `stdlib_map.rs` for
                    // why infer-then-compare misses it.
                    self.check_int_widening_coercion(&arg.value, &elem, &at);
                    // B-2026-08-14-12 — and the float-narrowing sibling,
                    // so an element slot rejects `f64 -> f32` exactly as a
                    // scalar `let` does.
                    self.check_float_narrowing_coercion(&arg.value, &elem, &at);
                    // B-2026-08-14-6 — the int-to-float sibling; see
                    // `Vec.push`. A lookup PROBE needs it as much as a store:
                    // an unconverted `Int` needle never matches a `Float`
                    // element.
                    self.record_float_coercion(&arg.value, &elem, &at);
                    self.check_assignable(&elem, &at, arg.value.span);
                    self.require_value_clone("fill", &elem, &arg.value.span);
                }
                Type::Unit
            }
            "swap" => {
                if !mutable {
                    self.read_only_slice_method_error("swap", object, span);
                }
                for arg in args {
                    let at = self.infer_expr(&arg.value);
                    self.check_i64_arg(&arg.value, &at);
                }
                Type::Unit
            }
            // `Slice[T]` IS `Iterator[T]` — `.iter()` / `.into_iter()` route
            // through the same Iterator dispatch as `Vec.iter()` so chained
            // adaptors (`s.iter().map(f).filter(p).collect()`) compose. The
            // receiver-type match in `infer_method_call` lands here before
            // the generic `iter` / `into_iter` arm, so the registration
            // duplicates that arm shape (no-args, returns `Iterator[T]`).
            "iter" | "into_iter" => {
                if !args.is_empty() {
                    self.type_error(
                        format!("Slice.{}() takes no arguments", method),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                }
                Type::Named {
                    name: "Iterator".to_string(),
                    args: vec![elem],
                }
            }
            // An iterator adaptor or terminal called on the slice itself
            // (`s.bytes().collect()`, `xs.map(...)`) gets the `.iter()` hint
            // a `Vec` gets, rather than an edit-distance neighbour: `map`
            // used to suggest `swap` (B-2026-10-05-75). Only names
            // the slice surface below does not own reach this arm, so
            // `chunks` keeps its own meaning.
            _ if Self::is_iterator_surface_method(method) => {
                let recv = Self::iter_hint_receiver(object);
                self.iter_hint_error(
                    object,
                    format!(
                        "no method '{}' on type 'Slice': iterator adaptors/terminals \
                         require an explicit `.iter()` — write `{}.iter().{}(...)`",
                        method, recv, method
                    ),
                    *span,
                );
                for arg in args {
                    self.infer_expr(&arg.value);
                }
                Type::Error
            }
            // `join` / `concat` of a `Slice[String]` are the library's
            // (runtime/stdlib/source/collections.kara), which the MIR
            // pipeline types from source; a check without the library
            // gives them the same signatures (B-2026-10-14-4).
            "join" | "concat" if matches!(elem, Type::Str) || self.type_supports_display(&elem) => {
                let want = usize::from(method == "join");
                if args.len() != want {
                    self.type_error(
                        format!(
                            "Slice.{method}() expects {want} argument(s), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                for a in args {
                    let t = self.infer_expr(&a.value);
                    if !is_str_like(&t) {
                        self.type_error(
                            format!(
                                "'join' expects a String or Str separator, found '{}'",
                                type_display(&t)
                            ),
                            a.value.span,
                            TypeErrorKind::TypeMismatch,
                        );
                    }
                }
                Type::Str
            }
            _ => self.require_known_method(
                "Slice",
                method,
                &[
                    "binary_search",
                    "chunks",
                    "contains",
                    "fill",
                    "first",
                    "get",
                    "into_iter",
                    "is_empty",
                    "iter",
                    "last",
                    "len",
                    "reverse",
                    "sort",
                    "sort_by",
                    "sort_desc",
                    "sort_by_key",
                    "split_at",
                    "split_at_mut",
                    "swap",
                    "windows",
                ],
                args,
                span,
            ),
        }
    }

    /// `Vec[T]` / `VecDeque[T]` read-accessor and in-place-mutator method
    /// dispatch — the seq-surface counterpart to `infer_slice_method`.
    ///
    /// `Vec` carries no stdlib impl block, so any method not caught by the
    /// scattered intercepts in `infer_method_call` (`push` / `pop` /
    /// `remove` / `iter` / `clone` / `sort_by` / …) fell through to the
    /// bottom-of-function `Type::Error` silent-prelude path. For read
    /// accessors that *return a used value* (`len`, `get`, `first`, …) that
    /// poison `Error` is universally `check_assignable`-compatible, so e.g.
    /// `let s: String = v.len()` typechecked clean and only failed (or
    /// silently misbehaved) downstream — a real soundness hole. This routes
    /// those methods to their true return types, mirroring the `Slice[T]`
    /// surface so `Vec` and `Slice` type identically.
    ///
    /// Returns `None` for any method this dispatcher doesn't own, so the
    /// caller falls through to the generic impl-search / prelude path
    /// unchanged (preserving Vec's partially-implicit method surface — a
    /// user trait impl on `Vec[T]`, a typo, etc.). Mutability for the
    /// in-place mutators (`sort` / `reverse` / `fill` / `swap`) is enforced
    /// at the binding layer, not here — same rule the `sort_by` intercept
    /// relies on — so there is no `mut`-gate, unlike `infer_slice_method`.
    pub(super) fn infer_vec_method(
        &mut self,
        element: &Type,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Option<Type> {
        let elem = element.clone();
        // get/first/last return a BORROW of the element — `Option[ref T]`
        // (design.md § Feature 4 Part 3 — Option[ref T] accessors). At runtime
        // the borrow is a by-value alias of the element with codegen cleanup
        // suppressed (`scrutinee_is_borrow_call`); the `ref` makes the no-move
        // contract honest at the type level, so the typechecker rejects moving
        // the bound payload into an owned position.
        let option_elem = Type::Named {
            name: "Option".to_string(),
            args: vec![Type::Ref(Box::new(elem.clone()))],
        };
        let option_i64 = Type::Named {
            name: "Option".to_string(),
            args: vec![Type::Int(IntSize::I64)],
        };
        let slice_elem = Type::Slice {
            element: Box::new(elem.clone()),
            mutable: false,
        };
        let vec_slice = Type::Named {
            name: "Vec".to_string(),
            args: vec![slice_elem.clone()],
        };
        let vec_elem = Type::Named {
            name: "Vec".to_string(),
            args: vec![elem.clone()],
        };

        let result = match method {
            // ── Read accessors (return a used value) ──────────────
            "len" => {
                self.expect_no_args("Vec.len", args, span);
                Type::Int(IntSize::I64)
            }
            "is_empty" => {
                self.expect_no_args("Vec.is_empty", args, span);
                Type::Bool
            }
            // B-2026-08-25-20 — the capacity family. design.md § Fallible
            // Allocation's panicking/fallible table names `reserve(n)`,
            // `reserve_exact(n)` and their `try_*` twins; none of the four
            // existed, and `try_*` could not exist first because
            // `fallible_alloc.rs` derives every companion from its panicking
            // base.
            //
            // `capacity()` lands WITH them rather than after, because without
            // it `reserve` is unobservable from Kāra and no test can tell
            // `v.reserve(1000)` from a no-op.
            //
            // WHAT THE NUMBER MEANS. `capacity()` is a LOWER-BOUND query, not a
            // promise about the allocator: guaranteed `capacity() >= len()`,
            // and `capacity() >= len() + n` after `reserve(n)`. The exact value
            // is Reported behavior (design.md § Stability bands) and the two
            // backends genuinely differ — the interpreter's `Value::Array` is a
            // host `Vec<Value>` growing on Rust's policy, codegen grows on
            // `max(4, cap * 2)`. That is why the tests assert `>=` rather than
            // an exact count, and why a future test that pins an exact capacity
            // is asserting something neither backend guarantees.
            "capacity" => {
                self.expect_no_args("Vec.capacity", args, span);
                Type::Int(IntSize::I64)
            }
            "reserve" | "reserve_exact" => {
                // `reserve(additional)` — Rust's argument convention, which is
                // what the rest of this surface already follows by name
                // (`reserve_exact` / `resize` / `append` are Rust spellings):
                // the argument is how many MORE elements must fit, not a target
                // capacity. `reserve` may over-allocate (amortized growth),
                // `reserve_exact` asks for no slack. Negative and zero are
                // no-ops rather than errors, matching `truncate`'s clamp.
                if args.len() != 1 {
                    self.type_error(
                        format!(
                            "Vec.{method} expects 1 argument (additional elements), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let at = self.infer_expr(&args[0].value);
                    self.check_i64_arg(&args[0].value, &at);
                }
                Type::Unit
            }
            // B-2026-08-25-20 — `resize(n, val)` / `append(other)`, the other
            // two panicking bases design.md § Fallible Allocation's table names
            // and neither backend had.
            "resize" => {
                // Set the length to exactly `n`: truncate (dropping the tail,
                // like `truncate`) when shrinking, or append copies of `val`
                // when growing. `n < 0` clamps to 0, matching `truncate`.
                if args.len() != 2 {
                    self.type_error(
                        format!(
                            "Vec.resize expects 2 arguments (new length, fill value), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let at = self.infer_expr(&args[0].value);
                    self.check_i64_arg(&args[0].value, &at);
                    let vt = self.infer_expr(&args[1].value);
                    self.check_assignable(&elem, &vt, args[1].value.span);
                    self.require_value_clone("Vec.resize", &elem, &args[1].value.span);
                }
                Type::Unit
            }
            "append" => {
                // `a.append(b)` moves every element of `b` into `a`. The
                // parameter is OWNED (a bare `Vec[T]`), not Rust's
                // `&mut Vec<T>`: Kāra's call sites never write `mut` on a
                // method argument (design.md Feature 4 Part 1½), so a
                // borrow-and-drain spelling would leave `b` silently emptied
                // with nothing at the call site to say so. Consuming `b` makes
                // the transfer visible in the ownership rules that already
                // exist — the source is moved, and using it afterward is the
                // ordinary use-after-move error rather than a surprise.
                if args.len() != 1 {
                    self.type_error(
                        format!(
                            "Vec.append expects 1 argument (the source Vec), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let at = self.infer_expr(&args[0].value);
                    let arg_inner = match &at {
                        Type::Ref(inner) | Type::MutRef(inner) => (**inner).clone(),
                        other => other.clone(),
                    };
                    match &arg_inner {
                        Type::Named { name, args: ga } if name == "Vec" && ga.len() == 1 => {
                            self.check_assignable(&elem, &ga[0], args[0].value.span);
                        }
                        Type::Error => {}
                        _ if self.append_is_push.contains(
                            &crate::resolver::SpanKey::from_span(&args[0].value.span),
                        ) => {}
                        other => {
                            self.type_error(
                                format!(
                                    "Vec.append expects a `Vec[T]` with the same element type, found '{}'",
                                    type_display(other)
                                ),
                                args[0].value.span,
                                TypeErrorKind::TypeMismatch,
                            );
                        }
                    }
                }
                Type::Unit
            }
            "first" => {
                self.expect_no_args("Vec.first", args, span);
                option_elem
            }
            "last" => {
                self.expect_optional_index_arg("Vec.last", args, span);
                option_elem
            }
            "get" => {
                for arg in args {
                    let at = self.infer_expr(&arg.value);
                    self.check_i64_arg(&arg.value, &at);
                }
                option_elem
            }
            "contains" => {
                for arg in args {
                    let at = self.infer_needle(&arg.value, &elem);
                    // B-2026-08-14-1 — reject an implicit NARROWING into the
                    // element slot. See the `Set` arms in `stdlib_map.rs` for
                    // why infer-then-compare misses it.
                    self.check_int_widening_coercion(&arg.value, &elem, &at);
                    // B-2026-08-14-12 — and the float-narrowing sibling,
                    // so an element slot rejects `f64 -> f32` exactly as a
                    // scalar `let` does.
                    self.check_float_narrowing_coercion(&arg.value, &elem, &at);
                    // B-2026-08-14-6 — the int-to-float sibling; see
                    // `Vec.push`. A lookup PROBE needs it as much as a store:
                    // an unconverted `Int` needle never matches a `Float`
                    // element.
                    self.record_float_coercion(&arg.value, &elem, &at);
                    // B-2026-08-15-22 — `contains` is a PROBE: it scans for the
                    // needle and never keeps it, so a BORROWED needle is exactly
                    // as usable as an owned one. Comparing the raw `at` rejected
                    // `v.contains(s)` for a `s: ref String` with "expected
                    // 'String', found 'ref String'", which made the predicate
                    // unwritable in a closure over a `ref` param — while the
                    // String-receiver siblings already accepted it, since
                    // `is_str_like` peels `Ref`/`MutRef`. This brings the
                    // container arms into line with them.
                    //
                    // Peeled ONLY for the assignability comparison: the three
                    // numeric-coercion checks above keep the raw type, so a
                    // borrowed numeric needle behaves exactly as it did before
                    // and no coercion is recorded against a reference.
                    let probe_at = match &at {
                        Type::Ref(inner) | Type::MutRef(inner) => (**inner).clone(),
                        other => other.clone(),
                    };
                    if self.is_elem_view(&elem, &probe_at) {
                        continue;
                    }
                    self.check_assignable(&elem, &probe_at, arg.value.span);
                }
                Type::Bool
            }
            "binary_search" => {
                for arg in args {
                    let at = self.infer_needle(&arg.value, &elem);
                    // B-2026-08-14-1 — reject an implicit NARROWING into the
                    // element slot. See the `Set` arms in `stdlib_map.rs` for
                    // why infer-then-compare misses it.
                    self.check_int_widening_coercion(&arg.value, &elem, &at);
                    // B-2026-08-14-12 — and the float-narrowing sibling,
                    // so an element slot rejects `f64 -> f32` exactly as a
                    // scalar `let` does.
                    self.check_float_narrowing_coercion(&arg.value, &elem, &at);
                    // B-2026-08-14-6 — the int-to-float sibling; see
                    // `Vec.push`. A lookup PROBE needs it as much as a store:
                    // an unconverted `Int` needle never matches a `Float`
                    // element.
                    self.record_float_coercion(&arg.value, &elem, &at);
                    // B-2026-08-19-21 — `binary_search` is a PROBE (design.md
                    // spells it `needle: ref T`), so it peels for the
                    // assignability comparison exactly as `contains` does.
                    let probe_at = crate::typechecker::peel_probe_ref(&at);
                    if self.is_elem_view(&elem, &probe_at) {
                        continue;
                    }
                    self.check_assignable(&elem, &probe_at, arg.value.span);
                }
                // B-2026-08-11-7 — binary search is only meaningful over a
                // total order (and over data sorted by it). Not named in the
                // row; found ungated while fixing its siblings.
                self.require_ord_element(&elem, "Vec", "binary_search", span);
                option_i64
            }
            "split_at" => {
                for arg in args {
                    let at = self.infer_expr(&arg.value);
                    self.check_i64_arg(&arg.value, &at);
                }
                Type::Tuple(vec![slice_elem.clone(), slice_elem])
            }
            // B-2026-08-10-4 — the Vec receiver of the mutable partition. The
            // spec names `Vec[T]` and `mut Slice[T]` as the two receivers.
            // Unlike the Slice arm there is no `mutable` flag to test here:
            // a Vec's mutation surface is checked at the binding layer, the
            // same way `sort` / `reverse` / `clear` are on this receiver.
            "split_at_mut" => {
                for arg in args {
                    let at = self.infer_expr(&arg.value);
                    self.check_i64_arg(&arg.value, &at);
                }
                let mut_slice = Type::Slice {
                    element: Box::new(elem.clone()),
                    mutable: true,
                };
                Type::Tuple(vec![mut_slice.clone(), mut_slice])
            }
            // B-2026-10-23-5 — a `Vec` receiver finds every `Slice` method
            // (docs/library/collections.md), `to_vec` among them: a copy
            // into a new `Vec`, the value `clone` gives.
            "try_into_array" => self.infer_try_into_array(&elem, args, span),
            "to_vec" => {
                self.expect_no_args("Vec.to_vec", args, span);
                let vec = Type::Named {
                    name: "Vec".to_string(),
                    args: vec![elem.clone()],
                };
                self.require_elements_clone(".to_vec()", &vec, span);
                vec
            }
            "chunks" | "windows" => {
                for arg in args {
                    let at = self.infer_expr(&arg.value);
                    self.check_i64_arg(&arg.value, &at);
                }
                vec_slice
            }
            // ── In-place mutators (binding-layer mut-checked) ─────
            // B-2026-08-11-7: `sort` needs a total order on the element type;
            // `reverse` compares nothing, so it stays ungated (they shared an
            // arm, which is part of why the check was never added).
            "sort" | "sort_desc" => {
                self.expect_no_args(
                    if method == "sort_desc" {
                        "Vec.sort_desc"
                    } else {
                        "Vec.sort"
                    },
                    args,
                    span,
                );
                self.require_ord_element(&elem, "Vec", method, span);
                Type::Unit
            }
            "reverse" => {
                self.expect_no_args("Vec.reverse", args, span);
                Type::Unit
            }
            "clear" => {
                // Empty the Vec (drop every element, length → 0). No-arg
                // in-place mutator; codegen reuses the element-drop fn so the
                // heap-owning elements can't leak (`vec_method.rs`).
                self.expect_no_args("Vec.clear", args, span);
                Type::Unit
            }
            "truncate" => {
                // Shorten the Vec to at most `n` elements, dropping (and
                // freeing, for heap-owning element types) the [n, len) tail;
                // `n >= len` is a no-op and `n < 0` clamps to 0. In-place
                // mutator (binding-layer mut-checked via the `Vec.truncate`
                // entry in ownership.rs; seeded receiver-mutating in
                // effectchecker.rs so the auto-parallelizer serializes it —
                // B-2026-07-14-17). Codegen drops the tail via the element-drop
                // fn (`vec_method.rs`).
                if args.len() != 1 {
                    self.type_error(
                        format!(
                            "Vec.truncate expects 1 argument (new length), found {}",
                            args.len()
                        ),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                } else {
                    let at = self.infer_expr(&args[0].value);
                    self.check_i64_arg(&args[0].value, &at);
                }
                Type::Unit
            }
            // `is_sorted() -> bool` — design.md § Contracts uses it as the
            // worked example of a `requires` precondition (`requires
            // haystack.is_sorted()` on `binary_search`) and of a struct
            // `invariant` (`invariant self.data.is_sorted()`), so the spec's
            // own contracts example did not compile without it (B-2026-08-21-10).
            //
            // Gated by `require_ord_element` for the same reason `sort` /
            // `sorted` are: on an IEEE float element the answer is not
            // well-defined, and the two backends disagree about it.
            "is_sorted" => {
                self.expect_no_args("Vec.is_sorted", args, span);
                self.require_ord_element(&elem, "Vec", "is_sorted", span);
                Type::Bool
            }
            "sorted" => {
                self.expect_no_args("Vec.sorted", args, span);
                self.require_ord_element(&elem, "Vec", "sorted", span);
                vec_elem
            }
            "fill" => {
                for arg in args {
                    // `fill` clones its argument into every slot, so it
                    // borrows it (collections.md; B-2026-11-26-70).
                    let at = self.infer_expr(&arg.value);
                    let at = crate::typechecker::peel_probe_ref(&at);
                    // B-2026-08-14-1 — reject an implicit NARROWING into the
                    // element slot. See the `Set` arms in `stdlib_map.rs` for
                    // why infer-then-compare misses it.
                    self.check_int_widening_coercion(&arg.value, &elem, &at);
                    // B-2026-08-14-12 — and the float-narrowing sibling,
                    // so an element slot rejects `f64 -> f32` exactly as a
                    // scalar `let` does.
                    self.check_float_narrowing_coercion(&arg.value, &elem, &at);
                    // B-2026-08-14-6 — the int-to-float sibling; see
                    // `Vec.push`. A lookup PROBE needs it as much as a store:
                    // an unconverted `Int` needle never matches a `Float`
                    // element.
                    self.record_float_coercion(&arg.value, &elem, &at);
                    self.check_assignable(&elem, &at, arg.value.span);
                    self.require_value_clone("fill", &elem, &arg.value.span);
                }
                Type::Unit
            }
            "swap" => {
                for arg in args {
                    let at = self.infer_expr(&arg.value);
                    self.check_i64_arg(&arg.value, &at);
                }
                Type::Unit
            }
            // Any other method: fall through to the generic dispatch.
            _ => return None,
        };
        Some(result)
    }

    /// Emit a `WrongNumberOfArgs` diagnostic if `args` is non-empty, for a
    /// method that takes none. Shared by the no-arg arms of `infer_vec_method`.
    /// `last([n])` — end-relative access (B-2026-08-20-39).
    ///
    /// design.md § Numeric Semantics rules out Python-style wrap-around
    /// (`-1` as an index is always a bug, and panics) and names this as the
    /// replacement: *"For end-relative access, use `.last(n)` where `n`
    /// defaults to 0: `v.last()` returns the last element, `v.last(1)` the
    /// second-to-last"*. The no-argument half shipped; the argument half did
    /// not, so the paragraph closed one door and pointed at a half-built one.
    ///
    /// Accepts zero or one `i64`, and returns `Option[T]` either way — see
    /// the note on the interpreter's `last` arm for why the spec's "panics"
    /// clause is not what this implements.
    pub(super) fn expect_optional_index_arg(&mut self, what: &str, args: &[CallArg], span: &Span) {
        if args.len() > 1 {
            self.type_error(
                format!("{}() takes at most one argument", what),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
        }
        for arg in args {
            let at = self.infer_expr(&arg.value);
            self.check_i64_arg(&arg.value, &at);
        }
    }

    pub(super) fn expect_no_args(&mut self, what: &str, args: &[CallArg], span: &Span) {
        if !args.is_empty() {
            self.type_error(
                format!("{}() takes no arguments", what),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
        }
    }

    /// A method that changes a slice in place, called on a read-only
    /// `Slice[T]`. A local bound from a view (`let mut b = s.bytes()`) is
    /// one: `let mut` does not make the view writable, and the writer's
    /// likely intent is an owned copy, so `.to_vec()` on its initializer is
    /// the fix (B-2026-11-08-64; `core_ref_write` offers the same edit for
    /// an assignment through it).
    /// Note or forget `let name = <value>` in `read_only_slice_lets`.
    pub(super) fn note_read_only_slice_let(&mut self, name: &str, value: &Expr, ty: &Type) {
        let view = matches!(self.resolved_now(ty), Type::Slice { mutable: false, .. });
        let postfix = match &value.kind {
            ExprKind::Index { index, .. } => !matches!(index.kind, ExprKind::Range { .. }),
            ExprKind::MethodCall { .. }
            | ExprKind::Call { .. }
            | ExprKind::FieldAccess { .. }
            | ExprKind::TupleIndex { .. }
            | ExprKind::Identifier(_) => true,
            _ => false,
        };
        if view && postfix {
            self.read_only_slice_lets
                .insert(name.to_string(), value.span);
        } else {
            self.read_only_slice_lets.remove(name);
        }
    }

    pub(super) fn read_only_slice_method_error(
        &mut self,
        method: &str,
        object: &Expr,
        span: &Span,
    ) {
        let ExprKind::Identifier(name) = &object.kind else {
            self.type_error(
                format!(
                    "Slice.{method}() requires a mutable slice (`mut Slice[T]`); this one is a \
                     read-only view (library/collections.md). Copy the elements with \
                     `.to_vec()` to get a `Vec` of your own"
                ),
                *span,
                TypeErrorKind::TypeMismatch,
            );
            return;
        };
        let message = format!(
            "`{name}` is a read-only `Slice`, a view of another value's elements, so \
             `{name}.{method}()` cannot change it: Slice.{method}() requires a mutable slice \
             (`mut Slice[T]`), and `let mut` does not make a view writable \
             (library/collections.md). Copy the elements with `.to_vec()` to get a `Vec` \
             of your own"
        );
        match self.read_only_slice_lets.get(name.as_str()) {
            Some(value) => {
                let fix = super::FixIt {
                    span: Span {
                        offset: value.offset + value.length,
                        length: 0,
                        ..*value
                    },
                    replacement: ".to_vec()".to_string(),
                };
                self.type_error_with_fix_it(message, *span, TypeErrorKind::TypeMismatch, fix);
            }
            None => self.type_error(message, *span, TypeErrorKind::TypeMismatch),
        }
    }
}

/// A char argument: a `char`, or a `ref char` read through (a `Copy` value
/// is read through its reference where a `T` is expected, as for a user
/// fn's parameter; B-2026-10-14-2), or an earlier error.
fn is_char_arg(t: &Type) -> bool {
    match t {
        Type::Char | Type::Error => true,
        Type::Ref(inner) => matches!(**inner, Type::Char),
        _ => false,
    }
}

/// An integer argument to a string method's index, count or length: an
/// integer, or a borrow of one, which is read as its value the way an `i64`
/// parameter reads it (`for len in lens.iter() { s.substring(0, len) }`,
/// B-2026-11-01-4).
fn is_integer_argument(ty: &Type) -> bool {
    match ty {
        Type::Int(_) | Type::Error => true,
        Type::Ref(inner) | Type::MutRef(inner) => matches!(inner.as_ref(), Type::Int(_)),
        _ => false,
    }
}
