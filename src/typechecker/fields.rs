//! Field access and struct-literal inference.
//!
//! Houses `infer_field_access` (with primitive-type associated-constant
//! lookup), `check_cross_module_field_access` (CR-24 slice 6b
//! private-field visibility check), `infer_imported_field_access`
//! (imported-struct field-access surface), and `infer_struct_literal`
//! (positional/named field literal inference, shared-struct
//! recognition).

use crate::ast::*;
use crate::token::Span;
use rustc_hash::FxHashSet;
use std::collections::{HashMap, HashSet};

use super::const_eval::primitive_const_type;
use super::env::StructInfo;
use super::inference::{
    resolve_type_var_top, resolve_type_vars, substitute_type_params, unify_types,
};
use super::types::{SubstValue, Type, TypeVarId};
use super::{
    extract_derived_traits, extract_must_use_message, find_struct_def,
    shared_struct_mut_field_names, TypeErrorKind,
};

/// Project a refinement-typed field-access receiver to its base, peeling
/// *through* one borrow layer (`ref Adult` → `ref Person`) so the
/// borrow-aware arms of `infer_field_access` keep working unchanged. Every
/// other `Type` — including a borrow of a non-refinement — passes through
/// untouched. Takes the receiver by value so the common (non-refinement)
/// path costs no clone. See the call site for why the projection is
/// unconditional (B-2026-07-29-26).
fn project_refinement_receiver(ty: Type) -> Type {
    match ty {
        Type::Refinement { base, .. } => *base,
        Type::Ref(inner) => match *inner {
            Type::Refinement { base, .. } => Type::Ref(base),
            other => Type::Ref(Box::new(other)),
        },
        Type::MutRef(inner) => match *inner {
            Type::Refinement { base, .. } => Type::MutRef(base),
            other => Type::MutRef(Box::new(other)),
        },
        other => other,
    }
}

impl<'a> super::TypeChecker<'a> {
    /// A field access (`x.field`) whose receiver is a type with no named
    /// fields — a primitive (`i64`/`f64`/`bool`/`char`), `String`, or any other
    /// non-struct/non-union type. Emits a clean `no field '…' on type '…'`
    /// diagnostic and returns `Type::Error`. Before this, these arms returned
    /// the *silent* `Type::Error` with no diagnostic, so `"42".parse` /
    /// `n.foo` PASSED `karac check` and then ICE'd the interpreter (field access
    /// on a `Value::String`) / failed codegen ("Undefined variable") — a
    /// soundness/diagnostics hole (B-2026-07-18-23). Method calls and struct
    /// field access were already checked; only bare field access on a fieldless
    /// receiver leaked through. Numeric tuple indexing (`t.0`) is a distinct AST
    /// node (`TupleIndex`) and never reaches here.
    fn field_access_on_fieldless_type(&mut self, field: &str, obj_ty: &Type, span: &Span) -> Type {
        // A tuple, closure or function type is named by its type as written,
        // never by a placeholder: a tuple's table key is the internal
        // `Tuple` its trait impls are filed under (B-2026-11-21-30).
        let ty_name = super::types::impl_table_key(obj_ty)
            .filter(|_| !matches!(obj_ty, Type::Tuple(_) | Type::Pointer { .. }))
            .map(|(n, _)| n)
            .unwrap_or_else(|| super::types::type_display(obj_ty));
        self.type_error(
            format!("no field '{field}' on type '{ty_name}'"),
            *span,
            TypeErrorKind::TypeMismatch,
        );
        Type::Error
    }

    /// The type of `ty.method` named as a value when `ty` is a built-in type
    /// whose method the compiler implements natively: the signature of the
    /// library's `method_value_{ty}_{method}`, which the MIR builder lowers
    /// the value to (runtime/stdlib/source/method_values.kara;
    /// B-2026-11-24-7).
    pub(super) fn builtin_method_value(
        &mut self,
        ty: &str,
        method: &str,
        span: Span,
    ) -> Option<Type> {
        let wrapper = format!("method_value_{ty}_{method}");
        let sig = self.env.functions.get(&wrapper)?;
        // A container's (`Vec.len`) is generic over its elements: each use
        // takes fresh parameters, solved from where the value goes, as a
        // generic function named as a value does (B-2026-11-25-40).
        let (params, return_type) = (sig.params.clone(), sig.return_type.clone());
        let fresh = super::inference::instantiate_signature_with_fresh_vars(
            &params,
            &return_type,
            &mut self.env.next_type_var,
            &mut self.env.next_const_var,
        );
        self.defer_fn_value_bounds(&wrapper, &fresh, span);
        Some(Type::Function {
            cross_task: Default::default(),
            params: fresh.params,
            return_type: Box::new(fresh.return_type),
        })
    }

    pub(super) fn infer_field_access(&mut self, object: &Expr, field: &str, span: &Span) -> Type {
        // Primitive-type associated constants — `i64.MAX`, `f64.INFINITY`,
        // `usize.MAX`, etc. The parser emits these as
        // `FieldAccess { object: Identifier("<primitive>"), field: "<NAME>" }`.
        // Intercept here before `infer_expr(object)` would silently return
        // `Type::Error` for the bare primitive identifier. The lookup
        // returns the const's typed surface so downstream code (`let x =
        // i64.MAX;`) sees the right `Type::Int(I64)` etc.
        if let ExprKind::Identifier(name) = &object.kind {
            if let Some(cv) = crate::prelude::lookup_primitive_const(name, field) {
                // `usize.MAX` (Rust's `usize::MAX` sentinel) is a written
                // `usize` too: when the program's other `usize`s become
                // `i64`, it becomes `i64.MAX` with them (B-2026-11-08-49).
                if (name == "usize" || name == "isize")
                    && object.span.offset < self.program.library_start.unwrap_or(usize::MAX)
                {
                    self.written_pointer_ints
                        .insert(object.span.offset, object.span);
                }
                return primitive_const_type(cv);
            }
            // `ExitCode.SUCCESS` / `ExitCode.FAILURE` — paren-free
            // associated constants of the `ExitCode` distinct type
            // (Phase-8 entry-point contract Slice B). These resolve to
            // the `ExitCode` type itself (NOT the bare `i32` base) so
            // `main() -> ExitCode { ExitCode.SUCCESS }` type-checks; the
            // interpreter / codegen sibling intercepts yield the matching
            // `0` / `1` value / constant.
            if crate::prelude::lookup_exitcode_const(name, field).is_some() {
                return Type::Named {
                    name: name.clone(),
                    args: Vec::new(),
                };
            }
        }
        // A built-in type's method named as a value (`i64.abs`,
        // `char.is_alphabetic`): the library function that stands for it
        // (B-2026-11-24-7).
        if let ExprKind::Identifier(name) = &object.kind {
            if self.local_scope.lookup(name).is_none() {
                if let Some(t) = self.builtin_method_value(name, field, *span) {
                    // Environment-free, as a function item is: `let g =
                    // i64.abs;` crosses into a task (B-2026-11-25-43).
                    self.fn_item_spans
                        .insert(crate::resolver::SpanKey::from_span(span));
                    return t;
                }
            }
        }
        // `f64.total_cmp` named as a value is the comparator
        // `fn(f64, f64) -> Ordering` (`w.sort_by(f64.total_cmp)`,
        // docs/library/collections.md; B-2026-10-21-30).
        if let ExprKind::Identifier(name) = &object.kind {
            if field == "total_cmp"
                && matches!(name.as_str(), "f64" | "f32")
                && self.local_scope.lookup(name).is_none()
            {
                let f = if name == "f64" {
                    Type::Float(super::types::FloatSize::F64)
                } else {
                    Type::Float(super::types::FloatSize::F32)
                };
                return Type::Function {
                    cross_task: Default::default(),
                    params: vec![f.clone(), f],
                    return_type: Box::new(Type::Named {
                        name: "Ordering".to_string(),
                        args: Vec::new(),
                    }),
                };
            }
        }
        // `i64.checked_add` as a value: a method with no library function to
        // stand for it is refused as that, not as a missing constant
        // (B-2026-11-25-40).
        if let ExprKind::Identifier(name) = &object.kind {
            if self.local_scope.lookup(name).is_none()
                && super::method_ufcs::builtin_type_has_method(name, field)
            {
                self.type_error(
                    super::method_ufcs::builtin_method_value_refusal(name, field),
                    *span,
                    TypeErrorKind::TypeMismatch,
                );
                return Type::Error;
            }
        }
        // B-2026-10-20-23 — an unknown constant on a primitive type
        // (`f64.FOO`, `u8.MAXX`) is reported here; it used to be a silent
        // `Type::Error` that only the MIR builder noticed.
        if let ExprKind::Identifier(name) = &object.kind {
            if self.local_scope.lookup(name).is_none()
                && crate::prelude::PRIMITIVE_CONSTS
                    .iter()
                    .any(|(t, _, _)| *t == name.as_str())
            {
                let mut known: Vec<&str> = crate::prelude::PRIMITIVE_CONSTS
                    .iter()
                    .filter(|(t, _, _)| *t == name.as_str())
                    .map(|(_, c, _)| *c)
                    .collect();
                let consts = known.join(", ");
                known.extend(
                    super::method_ufcs::builtin_type_methods(name)
                        .into_iter()
                        .filter(|m| {
                            crate::method_value_gen::wrapper_source(name, m).is_some()
                                || include_str!("../../runtime/stdlib/source/method_values.kara")
                                    .contains(&format!("fn method_value_{name}_{m}("))
                                || self
                                    .env
                                    .functions
                                    .contains_key(&format!("method_value_{name}_{m}"))
                                || (*m == "total_cmp" && matches!(name.as_str(), "f64" | "f32"))
                        }),
                );
                match crate::edit_distance::suggest_similar(field, &known) {
                    Some(c) if span.length > name.len() + 1 + field.len() => self.type_error(
                        format!("no associated constant `{field}` on `{name}`; did you mean `{name}.{c}`?"),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    ),
                    Some(c) => self.type_error_with_fix_it(
                        format!(
                            "no associated constant `{field}` on `{name}`; did you mean \
                             `{name}.{c}`?"
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                        super::FixIt {
                            span: Span {
                                offset: span.offset + span.length - field.len(),
                                length: field.len(),
                                ..*span
                            },
                            replacement: c.to_string(),
                        },
                    ),
                    None => self.type_error(
                        format!(
                            "no associated constant `{field}` on `{name}`; its constants \
                             are {consts}"
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    ),
                }
                return Type::Error;
            }
        }
        // A bare TYPE NAME as the field-access base, with the const intercepts
        // above having already declined it (`i64.NONEXISTENT`). Return the
        // historical silent `Type::Error` WITHOUT routing through `infer_expr`,
        // whose bare-identifier arm would otherwise raise B-2026-08-11-6's
        // "type, not a function" diagnostic — wrong wording for a field access,
        // and a behaviour change this file does not own. Tightening it into a
        // proper "unknown associated const" diagnostic is the follow-up that
        // `test_primitive_const_unknown_silent_fall_through` already names.
        if let ExprKind::Identifier(name) = &object.kind {
            if self.local_scope.lookup(name).is_none()
                && self.type_name_in_value_position_message(name).is_some()
            {
                return Type::Error;
            }
        }
        let obj_ty = self.infer_expr(object);
        if matches!(
            field,
            "length" | "Length" | "Count" | "size" | "count" | "isEmpty"
        ) {
            if let Some(t) = self.foreign_length_field(object, &obj_ty, field, span) {
                return t;
            }
        }
        self.infer_field_access_on_ty(obj_ty, field, span)
    }

    /// `v.length` (JavaScript), `v.Count` / `s.Length` (C#), `v.size`
    /// (Kotlin) on a collection or text, which has no fields: Kāra's
    /// `v.len()` (B-2026-11-24-8). `len` counts a text's bytes, as C#'s
    /// `Length` and JavaScript's `length` count its UTF-16 units: the two
    /// agree on ASCII text, and the note says how to count characters.
    fn foreign_length_field(
        &mut self,
        object: &Expr,
        obj_ty: &Type,
        field: &str,
        span: &Span,
    ) -> Option<Type> {
        let ty = super::expr_ops::strip_refs_for_compare(obj_ty);
        let (kind, texty) = match ty {
            Type::Str => ("text", true),
            // A program's own struct of the name (`struct Map { size: i64 }`)
            // has its fields.
            Type::Named { name, .. }
                if self
                    .env
                    .structs
                    .get(name)
                    .is_some_and(|s| s.fields.iter().any(|(f, _, _)| f == field)) =>
            {
                return None
            }
            Type::Named { name, .. } => match name.as_str() {
                "String" | "StringSlice" => ("text", true),
                "Vec" | "VecDeque" | "Map" | "Set" | "SortedMap" | "SortedSet" | "Slice"
                | "PriorityQueue" => ("collection", false),
                _ => return None,
            },
            Type::Array { .. } | Type::Slice { .. } => ("collection", false),
            _ => return None,
        };
        let from = object.span.offset + object.span.length;
        let to = span.offset + span.length;
        if to <= from {
            return None;
        }
        let chars = if texty {
            "; `s.chars().count()` counts its characters"
        } else {
            ""
        };
        if field == "isEmpty" {
            self.type_error_with_fix_it(
                format!(
                    "no field 'isEmpty' on a {kind}: `.isEmpty` is Swift's; Kāra's is the \
                     method `.is_empty()`"
                ),
                *span,
                TypeErrorKind::UndefinedField,
                super::FixIt {
                    span: Span {
                        offset: from,
                        length: to - from,
                        ..object.span
                    },
                    replacement: ".is_empty()".to_string(),
                },
            );
            return Some(Type::Bool);
        }
        let lang = if field == "count" {
            "Swift's"
        } else {
            "JavaScript's, Java's, C#'s or Kotlin's"
        };
        self.type_error_with_fix_it(
            format!(
                "no field '{field}' on a {kind}: `.{field}` is {lang}; Kāra's is the method \
                 `.len()`{chars}"
            ),
            *span,
            TypeErrorKind::UndefinedField,
            super::FixIt {
                span: Span {
                    offset: from,
                    length: to - from,
                    ..object.span
                },
                replacement: ".len()".to_string(),
            },
        );
        Some(Type::Int(super::types::IntSize::I64))
    }

    /// Resolve `.field` on an object whose type is ALREADY known, with no
    /// second look at the expression that produced it.
    ///
    /// Split out of [`Self::infer_field_access`] for the one caller that must
    /// decide something about the receiver *before* the field is resolved:
    /// `gpu.<reduce>(<expr>.field)` has to know whether `<expr>` is a device
    /// buffer, and the only way to know is to infer it. Re-inferring it here
    /// would report every error inside it twice, so the caller infers once and
    /// hands the type down. Everything from the refinement projection onward is
    /// a pure function of `obj_ty`, which is what makes the split safe — the
    /// intercepts that DO need the syntax (primitive consts, a bare type name)
    /// stay above, in `infer_field_access`.
    pub(super) fn infer_field_access_on_ty(
        &mut self,
        obj_ty: Type,
        field: &str,
        span: &Span,
    ) -> Type {
        if obj_ty == Type::Error {
            return Type::Error;
        }

        // Refinement base-projection (B-2026-07-29-26). A refinement type
        // (`type Adult = Person where self.age > 17`) keeps a *nominal*
        // identity so construction sites stay gated (design.md § Refinement
        // Types), but it declares no fields of its own — every field it has
        // is the base's. Field access is a pure READ, so it projects
        // straight through the wrapper, the same way method dispatch falls
        // through to the base's methods when the refinement declares none
        // (`expr_method_call.rs` § "Refinement base-deref"). The projection
        // is unconditional rather than per-name because, unlike methods,
        // there is no way to declare a field on a refinement for the
        // refined identity to win with. Without it the receiver-name match
        // below fell to `field_access_on_fieldless_type` and reported
        // `no field 'name' on type 'Adult'`. Borrowed receivers project
        // *inside* the borrow so the `Ref` / `MutRef` arms still see a
        // `Named` inner and the field keeps its by-value declared type.
        let obj_ty = project_refinement_receiver(obj_ty);

        // Slice 1b: opaque foreign types (`unsafe extern { type Foo; }`)
        // have no fields visible to Kāra — the C side owns the layout, so
        // even `r.field` through a `ref Foo` / `mut ref Foo` has no
        // meaningful resolution. The bare `Type::Named` arm is a defensive
        // belt for typecheck-error-recovery flows; the by-value binding
        // itself would already have fired `E_OPAQUE_TYPE_REQUIRES_INDIRECTION`
        // upstream.
        let opaque_receiver_name = match &obj_ty {
            Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                Type::Named { name, .. } if self.env.opaque_foreign_types.contains(name) => {
                    Some(name.clone())
                }
                _ => None,
            },
            Type::Named { name, .. } if self.env.opaque_foreign_types.contains(name) => {
                Some(name.clone())
            }
            _ => None,
        };
        if let Some(name) = opaque_receiver_name {
            self.type_error(
                format!(
                    "error[E_OPAQUE_TYPE_NO_FIELDS]: opaque foreign type '{name}' \
                     has no fields visible to Kāra; the C side owns the layout. \
                     Field access through `ref {name}` / `mut ref {name}` is not \
                     supported — pass the reference to a foreign function declared \
                     in the same `unsafe extern {{ }}` block instead"
                ),
                *span,
                TypeErrorKind::TypeMismatch,
            );
            return Type::Error;
        }

        let type_name = match &obj_ty {
            Type::Named { name, .. } => name.clone(),
            // Shared-struct receivers (`Type::Shared(name)` — a `shared
            // struct N { ... }`'s value type) carry the same struct
            // definition lookup as a bare `Type::Named { name, args: [] }`.
            // Without this arm, `node.field` on a pattern-bound shared
            // handle falls through to `Type::Error` and silently breaks
            // every downstream consumer (match scrutinee inference,
            // method dispatch, pattern-binding type recording).
            Type::Shared(name) => name.clone(),
            // Field access through a `ref T` / `mut ref T` borrow — `r.field`
            // where `r: ref Foo` resolves identically to `u.field` where `u:
            // Foo`, peeling one borrow layer so the union / struct arms below
            // see the underlying name. The returned type is the field's own
            // (by-value) declared type — matching how codegen lowers the field
            // load and how the owned receiver resolves it. This must light up
            // structs (not just unions): without it a struct-field-access-
            // through-ref (`h.w` on `h: ref Holder`) returned `Type::Error`,
            // which silently poisoned the whole expression — most visibly a
            // `match ref_struct.field { Some(g) => ... }` whose payload binding
            // then never got its surface type recorded, so codegen mis-sized it
            // to a single word and truncated a multi-word payload (Vec/struct)
            // to its first word (B-2026-07-11-12). `Shared` inner (a
            // `shared struct` handle behind a borrow) routes through its name
            // the same way the bare `Type::Shared` arm above does. Generic
            // args are recovered from the inner `Named` by
            // `field_type_with_receiver_args`, which is already borrow-aware.
            Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                Type::Named { name, .. } => name.clone(),
                Type::Shared(name) => name.clone(),
                _ => return self.field_access_on_fieldless_type(field, &obj_ty, span),
            },
            _ => return self.field_access_on_fieldless_type(field, &obj_ty, span),
        };

        // Line 549 slice 2a: union receivers route here through the same
        // `Type::Named { name, ... }` shape that structs do (unions live
        // in their own `env.unions` map rather than `env.structs`). On
        // a successful field lookup, fire `E_UNION_READ_REQUIRES_UNSAFE`
        // unless we're inside an `unsafe { ... }` block OR the access
        // is the immediate LHS of a `StmtKind::Assign` (field assignment
        // is unconditionally safe per design.md § FFI Unions). Capture
        // `is_lhs` at entry and reset it for nested reads — `a.b.c = x`
        // where `a.b` reads union `a`'s field `b` must still fire.
        //
        // Slice 2b layers borrow-context routing on top of 2a: when the
        // typechecker entered the field access through a call-arg
        // position whose parameter is `ref T` / `mut ref T`,
        // `borrow_context` is `Some(_)` and the borrow-flavored
        // `E_UNION_BORROW_REQUIRES_UNSAFE` fires instead of the
        // read-flavored 2a code. The context is taken (cleared) on the
        // outermost union access so nested non-borrow union reads
        // inside the same arg expression still route through 2a.
        let is_lhs = self.assigning_lhs;
        self.assigning_lhs = false;
        let borrow_kind = self.borrow_context.take();
        // Taken alongside `borrow_context` and for the same reason: the flag
        // describes THIS argument's outermost place, so a nested field read
        // inside the same argument must not inherit it (B-2026-08-06-4).
        let mut_through_arg = std::mem::take(&mut self.mut_through_param_arg);
        let union_fields = self.env.unions.get(&type_name).map(|u| u.fields.clone());
        if let Some(fields) = union_fields {
            if !is_lhs && self.unsafe_depth == 0 {
                if let Some(kind) = borrow_kind {
                    self.type_error(
                        format!(
                            "error[E_UNION_BORROW_REQUIRES_UNSAFE]: borrowing \
                             field '{field}' of union '{type_name}' as \
                             `{kind} T` must be wrapped in an `unsafe \
                             {{ ... }}` block — the active variant of a \
                             union is not tracked by the type system, so the \
                             borrower is asserting they know which \
                             interpretation of the bytes is valid. Field \
                             *assignment* (`u.{field} = ...`) is \
                             unconditionally safe and does not require \
                             unsafe."
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                } else {
                    self.type_error(
                        format!(
                            "error[E_UNION_READ_REQUIRES_UNSAFE]: reading field \
                             '{field}' of union '{type_name}' must be wrapped in an \
                             `unsafe {{ ... }}` block — the active variant of a \
                             union is not tracked by the type system, so the reader \
                             is asserting they know which interpretation of the \
                             bytes is valid. Field *assignment* (`u.{field} = ...`) \
                             is unconditionally safe and does not require unsafe."
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
            }
            for (fname, ftype, is_pub) in &fields {
                if fname == field {
                    if !*is_pub {
                        self.check_cross_module_field_access(&type_name, field, span);
                    }
                    return ftype.clone();
                }
            }
            let available: Vec<&str> = fields.iter().map(|(n, _, _)| n.as_str()).collect();
            let message = format!(
                "no field '{}' on union '{}', available fields: {}",
                field,
                type_name,
                available.join(", ")
            );
            match crate::edit_distance::suggest_similar(field, &available) {
                Some(c) => self.type_error_with_fix_it(
                    format!("{message}; did you mean '{c}'?"),
                    *span,
                    TypeErrorKind::UndefinedField,
                    super::FixIt {
                        span: Span {
                            offset: span.offset + span.length - field.len(),
                            length: field.len(),
                            ..*span
                        },
                        replacement: c.to_string(),
                    },
                ),
                None => self.type_error(message, *span, TypeErrorKind::UndefinedField),
            }
            return Type::Error;
        }

        if let Some(struct_info) = self.env.structs.get(&type_name) {
            let struct_info = struct_info.clone();
            for (fname, ftype, is_pub) in &struct_info.fields {
                if fname == field {
                    // CR-18 field-access half: reject non-`pub` field access
                    // on an imported struct from outside the defining module.
                    if !is_pub {
                        self.check_cross_module_field_access(&type_name, field, span);
                    }
                    // Shared/sync struct write-permission gate. When this field
                    // access is the immediate LHS of an assignment (`is_lhs`,
                    // captured at entry and reset for nested reads above), a
                    // non-`mut` field of a `shared`/`sync struct` cannot be
                    // reassigned — an immutable field may only be set in the
                    // constructing literal. Promotes the interpreter's
                    // defense-in-depth `write_shared_struct_field` runtime guard
                    // to a compile error, so `karac run`/`check`/`build` all
                    // reject rather than `build` silently accepting the write.
                    // B-2026-06-30-3.
                    //
                    // B-2026-08-05-41: assignment is not the only write
                    // spelling. Passing the field to a `mut ref T` parameter
                    // (`bump(mut n.val)`) hands the callee a mutable borrow of
                    // it, which is the same write with a different syntax — and
                    // it used to check clean while `n.val = 5` was correctly
                    // refused, so the rule was enforced against the spelling
                    // rather than against the operation. A plain `ref T`
                    // argument (a read borrow) still does not gate; widening to
                    // every borrow would make an immutable shared field
                    // unreadable through any `ref` callee.
                    //
                    // B-2026-08-06-4 completes that. The signal was
                    // `borrow_kind == Some("mut ref")`, which is once again the
                    // SPELLING: a `mut Slice[T]` formal is a `Type::Slice`, so
                    // it carries no borrow context at all and `zap(mut h.v)`
                    // walked straight past a gate that refused both `h.v = …`
                    // and `bump(mut h.v)`. `mut_through_param_arg` asks the
                    // question the rule is actually about — does this parameter
                    // WRITE THROUGH its argument — and `param_mutates_through`
                    // answers it for both spellings from one definition, shared
                    // with the `mut`-marker rule so the two cannot drift apart
                    // again. `borrow_context` was the wrong channel for it:
                    // that field's contract is about union diagnostics, where
                    // `mut Slice[T]` correctly does not count.
                    if (is_lhs || mut_through_arg)
                        && (struct_info.is_shared || struct_info.is_par)
                        && !struct_info.mut_fields.contains(field)
                    {
                        // A `sync` field is never `mut` (design.md § `sync
                        // struct`), so naming `mut` would point at an illegal
                        // fix (B-2026-11-04-72).
                        let message = if struct_info.is_par {
                            format!(
                                "field '{type_name}.{field}' of the sync type '{type_name}' \
                                 cannot be written: a sync value's plain fields are fixed at \
                                 construction, and state that changes lives in an `Atomic[T]` \
                                 or `Mutex[T]` field"
                            )
                        } else {
                            format!("shared struct field '{type_name}.{field}' is not declared mut")
                        };
                        // A `shared struct` declared in this file takes the
                        // fix at its declaration: `mut` before the field's
                        // name (kata 2046). A `sync` field never does.
                        let decl = (!struct_info.is_par)
                            .then(|| self.shared_field_decl_name_span(&type_name, field))
                            .flatten();
                        match decl {
                            Some(name_span) => self.type_error_with_fix_it(
                                format!("{message}; declare it `mut {field}` in `{type_name}`"),
                                *span,
                                TypeErrorKind::SharedFieldNotMut,
                                super::FixIt {
                                    span: Span {
                                        length: 0,
                                        ..name_span
                                    },
                                    replacement: "mut ".to_string(),
                                },
                            ),
                            None => {
                                self.type_error(message, *span, TypeErrorKind::SharedFieldNotMut)
                            }
                        }
                    }
                    // Substitute the receiver's concrete generic args into the
                    // field's declared type so `b.v` on `b: Box[f64]` resolves
                    // to `f64`, not the struct's bare param `T` (which then
                    // reads as `T` in arithmetic and lays out as the default
                    // i64 in codegen — B-2026-07-03-23).
                    let resolved = self.field_type_with_receiver_args(&obj_ty, &struct_info, ftype);
                    // Weak-field READ is an UPGRADE: `node.random` on a `weak T`
                    // field yields `Option[T]` — `Some(v)` while a strong ref to
                    // the target still exists, `None` once it's gone (design.md
                    // § Cycles, Swift-like; `docs/spikes/weak-refs.md`). A store
                    // LHS (`node.random = …`, captured as `is_lhs`) keeps the raw
                    // `weak T` place type so the assignment path coerces the RHS
                    // (the downgrade); only a read upgrades.
                    if !is_lhs {
                        if let Type::Weak(inner) = &resolved {
                            self.weak_slot_reads
                                .insert(crate::resolver::SpanKey::from_span(span));
                            return Type::Named {
                                name: "Option".to_string(),
                                args: vec![(**inner).clone()],
                            };
                        }
                    }
                    return resolved;
                }
            }
            // A `__`-prefixed field is the compiler's own (a runtime handle),
            // not one the program can name, so it is never offered. A library
            // type such as `Vec` declares no fields at all, and a list that
            // came out empty is left off rather than printed as nothing.
            let available: Vec<&str> = struct_info
                .fields
                .iter()
                .map(|(n, _, _)| n.as_str())
                .filter(|n| !n.starts_with("__"))
                .collect();
            let message = if available.is_empty() {
                format!("no field '{field}' on type '{type_name}', which has no fields")
            } else {
                format!(
                    "no field '{}' on struct '{}', available fields: {}",
                    field,
                    type_name,
                    available.join(", ")
                )
            };
            // The v2 `ExitStatus` has methods where the legacy one had
            // fields (B-2026-10-15-6): `success` keeps its meaning as a
            // call; `code` became an `Option[i32]`.
            let exit_status = type_name == "ExitStatus" && available.contains(&"exit_code");
            // `srv.lock().counts`: Rust reaches the locked value's field
            // through the guard's `Deref`. A guard has none; the value is
            // its `value` field (B-2026-11-15-73).
            let through_guard = type_name == "MutexGuard" && self.guarded_has_field(&obj_ty, field);
            match field {
                _ if through_guard => self.type_error_with_fix_it(
                    format!(
                        "{message}: a guard has no `Deref`, and the locked value is its `value` \
                         field, so this is `.value.{field}` (docs/library/concurrency.md § \
                         `Mutex[T]`)"
                    ),
                    *span,
                    TypeErrorKind::UndefinedField,
                    super::FixIt {
                        span: Span {
                            offset: span.offset + span.length - field.len(),
                            length: 0,
                            ..*span
                        },
                        replacement: "value.".to_string(),
                    },
                ),
                "success" if exit_status => self.type_error_with_fix_it(
                    format!("{message}; `success` is a method now: call `success()`"),
                    *span,
                    TypeErrorKind::UndefinedField,
                    super::FixIt {
                        span: Span {
                            offset: span.offset + span.length,
                            length: 0,
                            ..*span
                        },
                        replacement: "()".to_string(),
                    },
                ),
                // The fix keeps the old field's meaning, -1 when a signal
                // ended the process (B-2026-11-16-184).
                "code" if exit_status => self.type_error_with_fix_it(
                    format!(
                        "{message}; `code` is a method now: `code()` is an `Option[i32]`, \
                         `None` when a signal ended the process (the old field's -1 is \
                         `code().unwrap_or(-1)`)"
                    ),
                    *span,
                    TypeErrorKind::UndefinedField,
                    super::FixIt {
                        span: Span {
                            offset: span.offset + span.length,
                            length: 0,
                            ..*span
                        },
                        replacement: "().unwrap_or(-1)".to_string(),
                    },
                ),
                _ => match crate::edit_distance::suggest_similar(field, &available) {
                    Some(c) => self.type_error_with_fix_it(
                        format!("{message}; did you mean '{c}'?"),
                        *span,
                        TypeErrorKind::UndefinedField,
                        super::FixIt {
                            span: Span {
                                offset: span.offset + span.length - field.len(),
                                length: field.len(),
                                ..*span
                            },
                            replacement: c.to_string(),
                        },
                    ),
                    None => self.type_error(message, *span, TypeErrorKind::UndefinedField),
                },
            }
            Type::Error
        } else if self.env.enums.contains_key(&type_name) {
            // An enum has no fields: a variant's payload is reached by a
            // pattern. Without this arm the access fell to the imported-struct
            // probe below, which finds no struct and returns `Type::Error`
            // without a diagnostic, so `e.message` on an `IoError` checked
            // clean and only the MIR builder refused it (B-2026-10-31-18).
            self.type_error(
                format!(
                    "no field '{field}' on enum '{type_name}': an enum has no fields; \
                     `match` on its variants to reach a payload"
                ),
                *span,
                TypeErrorKind::UndefinedField,
            );
            Type::Error
        } else {
            // Not in the local env, but may be an imported struct — probe the
            // origin module directly so cross-module field access can still
            // be validated for CR-18.
            self.infer_imported_field_access(&type_name, field, span)
        }
    }

    /// Does the value a `MutexGuard[T]` receiver locks, a struct `T`, have
    /// the field `field`?
    fn guarded_has_field(&self, obj_ty: &Type, field: &str) -> bool {
        let guard = match obj_ty {
            Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
            t => t,
        };
        let Type::Named { args, .. } = guard else {
            return false;
        };
        let name = match args.first() {
            Some(Type::Named { name, .. }) | Some(Type::Shared(name)) => name,
            _ => return false,
        };
        self.env
            .structs
            .get(name)
            .is_some_and(|s| s.fields.iter().any(|(n, _, _)| n == field))
    }

    /// Substitute the receiver's concrete generic args into a struct field's
    /// declared type: `Box[f64]`'s field `v: T` resolves to `f64`. The receiver
    /// may be the bare value type or a `ref`/`mut ref` borrow of it; shared/`par`
    /// structs are non-generic (empty `generic_params`) so pass through. When the
    /// arg count doesn't line up (an under-inferred receiver), fall back to the
    /// raw declared type — no worse than the prior always-bare behavior.
    pub(super) fn field_type_with_receiver_args(
        &self,
        obj_ty: &Type,
        struct_info: &StructInfo,
        field_ty: &Type,
    ) -> Type {
        if struct_info.generic_params.is_empty() {
            return field_ty.clone();
        }
        let (name, args): (&str, &[Type]) = match obj_ty {
            Type::Named { name, args } => (name, args),
            Type::Ref(inner) | Type::MutRef(inner) => match inner.as_ref() {
                Type::Named { name, args } => (name, args),
                _ => return field_ty.clone(),
            },
            _ => return field_ty.clone(),
        };
        // B-2026-10-05-91 — the erased receiver of a concrete `impl G[i64]`
        // reads its fields at the impl's args, not at the bare parameters.
        // The generic half: inside `impl[T] Box2[T]` over `struct Box2[U]`,
        // a field declared `v: U` is the impl's `T`. Without it the struct's
        // own name for the parameter, which no bound in the impl names,
        // leaked into the field's type (B-2026-12-03-93).
        let args = match (
            &self.current_concrete_impl_target,
            &self.current_impl_target,
        ) {
            (
                Some(Type::Named {
                    name: target,
                    args: target_args,
                }),
                _,
            )
            | (
                None,
                Some(Type::Named {
                    name: target,
                    args: target_args,
                }),
            ) if args.is_empty() && target == name => target_args.as_slice(),
            _ => args,
        };
        if args.len() != struct_info.generic_params.len() {
            return field_ty.clone();
        }
        let subs: HashMap<String, SubstValue> = struct_info
            .generic_params
            .iter()
            .cloned()
            .zip(args.iter().map(|a| SubstValue::Type(a.clone())))
            .collect();
        substitute_type_params(field_ty, &subs)
    }

    /// Emit `E0111` ([`TypeErrorKind::PrivateFieldAccess`]) when a field is
    /// accessed on an imported struct from outside its defining module. For
    /// local structs (and when no `ProgramTree` is attached), silently
    /// accepts the access — slice 6b treats same-module field access as
    /// always allowed.
    pub(super) fn check_cross_module_field_access(
        &mut self,
        struct_name: &str,
        field: &str,
        span: &Span,
    ) {
        let Some(tree) = self.tree else { return };
        let Some(current_id) = self.current_module else {
            return;
        };
        let current_path = tree.module(current_id).path.clone();

        // Find the defining module. For a local struct, origin == current.
        let origin_path: Vec<String> = match self.type_origins.get(struct_name) {
            Some((path, _, _)) => path.clone(),
            None => self
                .unimported_struct_origin(struct_name)
                .unwrap_or_else(|| current_path.clone()),
        };
        if origin_path == current_path {
            // Same-module access — non-pub fields are always reachable to
            // sibling code.
            return;
        }
        let canonical = self
            .type_origins
            .get(struct_name)
            .map_or(struct_name, |(_, name, _)| name.as_str())
            .to_string();
        let private = tree
            .graph
            .by_path
            .get::<[String]>(&origin_path)
            .and_then(|&id| find_struct_def(tree.module(id), &canonical))
            .and_then(|sd| sd.fields.iter().find(|f| f.name == field))
            .is_some_and(|f| f.is_private);
        if let Some(message) = self.field_visibility_refusal(
            tree,
            &origin_path,
            current_id,
            private,
            field,
            struct_name,
        ) {
            self.type_error(message, *span, TypeErrorKind::PrivateFieldAccess);
        }
    }

    /// design.md §5: a field takes the three levels of §4 Visibility. With no
    /// keyword it is visible in its package, with `private` in its directory
    /// (B-2026-11-04-22; it was refused outside its defining module). The
    /// refusal's message, or `None` when `current` may read it.
    fn field_visibility_refusal(
        &self,
        tree: &crate::module::ProgramTree,
        origin_path: &[String],
        current: crate::module::ModuleId,
        private: bool,
        field: &str,
        struct_name: &str,
    ) -> Option<String> {
        let current_path = &tree.module(current).path;
        let dir = |p: &[String]| p[..p.len().saturating_sub(1)].to_vec();
        if private {
            return (dir(origin_path) != dir(current_path)).then(|| {
                format!(
                    "field '{field}' of struct '{struct_name}' is `private`: visible only to \
                     files in the same directory as module `{}`",
                    origin_path.join(".")
                )
            });
        }
        let package = |id: crate::module::ModuleId| tree.module(id).package.clone();
        let origin_pkg = tree
            .graph
            .by_path
            .get::<[String]>(origin_path)
            .and_then(|&id| package(id));
        (origin_pkg != package(current)).then(|| {
            format!(
                "field '{field}' of struct '{struct_name}' is not `pub`: only `pub` fields are \
                 visible outside package `{}`",
                origin_pkg.as_deref().unwrap_or("<root package>")
            )
        })
    }

    /// Emit `E0111` ([`TypeErrorKind::PrivateMethodAccess`]) when a method or
    /// associated function of an inherent impl of `type_name` is called from
    /// a module that may not see it: design.md §4's three levels hold for a
    /// method as for a free function, so a default-visibility one is
    /// visible in its package and a `private` one in its directory
    /// (B-2026-11-25-54). A trait's methods are as visible as the trait.
    /// Without a `ProgramTree`, and for a type no module of the tree
    /// declares an `impl` of (a library type), the call is allowed.
    pub(super) fn check_cross_module_method_access(
        &mut self,
        type_name: &str,
        method: &str,
        span: &Span,
    ) {
        let Some(tree) = self.tree else { return };
        let Some(current) = self.current_module else {
            return;
        };
        let canonical = self
            .type_origins
            .get(type_name)
            .map_or(type_name, |(_, name, _)| name.as_str())
            .to_string();
        let mut refusals = Vec::new();
        for m in tree.modules.iter().filter(|m| !m.is_synthetic) {
            for item in &m.items {
                let Item::ImplBlock(imp) = item else { continue };
                if imp.trait_name.is_some() {
                    continue;
                }
                let TypeKind::Path(path) = &imp.target_type.kind else {
                    continue;
                };
                if path.segments.last() != Some(&canonical) {
                    continue;
                }
                for it in &imp.items {
                    let ImplItem::Method(f) = it else { continue };
                    if f.name != method {
                        continue;
                    }
                    if f.is_pub || m.path == tree.module(current).path {
                        return;
                    }
                    match self.method_visibility_refusal(tree, &m.path, current, f.is_private) {
                        Some(why) => refusals.push(why),
                        None => return,
                    }
                }
            }
        }
        if let Some(why) = refusals.into_iter().next() {
            self.type_error(
                format!("`{canonical}.{method}` {why}"),
                *span,
                TypeErrorKind::PrivateMethodAccess,
            );
        }
    }

    /// Why a method declared in module `origin_path` is not visible from
    /// `current`, worded as a free function's `E0111` is, or `None` when it
    /// is.
    fn method_visibility_refusal(
        &self,
        tree: &crate::module::ProgramTree,
        origin_path: &[String],
        current: crate::module::ModuleId,
        private: bool,
    ) -> Option<String> {
        let current_path = &tree.module(current).path;
        let dir = |p: &[String]| p[..p.len().saturating_sub(1)].to_vec();
        let label = if origin_path.is_empty() {
            "(package root)".to_string()
        } else {
            origin_path.join(".")
        };
        if private {
            return (dir(origin_path) != dir(current_path)).then(|| {
                format!(
                    "in module `{label}` is `private` — visible only to files in the same \
                     directory"
                )
            });
        }
        let package = |id: crate::module::ModuleId| tree.module(id).package.clone();
        let origin_pkg = tree
            .graph
            .by_path
            .get::<[String]>(origin_path)
            .and_then(|&id| package(id));
        (origin_pkg != package(current)).then(|| {
            format!(
                "in package `{}` is not `pub` — only `pub` items can be used across packages",
                origin_pkg.as_deref().unwrap_or("<root package>")
            )
        })
    }

    /// Whether type `name`, marked `#[non_exhaustive]` or not, is seen from
    /// outside the package that defines it: a library type from a user
    /// function, or a type of another package of the tree (B-2026-11-07-23).
    /// The public functions in `name`'s defining module that return it
    /// (`lib.options`, `Options.new`), for the refusal of a struct literal of
    /// a `#[non_exhaustive]` type in another package, which design.md §
    /// `#[non_exhaustive]` says names the package's constructor function
    /// (B-2026-11-24-51). A direct return or one wrapped in `Result` or
    /// `Option` counts; empty when the module has none.
    pub(super) fn public_constructors(&self, name: &str) -> Vec<String> {
        let Some(tree) = self.tree else {
            return Vec::new();
        };
        let defines = |m: &crate::module::Module| {
            m.items
                .iter()
                .any(|it| matches!(it, Item::StructDef(sd) if sd.name == name))
        };
        let origin = match self.type_origins.get(name) {
            Some((path, _, _)) => tree.graph.by_path.get::<[String]>(path).copied(),
            None => tree
                .modules
                .iter()
                .position(|m| !m.is_synthetic && defines(m))
                .and_then(|i| {
                    tree.graph
                        .by_path
                        .get::<[String]>(&tree.modules[i].path)
                        .copied()
                }),
        };
        let Some(origin) = origin else {
            return Vec::new();
        };
        let module = tree.module(origin);
        fn returns(ty: &Option<crate::ast::TypeExpr>, names: &[&str]) -> bool {
            let Some(ty) = ty else { return false };
            let crate::ast::TypeKind::Path(p) = &ty.kind else {
                return false;
            };
            let Some(last) = p.segments.last() else {
                return false;
            };
            if names.contains(&last.as_str()) {
                return true;
            }
            matches!(last.as_str(), "Result" | "Option")
                && p.generic_args
                    .as_ref()
                    .and_then(|a| a.first())
                    .is_some_and(|a| {
                        matches!(a, crate::ast::GenericArg::Type(t)
                        if returns(&Some(t.clone()), names))
                    })
        }
        let mut out = Vec::new();
        let prefix = module.path.join(".");
        for it in &module.items {
            match it {
                Item::Function(f) if f.is_pub && returns(&f.return_type, &[name]) => {
                    out.push(if prefix.is_empty() {
                        f.name.clone()
                    } else {
                        format!("{prefix}.{}", f.name)
                    });
                }
                Item::ImplBlock(b) => {
                    let crate::ast::TypeKind::Path(p) = &b.target_type.kind else {
                        continue;
                    };
                    if p.segments.last().map(String::as_str) != Some(name) {
                        continue;
                    }
                    for m in &b.items {
                        if let crate::ast::ImplItem::Method(m) = m {
                            if m.is_pub
                                && m.self_param.is_none()
                                && returns(&m.return_type, &[name, "Self"])
                            {
                                out.push(format!("{name}.{}", m.name));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }

    pub(super) fn sees_from_outside(&self, name: &str, defining_stdlib_origin: bool) -> bool {
        if defining_stdlib_origin {
            return !self.current_fn_stdlib_origin;
        }
        let (Some(tree), Some(current)) = (self.tree, self.current_module) else {
            return false;
        };
        let defines = |m: &crate::module::Module| {
            m.items.iter().any(|it| match it {
                Item::StructDef(sd) => sd.name == name,
                Item::EnumDef(ed) => ed.name == name,
                _ => false,
            })
        };
        if defines(tree.module(current)) {
            return false;
        }
        let origin = match self.type_origins.get(name) {
            Some((path, _, _)) => tree.graph.by_path.get::<[String]>(path).copied(),
            None => tree
                .modules
                .iter()
                .position(|m| !m.is_synthetic && defines(m))
                .and_then(|i| {
                    tree.graph
                        .by_path
                        .get::<[String]>(&tree.modules[i].path)
                        .copied()
                }),
        };
        origin.is_some_and(|id| tree.module(id).package != tree.module(current).package)
    }

    /// Recompute [`TypeEnv::open_enums`] for the function about to be
    /// checked; returns the previous set for the caller to restore.
    pub(super) fn open_enums_for_current_fn(&mut self) -> FxHashSet<String> {
        let open: FxHashSet<String> = self
            .env
            .enums
            .iter()
            .filter(|(name, info)| {
                info.is_non_exhaustive && self.sees_from_outside(name, info.defining_stdlib_origin)
            })
            .map(|(name, _)| name.clone())
            .collect();
        std::mem::replace(&mut self.env.open_enums, open)
    }

    /// The module of the package that defines struct `name`, for a struct the
    /// current module neither defines nor imports: one it reaches only
    /// through another module's signature or field (`mk().secret` with only
    /// `mk` imported; B-2026-10-26-1). `None` for a local or a library struct.
    fn unimported_struct_origin(&self, name: &str) -> Option<Vec<String>> {
        let tree = self.tree?;
        let current_id = self.current_module?;
        let defines = |m: &crate::module::Module| {
            m.items
                .iter()
                .any(|it| matches!(it, Item::StructDef(sd) if sd.name == name))
        };
        if defines(tree.module(current_id)) {
            return None;
        }
        tree.modules
            .iter()
            .find(|m| !m.is_synthetic && defines(m))
            .map(|m| m.path.clone())
    }

    /// Access a field on a struct that isn't registered in the local env —
    /// typically an imported struct from another module. Consults the
    /// `ProgramTree` so we can (a) return the field type and (b) enforce
    /// the cross-module field-visibility rule.
    fn infer_imported_field_access(&mut self, struct_name: &str, field: &str, span: &Span) -> Type {
        let Some(tree) = self.tree else {
            return Type::Error;
        };
        let Some((origin_path, canonical_name)) = self
            .type_origins
            .get(struct_name)
            .map(|(path, name, _)| (path.clone(), name.clone()))
            .or_else(|| {
                self.unimported_struct_origin(struct_name)
                    .map(|path| (path, struct_name.to_string()))
            })
        else {
            return Type::Error;
        };
        let Some(&origin_id) = tree.graph.by_path.get::<[String]>(&origin_path) else {
            return Type::Error;
        };
        let origin_module = tree.module(origin_id);
        // Look up by the canonical name — `struct_name` here may be an
        // import alias (`import db.Connection as Conn` binds `Conn` but the
        // struct is defined as `Connection`). The canonical name survives
        // the chain walked in `collect_import_origins`.
        let Some(struct_def) = find_struct_def(origin_module, &canonical_name) else {
            return Type::Error;
        };
        let field_def = match struct_def.fields.iter().find(|f| f.name == field) {
            Some(f) => f,
            None => {
                let available: Vec<&str> =
                    struct_def.fields.iter().map(|f| f.name.as_str()).collect();
                self.type_error(
                    format!(
                        "no field '{}' on struct '{}', available fields: {}",
                        field,
                        struct_name,
                        available.join(", ")
                    ),
                    *span,
                    TypeErrorKind::UndefinedField,
                );
                return Type::Error;
            }
        };

        if !field_def.is_pub {
            // `origin_path` is guaranteed to differ from `current_module`'s
            // path: `type_origins` only holds cross-module entries, and
            // `unimported_struct_origin` answers only for another module.
            let private = field_def.is_private;
            if let Some(message) = self.current_module.and_then(|current| {
                self.field_visibility_refusal(
                    tree,
                    &origin_path,
                    current,
                    private,
                    field,
                    struct_name,
                )
            }) {
                self.type_error(message, *span, TypeErrorKind::PrivateFieldAccess);
            }
        }

        // Return the field's declared type. We lower the TypeExpr with an
        // empty generic scope — the origin module's generics are not in
        // scope here, and that's OK for slice-6b's coarse cross-module type
        // surface.
        self.lower_type_expr(&field_def.ty, &[])
    }

    // ── FFI Union Literals (line 549 slice 2c) ──────────────────

    /// Construct a value of an FFI union type via the
    /// `Name { field: value }` literal shape. The exactly-one-field
    /// rule is what makes union construction *safe* (design.md §
    /// FFI Unions): the bytes are written with a single named
    /// interpretation, so no reinterpretation is happening at the
    /// construction site, so no `unsafe { ... }` block is required.
    ///
    /// Diagnostic-shape contract:
    /// - Zero fields (`Foo {}`) and multi-field (`Foo { a: x, b: y }`)
    ///   both fire `E_UNION_LITERAL_REQUIRES_ONE_FIELD` at the literal
    ///   span; the message lists the available field names so the
    ///   recovery shape is obvious.
    /// - A spread base (`Foo { ..base }`) is rejected with the same
    ///   code — "copy remaining fields from base" is meaningless when
    ///   only one field is active at a time. The spread expression is
    ///   still inferred so its own diagnostics surface.
    /// - An unknown field name fires the standard undefined-field
    ///   diagnostic (mirroring slice 2a's union-field-access path)
    ///   naming the union and the available fields.
    /// - In every error case the field values are still typechecked
    ///   against the declared field type when known, falling back to
    ///   synth otherwise, so cascading diagnostics don't fire.
    pub(super) fn infer_union_literal(
        &mut self,
        union_name: &str,
        fields: &[FieldInit],
        spread: Option<&Expr>,
        span: &Span,
    ) -> Type {
        let union_fields = self
            .env
            .unions
            .get(union_name)
            .expect("caller verified union_name is in env.unions")
            .fields
            .clone();

        self.check_deprecated_use_at(span, union_name);
        self.check_unstable_use_at(span, union_name);

        if let Some(spread_expr) = spread {
            self.infer_expr(spread_expr);
            self.type_error(
                format!(
                    "error[E_UNION_LITERAL_REQUIRES_ONE_FIELD]: union '{union_name}' \
                     literal does not support spread base (`..base`) — a union's \
                     storage is shared by every field, so 'copy the remaining \
                     fields from base' is meaningless. Write `{union_name} \
                     {{ <field>: <expr> }}` with exactly one field instead."
                ),
                *span,
                TypeErrorKind::TypeMismatch,
            );
        }

        if fields.len() != 1 {
            let avail: Vec<String> = union_fields
                .iter()
                .map(|(n, _, _)| format!("'{n}'"))
                .collect();
            self.type_error(
                format!(
                    "error[E_UNION_LITERAL_REQUIRES_ONE_FIELD]: union \
                     '{union_name}' literal must name exactly one field — \
                     got {n}. A union's storage is shared by every field, so \
                     construction commits to one named interpretation. Write \
                     `{union_name} {{ <field>: <expr> }}` with one of: {avail}.",
                    n = fields.len(),
                    avail = avail.join(", "),
                ),
                *span,
                TypeErrorKind::TypeMismatch,
            );
        }

        for f in fields {
            let matched = union_fields
                .iter()
                .find(|(n, _, _)| n == &f.name)
                .map(|(_, ty, is_pub)| (ty.clone(), *is_pub));
            match matched {
                Some((expected_ty, is_pub)) => {
                    if !is_pub {
                        self.check_cross_module_field_access(union_name, &f.name, &f.span);
                    }
                    self.check_expr(&f.value, &expected_ty);
                }
                None => {
                    let avail: Vec<&str> =
                        union_fields.iter().map(|(n, _, _)| n.as_str()).collect();
                    self.type_error(
                        format!(
                            "no field '{}' on union '{}', available fields: {}",
                            f.name,
                            union_name,
                            avail.join(", ")
                        ),
                        f.span,
                        TypeErrorKind::UndefinedField,
                    );
                    self.infer_expr(&f.value);
                }
            }
        }

        Type::Named {
            name: union_name.to_string(),
            args: Vec::new(),
        }
    }

    // ── Struct Literals ─────────────────────────────────────────

    /// Resolve a module-qualified struct path (`module.Type`, `a.b.Type`) to a
    /// `StructInfo` by locating the defining module in the program tree and
    /// lowering its field types. Returns `None` for a bare (single-segment)
    /// path or when the addressed module has no such struct. Generics get an
    /// empty scope — cross-module generic construction is a coarse surface,
    /// matching `infer_imported_field_access`.
    fn resolve_qualified_struct_info(&mut self, path: &[String]) -> Option<StructInfo> {
        if path.len() < 2 {
            return None;
        }
        let tree = self.tree?;
        let name = path.last()?;
        let module_path = &path[..path.len() - 1];
        let &mid = tree.graph.by_path.get::<[String]>(module_path)?;
        let module = tree.module(mid);
        let sdef = find_struct_def(module, name)?;
        let gp = Self::generic_param_names(&sdef.generic_params);
        let fields: Vec<(String, Type, bool)> = sdef
            .fields
            .iter()
            .map(|f| (f.name.clone(), self.lower_type_expr(&f.ty, &gp), f.is_pub))
            .collect();
        let field_attrs: std::collections::HashMap<String, Vec<String>> = sdef
            .fields
            .iter()
            .filter(|f| !f.attributes.is_empty())
            .map(|f| {
                (
                    f.name.clone(),
                    f.attributes
                        .iter()
                        .map(crate::typechecker::render_attribute)
                        .collect(),
                )
            })
            .collect();
        Some(StructInfo {
            generic_params: gp,
            fields,
            field_attrs,
            mut_fields: shared_struct_mut_field_names(&sdef.fields),
            derived_traits: extract_derived_traits(&sdef.attributes),
            no_rc: sdef.no_rc,
            is_shared: sdef.is_shared,
            is_par: sdef.is_par,
            must_use_message: extract_must_use_message(&sdef.attributes),
            is_non_exhaustive: sdef.is_non_exhaustive,
            defining_stdlib_origin: sdef.stdlib_origin,
        })
    }

    /// Lower the EXPLICIT generic arguments written at a struct literal
    /// (`Connection[Disconnected] { .. }`) to `Type`s for use as the expected
    /// type args. Returns `None` — falling back to ordinary field-driven
    /// inference — when the struct is unknown or non-generic, so a stray
    /// `[...]` never changes how an existing program is inferred.
    ///
    /// Arity and argument-kind mismatches are reported here rather than
    /// silently dropped: writing the arguments out is an explicit claim about
    /// the type, and a wrong claim should be a diagnostic, not a fallback to
    /// inference that reports something less specific somewhere else.
    /// B-2026-08-24-3.
    /// B-2026-09-14-4 — the ENUM-keyed sibling of
    /// [`Self::lower_literal_generic_args`], for a qualified struct-shaped
    /// variant literal that pins its type arguments (`Sh[i64].S { v: 3 }`).
    ///
    /// Separate rather than a shared arity lookup because the two read
    /// different tables and name different things in their diagnostics: the
    /// struct form's `target_name` IS the type, while here the literal's last
    /// segment is the VARIANT and the arity belongs to the enum two segments
    /// up. Messages are word-for-word the struct form's so the two spellings
    /// read alike.
    pub(super) fn lower_variant_literal_generic_args(
        &mut self,
        enum_name: &str,
        args: &[crate::ast::GenericArg],
        span: &Span,
    ) -> Option<Vec<Type>> {
        let arity = self.env.enums.get(enum_name)?.generic_params.len();
        if arity == 0 {
            self.type_error(
                format!("`{enum_name}` is not generic, so it takes no type arguments here"),
                *span,
                TypeErrorKind::TypeMismatch,
            );
            return None;
        }
        let defaulted = self.env.generic_defaults.get(enum_name).map_or(0, |ps| {
            ps.iter().rev().take_while(|(_, d)| d.is_some()).count()
        });
        if args.len() > arity || args.len() + defaulted < arity {
            self.type_error(
                format!(
                    "`{enum_name}` takes {arity} type argument{}, but {} {} supplied here",
                    if arity == 1 { "" } else { "s" },
                    args.len(),
                    if args.len() == 1 { "was" } else { "were" },
                ),
                *span,
                TypeErrorKind::TypeMismatch,
            );
            return None;
        }
        let mut out = Vec::with_capacity(args.len());
        for a in args {
            match a {
                crate::ast::GenericArg::Type(te) => out.push(self.lower_type_expr(te, &[])),
                _ => {
                    self.type_error(
                        format!(
                            "`{enum_name}` expects type arguments here; \
                             a const or shape argument is not valid at an enum-variant literal"
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return None;
                }
            }
        }
        Some(self.fill_default_generic_args(enum_name, out))
    }

    pub(super) fn lower_literal_generic_args(
        &mut self,
        struct_name: &str,
        args: &[crate::ast::GenericArg],
        span: &Span,
    ) -> Option<Vec<Type>> {
        let arity = self.env.structs.get(struct_name)?.generic_params.len();
        if arity == 0 {
            self.type_error(
                format!("`{struct_name}` is not generic, so it takes no type arguments here"),
                *span,
                TypeErrorKind::TypeMismatch,
            );
            return None;
        }
        let defaulted = self.env.generic_defaults.get(struct_name).map_or(0, |ps| {
            ps.iter().rev().take_while(|(_, d)| d.is_some()).count()
        });
        if args.len() > arity || args.len() + defaulted < arity {
            self.type_error(
                format!(
                    "`{struct_name}` takes {arity} type argument{}, but {} {} supplied here",
                    if arity == 1 { "" } else { "s" },
                    args.len(),
                    if args.len() == 1 { "was" } else { "were" },
                ),
                *span,
                TypeErrorKind::TypeMismatch,
            );
            return None;
        }
        let mut out = Vec::with_capacity(args.len());
        for a in args {
            match a {
                crate::ast::GenericArg::Type(te) => out.push(self.lower_type_expr(te, &[])),
                _ => {
                    self.type_error(
                        format!(
                            "`{struct_name}` expects type arguments here; \
                             a const or shape argument is not valid at a struct literal"
                        ),
                        *span,
                        TypeErrorKind::TypeMismatch,
                    );
                    return None;
                }
            }
        }
        Some(self.fill_default_generic_args(struct_name, out))
    }

    /// design.md § Struct literals: the base of a struct update "must have
    /// the same struct type". `struct_spread` has already turned
    /// `D { a: 5, ..o }` into `D { a: 5, c: o.c }`, which any `o` with a `c`
    /// field satisfies, so the base it recorded is checked here
    /// (B-2026-10-15-101).
    fn check_struct_update_base(&mut self, struct_name: &str, span: &Span) {
        let Some(base) = self
            .program
            .struct_spread_bases
            .get(&crate::typechecker::SpanKey::from_span(span))
            .cloned()
        else {
            return;
        };
        let ty = self.infer_expr(&base);
        let ty = match resolve_type_var_top(&ty, &self.env.substitutions) {
            Type::Ref(inner) | Type::MutRef(inner) => *inner,
            t => t,
        };
        let name = match &ty {
            Type::Named { name, .. } => name.as_str(),
            _ => return,
        };
        if name != struct_name {
            self.type_error(
                format!(
                    "the base of a struct update must be a '{struct_name}', found '{}' \
                     (design.md § Struct literals): write the remaining fields out, \
                     or convert the base first",
                    super::types::type_display(&ty)
                ),
                base.span,
                TypeErrorKind::TypeMismatch,
            );
        }
    }

    /// A bare empty list literal `[]`.
    pub(super) fn is_empty_list_literal(e: &crate::ast::Expr) -> bool {
        matches!(&e.kind, crate::ast::ExprKind::ArrayLiteral(items) if items.is_empty())
    }

    /// Re-type every expression strictly inside `value` whose recorded type
    /// (or call frame) names one of `foreign`'s out-of-scope parameters with
    /// that parameter's variable (B-2026-11-17-133).
    fn reopen_foreign_params_under(
        &mut self,
        value: &crate::ast::Expr,
        foreign: &HashMap<String, SubstValue>,
    ) {
        let mut ids: Vec<(crate::ids::NodeId, crate::resolver::SpanKey)> = Vec::new();
        crate::span_visitor::for_each_expr(value, &mut |e| {
            if e.id != value.id && !e.id.is_dummy() {
                ids.push((e.id, crate::resolver::SpanKey::from_span(&e.span)));
            }
        });
        for (id, key) in ids {
            if let Some((ty, frame)) = self.node_types.get(&id).cloned() {
                if self.mentions_foreign_param(&ty) {
                    let opened = substitute_type_params(&ty, foreign);
                    self.node_types.insert(id, (opened.clone(), frame));
                    if self.expr_types.get(&key).is_some_and(|t| *t == ty) {
                        self.expr_types.insert(key, opened);
                    }
                }
            }
            let reopened: Option<Vec<(String, Type)>> = self.node_call_subs.get(&id).map(|call| {
                call.iter()
                    .filter(|(_, t)| self.mentions_foreign_param(t))
                    .map(|(n, t)| (n.clone(), substitute_type_params(t, foreign)))
                    .collect()
            });
            if let (Some(reopened), Some(call)) = (reopened, self.node_call_subs.get_mut(&id)) {
                for (n, t) in reopened {
                    call.insert(n, t);
                }
            }
        }
    }

    pub(super) fn infer_struct_literal(
        &mut self,
        path: &[String],
        fields: &[FieldInit],
        span: &Span,
    ) -> Type {
        self.infer_struct_literal_expected(path, fields, span, None, false)
    }

    /// [`infer_struct_literal`] for a literal that carried a spread base
    /// (`P { x: 1, ..base }`). Split out so the one call site that has the
    /// base in hand can say so without every other caller growing an argument.
    pub(super) fn infer_struct_literal_with_spread(
        &mut self,
        path: &[String],
        fields: &[FieldInit],
        span: &Span,
    ) -> Type {
        self.infer_struct_literal_expected(path, fields, span, None, true)
    }

    /// B-2026-10-05-96 — a bare `S { .. }` literal with no spread and
    /// no written generic args, the one form that takes its type args from the
    /// expected type it is checked against.
    fn is_unannotated_struct_literal(e: &Expr) -> bool {
        matches!(
            &e.kind,
            ExprKind::StructLiteral {
                spread: None,
                generic_args: None,
                ..
            }
        )
    }

    /// Struct-literal inference, optionally seeded by the type-args of an
    /// EXPECTED generic-struct type (`let b: Box[Vec[i64]] = Box { value:
    /// Vec.new() }`). Without a seed, each struct type param becomes a fresh
    /// metavar bound from the field values (the historical behavior). With a
    /// seed whose arity matches the struct's generic params, each param is
    /// pre-bound to the corresponding expected arg, so a field whose declared
    /// type IS a type param (`value: T`) gets the concrete slot (`Vec[i64]`)
    /// pushed into its value's `check_expr` — resolving a type-inferred
    /// constructor argument (`Vec.new()` / `Map.new()` / `"".to_string()`)
    /// that the field values alone leave as `?T` (B-2026-07-18-17). The
    /// non-generic-struct path and the unseeded generic path are unchanged.
    pub(super) fn infer_struct_literal_expected(
        &mut self,
        path: &[String],
        fields: &[FieldInit],
        span: &Span,
        expected_type_args: Option<&[Type]>,
        has_spread: bool,
    ) -> Type {
        // A shorthand field's value is its name, so a fix that edits the
        // value writes the field out first (B-2026-11-18-76).
        for f in fields.iter().filter(|f| f.shorthand) {
            self.shorthand_field_values.insert(
                crate::resolver::SpanKey::from_span(&f.value.span),
                f.name.clone(),
            );
        }
        let struct_name = path.last().cloned().unwrap_or_default();

        let struct_info = match self.env.structs.get(&struct_name) {
            Some(info) => info.clone(),
            None => match self.resolve_qualified_struct_info(path) {
                // Module-qualified construction `module.Type { .. }`: the type
                // is not bound by bare name in this module (only the module is
                // imported), so resolve its definition from the defining module
                // via the program tree. Mirrors how `module.Type` type
                // annotations and `module.fn()` calls already resolve.
                Some(info) => info,
                None => {
                    // Type-check field values anyway
                    for f in fields {
                        self.infer_expr(&f.value);
                    }
                    self.type_error(
                        format!("'{}' is not a struct", struct_name),
                        *span,
                        TypeErrorKind::NotAStruct,
                    );
                    return Type::Error;
                }
            },
        };

        self.check_struct_update_base(&struct_name, span);

        // `#[deprecated]` slice 4 — emit the deprecation warning when
        // the struct's defining decl carries a `Deprecation` payload.
        // Surface here is struct-literal construction (`Foo { ... }`);
        // the type-position reference (`var: Foo`) is covered by the
        // `lower_path_type` site, and the pattern reference is covered
        // by `check_pattern_against`'s struct-pattern arm.
        self.check_deprecated_use_at(span, &struct_name);
        self.check_unstable_use_at(span, &struct_name);

        // `#[non_exhaustive]` slice 4 — cross-package struct-literal
        // enforcement. A `pub struct` marked `#[non_exhaustive]` may
        // grow additional fields without breaking source compatibility;
        // outside-package consumers therefore cannot enumerate the
        // current field set in a literal (an added field would silently
        // become a missing-field error at the consumer). The defining
        // package retains exhaustive literal use because it owns the
        // shape. Today the only inter-package boundary the compiler
        // tracks is stdlib-vs-user (`stdlib_origin`); when richer
        // per-package boundaries land, the comparison below shifts at
        // this site without touching the `is_non_exhaustive` plumbing.
        if struct_info.is_non_exhaustive
            && self.sees_from_outside(&struct_name, struct_info.defining_stdlib_origin)
        {
            let ctors = self.public_constructors(&struct_name);
            let through = if ctors.is_empty() {
                format!(
                    "Construct through a function of the defining package that \
                     returns it (commonly `{struct_name}.new(...)`); it declares none"
                )
            } else {
                let list = ctors
                    .iter()
                    .map(|c| format!("`{c}(...)`"))
                    .collect::<Vec<_>>()
                    .join(" or ");
                format!("Construct it with the package's constructor, {list},")
            };
            self.type_error(
                format!(
                    "error[E_NON_EXHAUSTIVE_CROSS_PACKAGE_LITERAL]: \
                     cannot construct `{name}` with a struct literal — \
                     `{name}` is `#[non_exhaustive]` and defined in another \
                     package, so its field set may grow. {through} \
                     instead. See design.md § `#[non_exhaustive]` for \
                     Evolvable Public Types.",
                    name = struct_name
                ),
                *span,
                TypeErrorKind::NonExhaustiveCrossPackageLiteral,
            );
        }

        let expected_fields: HashSet<&str> = struct_info
            .fields
            .iter()
            .map(|(n, _, _)| n.as_str())
            .collect();
        let provided_fields: HashSet<&str> = fields.iter().map(|f| f.name.as_str()).collect();

        // Check for missing fields.
        //
        // A SPREAD BASE gets one targeted error instead. `P { x: 1, ..base }`
        // parses — syntax.md § Struct Literals admits `[".." EXPR]` — and the
        // base is then dropped on the floor: codegen's `StructLiteral` arm
        // binds `{ path, fields, .. }` and never reads it. Reporting "missing
        // field 'y'" for that blames the writer for the one thing they DID
        // supply, and points at a construct the compiler silently discarded
        // (B-2026-08-21-12). The interpreter, confusingly, implements the copy
        // — so the form is unreachable rather than merely useless, which is the
        // only reason there is no run-vs-build miscompile here today.
        let missing: Vec<&str> = struct_info
            .fields
            .iter()
            .map(|(n, _, _)| n.as_str())
            .filter(|n| !provided_fields.contains(n))
            .collect();
        if has_spread {
            // A spread that copies something was rewritten into explicit
            // copies before the resolver (src/struct_spread.rs), so the one
            // that reaches here gives every field already.
            let tail = if missing.is_empty() {
                "every field is given explicitly, so the base copies nothing: \
                 drop `..base`"
                    .to_string()
            } else {
                format!(
                    "copy the remaining {} explicitly instead: {}",
                    if missing.len() == 1 {
                        "field"
                    } else {
                        "fields"
                    },
                    missing
                        .iter()
                        .map(|f| format!("`{f}: <base>.{f}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            self.type_error(
                format!(
                    "error[E_STRUCT_LITERAL_SPREAD_UNSUPPORTED]: struct '{struct_name}' \
                     literal has a spread base (`..base`) with no effect; {tail}"
                ),
                *span,
                TypeErrorKind::TypeMismatch,
            );
        } else {
            for fname in &missing {
                self.type_error(
                    format!("missing field '{}' in struct '{}'", fname, struct_name),
                    *span,
                    TypeErrorKind::MissingField,
                );
            }
        }

        // Check for extra fields, and that each named field is visible here:
        // a literal names its fields as surely as a read does (design.md §5,
        // B-2026-11-04-46; a `private` field from another directory was
        // accepted in a literal).
        // Only a field without `pub` can be out of view, as at a field read
        // (B-2026-11-07-22: every field of another package's struct was
        // refused, `pub` ones included).
        // Competing typos claiming one candidate get no machine edit:
        // two renames to the same field would silently merge them.
        let mut claimed: HashMap<String, usize> = HashMap::new();
        for f in fields
            .iter()
            .filter(|f| !expected_fields.contains(f.name.as_str()))
        {
            let cands: Vec<&str> = struct_info
                .fields
                .iter()
                .map(|(n, _, _)| n.as_str())
                .filter(|n| !provided_fields.contains(n))
                .collect();
            if let Some(c) = crate::edit_distance::suggest_similar(&f.name, &cands) {
                *claimed.entry(c).or_default() += 1;
            }
        }
        for f in fields {
            let is_pub = struct_info
                .fields
                .iter()
                .any(|(n, _, is_pub)| n == &f.name && *is_pub);
            if expected_fields.contains(f.name.as_str()) && !is_pub {
                self.check_cross_module_field_access(&struct_name, &f.name, &f.span);
            }
            if !expected_fields.contains(f.name.as_str()) {
                // A name close to a field the literal does not already
                // give is that field mistyped, and renaming it also
                // answers the missing-field error beside this one; a
                // candidate already given would duplicate it.
                let candidates: Vec<&str> = struct_info
                    .fields
                    .iter()
                    .map(|(n, _, _)| n.as_str())
                    .filter(|n| !provided_fields.contains(n))
                    .collect();
                let message = format!("unknown field '{}' in struct '{}'", f.name, struct_name);
                match crate::edit_distance::suggest_similar(&f.name, &candidates) {
                    Some(c)
                        if claimed.get(&c).copied().unwrap_or(0) <= 1
                            && (if f.shorthand {
                                f.span.length == f.name.len()
                            } else {
                                let g = f.value.span.offset.saturating_sub(f.span.offset);
                                g == f.name.len() + 1 || g == f.name.len() + 2
                            }) =>
                    {
                        self.type_error_with_fix_it(
                            format!("{message}; did you mean '{c}'?"),
                            f.span,
                            TypeErrorKind::ExtraField,
                            super::FixIt {
                                span: Span {
                                    length: f.name.len(),
                                    ..f.span
                                },
                                // Shorthand: preserve the original value.
                                replacement: if f.shorthand {
                                    format!("{c}: {}", f.name)
                                } else {
                                    c.to_string()
                                },
                            },
                        )
                    }
                    Some(c) => self.type_error(
                        format!("{message}; did you mean '{c}'?"),
                        f.span,
                        TypeErrorKind::ExtraField,
                    ),
                    None => self.type_error(message, f.span, TypeErrorKind::ExtraField),
                }
            }
        }

        // Solve the struct's generic args from the field values so a literal of
        // a GENERIC struct types as `Box[f64]`, not the bare `Box`. Codegen
        // otherwise lays a bare `Box` out with a default i64 element and
        // silently mis-reads a non-i64 field under `build` (a `Box{v:2.5}`
        // prints garbage — B-2026-07-03-23). Each struct type param becomes a
        // fresh metavar; checking a field value against its param-substituted
        // declared type binds the metavar (the same instantiate → check →
        // resolve idiom generic calls use in `exprs.rs`). Non-generic structs
        // build an empty `param_subs` and behave exactly as before.
        let mut param_subs: HashMap<String, SubstValue> = HashMap::new();
        let mut id_to_name: HashMap<TypeVarId, String> = HashMap::new();
        // B-2026-10-19-9: the params a field value only echoed back (see the
        // field loop), left for the literal's context to decide.
        let mut echoed: HashSet<TypeVarId> = HashSet::new();
        // Seed the type params from the expected type's args when the caller
        // supplied a matching-arity generic-struct expectation (B-2026-07-18-17):
        // each param binds directly to its concrete expected arg, so the
        // field-check below can push a concrete slot into a `value: T` field.
        // Otherwise fall back to fresh metavars solved from the field values.
        let seeded = expected_type_args
            .filter(|a| a.len() == struct_info.generic_params.len() && !a.is_empty())
            .is_some();
        if seeded {
            let args = expected_type_args.unwrap();
            for (p, arg) in struct_info.generic_params.iter().zip(args.iter()) {
                param_subs.insert(p.clone(), SubstValue::Type(arg.clone()));
            }
        } else {
            let consts = self.env.const_param_positions.get(&struct_name).cloned();
            for (i, p) in struct_info.generic_params.iter().enumerate() {
                // A `const` parameter is a const variable, which an
                // `Array[T, N]` field or the literal's context fixes
                // (B-2026-11-13-80).
                if consts
                    .as_ref()
                    .and_then(|c| c.get(i))
                    .copied()
                    .unwrap_or(false)
                {
                    let id = super::types::ConstVarId(self.env.next_const_var);
                    self.env.next_const_var += 1;
                    param_subs.insert(
                        p.clone(),
                        SubstValue::Type(super::types::const_arg_type(
                            super::types::ConstArg::ConstVar(id),
                        )),
                    );
                    continue;
                }
                let var = self.env.fresh_type_var();
                if let Type::TypeVar(id) = var {
                    id_to_name.insert(id, p.clone());
                    param_subs.insert(p.clone(), SubstValue::Type(var));
                }
            }
        }

        // Type-check field values. `check_expr` against the field's declared
        // type keeps check-mode coercions firing (empty `Vec[]` / `Set[]` /
        // `Array[]`, `Into` / `TryInto`, closure pushdown, etc.). For a generic
        // struct, its returned actual type is then unified against the field's
        // param-substituted (fresh-metavar) slot to BIND the struct's type
        // params — the call-inference idiom: unify the actual value type into
        // the slot, don't `check_expr` against a raw metavar (which reports a
        // mismatch rather than binding). Fall back to synthesis for an unknown
        // field (already diagnosed above as an extra field).
        // B-2026-10-18-22: a field typed through a projection of another
        // field's parameter (`f: Fn(I.Item) -> I.Item` beside `it: I`) is
        // checked once the others have solved that parameter.
        let projects = |f: &FieldInit| {
            struct_info.fields.iter().any(|(n, t, _)| {
                n == &f.name
                    && struct_info
                        .generic_params
                        .iter()
                        .any(|p| super::types::type_mentions_assoc_projection_on(t, p))
            })
        };
        let mut ordered: Vec<&FieldInit> = fields.iter().collect();
        ordered.sort_by_key(|f| projects(f));
        for f in ordered {
            if let Some((_, expected_ty, _)) =
                struct_info.fields.iter().find(|(n, _, _)| n == &f.name)
            {
                let projected = (!param_subs.is_empty() && projects(f))
                    .then(|| {
                        let empty_cn = HashMap::new();
                        let solved: HashMap<String, SubstValue> = param_subs
                            .iter()
                            .map(|(k, v)| {
                                let v = match v.as_type() {
                                    Some(t) => SubstValue::Type(resolve_type_vars(
                                        t,
                                        &self.env.substitutions,
                                        &id_to_name,
                                        &self.env.const_substitutions,
                                        &empty_cn,
                                    )),
                                    None => v.clone(),
                                };
                                (k.clone(), v)
                            })
                            .collect();
                        self.resolve_assoc_projections(&substitute_type_params(
                            expected_ty,
                            &solved,
                        ))
                    })
                    .filter(super::types::type_is_fully_concrete);
                // Push the param-substituted field slot into the value's
                // `check_expr` when it is CONCRETE — i.e. a seeded expected arg
                // (`value: T` slot resolves to `Vec[i64]`, so `Vec.new()` infers
                // its element) — otherwise the raw declared type. A slot that is
                // still a bare metavar / type param (the unseeded solve-from-args
                // path) must NOT be pushed: `check_expr` against an unresolved
                // `?T` reports a spurious mismatch rather than binding, so keep
                // the historical `check_expr` against the raw declared type there
                // (the param binds via the post-check unify below).
                let raw = expected_ty.clone();
                let push_ty = if let Some(t) = &projected {
                    t.clone()
                } else if param_subs.is_empty() {
                    raw.clone()
                } else {
                    let sub = substitute_type_params(&raw, &param_subs);
                    let resolved = resolve_type_var_top(&sub, &self.env.substitutions);
                    if matches!(resolved, Type::TypeVar(_) | Type::TypeParam(_)) {
                        raw.clone()
                    } else if !seeded
                        && !matches!(raw, Type::TypeParam(_))
                        && super::types::contains_type_param(&raw)
                        && Self::is_unannotated_struct_literal(&f.value)
                    {
                        // B-2026-10-05-96 — a nested generic struct
                        // literal (`W { inner: Bx { v: 5, n: 0 }, .. }`) is
                        // SEEDED from its expected args, so the raw slot below
                        // would hand it this struct's own `T` as a concrete
                        // arg: it typed as `Bx[T]`, the unify bound `?T0` to
                        // that out-of-scope `T`, and the binding failed with
                        // "cannot infer type parameter". The metavar slot
                        // (`Bx[?T0]`) seeds it with `?T0` instead, which its
                        // own field check binds. A BARE `T` slot keeps the raw
                        // path below: a bare metavar pushed into `check_expr`
                        // reports a mismatch instead of binding.
                        sub
                    } else if !seeded && super::types::contains_type_param(&raw) {
                        // B-2026-07-18-50 — UNSEEDED generic solve: a field whose
                        // declared type WRAPS the struct's type param in a
                        // container (`items: Vec[T]`, `v: Option[T]`) substitutes
                        // to a metavar-laden slot (`Vec[?T0]`). The top-level
                        // check above only catches a BARE param at the root
                        // (`value: T` -> `?T0`); a param nested one level down
                        // still resolves to `Vec` at the top, so the metavar slot
                        // was pushed — and `check_expr` reports a spurious
                        // `expected Vec<?T0>, found Vec<String>` mismatch instead
                        // of binding. Push the RAW declared type (`Vec[T]`): its
                        // bare `TypeParam` is checked permissively (the wildcard)
                        // and the value's concrete synthesized type is recorded,
                        // which the post-check `unify_types` below then binds into
                        // the param. This extends the direct-param fallback to a
                        // container-wrapped param. The SEEDED path (concrete
                        // expected args, B-2026-07-18-17) keeps pushing its
                        // concrete slot so `Vec.new()` element inference still
                        // fires.
                        raw.clone()
                    } else {
                        resolved
                    }
                };
                // `check_expr` returns the (compatible) EXPECTED type — for a
                // generic field that is the bare `TypeParam`, not the value's
                // concrete type — so read the value's recorded synthesized type
                // back for the param-binding unify.
                self.check_expr(&f.value, &push_ty);
                // A local or a place written into a `ref` field is lent
                // (`Parser { source: s, .. }`, design.md § Views;
                // B-2026-11-22-49).
                self.note_parts_lent_into_ref_slots(&f.value, &push_ty, true);
                // B-2026-09-03-20 — a struct-literal FIELD is a value
                // position: `Box2 { r: w.r }` moves `r` out of an own-`Drop`
                // `W` exactly as `let x = w.r;` does. Measured: two `R` bodies,
                // the second diverging run-vs-build.
                self.warn_partial_move_of_drop_struct(&f.value, &push_ty);
                // B-2026-09-06-31 — the borrowed-root twin: `W { r: w.r }`
                // copies too (measured two bodies).
                self.warn_borrow_projection_copy(&f.value, &push_ty);
                if !param_subs.is_empty() {
                    if let Some(mut actual) = self
                        .expr_types
                        .get(&crate::resolver::SpanKey::from_span(&f.value.span))
                        .cloned()
                    {
                        // B-2026-10-19-9 — a value with no element type of its
                        // own (`items: Vec.new()`) checked against the raw
                        // `Vec[T]` hands back this struct's `T`, which is not in
                        // scope here. Binding the param to it typed the literal
                        // `Bag[T]` for good, so a call's expected `Bag[String]`
                        // could not reach the `Vec`. The value takes the param's
                        // variable instead, which the context then solves.
                        if !seeded && self.mentions_foreign_param(&actual) {
                            let foreign: HashMap<String, SubstValue> = param_subs
                                .iter()
                                .filter(|(p, _)| {
                                    self.mentions_foreign_param(&Type::TypeParam((*p).clone()))
                                })
                                .map(|(p, v)| (p.clone(), v.clone()))
                                .collect();
                            // B-2026-11-19-136 — only a value typed by the
                            // raw slot itself (`Vec.new()` against `Vec[T]`
                            // hands back `Vec[T]`) holds this struct's `T`.
                            // Any other shape names a parameter of the value's
                            // own type that shares the name: a bare `None`'s
                            // `Option[T]` in a `next: Option[Ls[T]]` slot.
                            // Opening it to this struct's variable bound
                            // `Ls[?T]` against `?T`; it takes a fresh variable,
                            // which the slot then solves.
                            let own_slot = actual == *expected_ty;
                            let foreign: HashMap<String, SubstValue> = if own_slot {
                                foreign
                            } else {
                                foreign
                                    .keys()
                                    .map(|p| {
                                        (p.clone(), SubstValue::Type(self.env.fresh_type_var()))
                                    })
                                    .collect()
                            };
                            let opened = substitute_type_params(&actual, &foreign);
                            // FX1 — a parameter of the value's own type that
                            // only shares this struct's parameter's NAME (the
                            // `T` of a bare `None`'s `Option[T]`, in a `v: T`
                            // field of a `G[T]`) is not this struct's: opening
                            // it would bind `?T` to `Option[?T]`, a type that
                            // contains itself. The value keeps its own.
                            let field_slot = projected.clone().unwrap_or_else(|| {
                                substitute_type_params(expected_ty, &param_subs)
                            });
                            let cyclic =
                                match resolve_type_var_top(&field_slot, &self.env.substitutions) {
                                    Type::TypeVar(id) => super::inference::occurs_in(
                                        id,
                                        &opened,
                                        &self.env.substitutions,
                                    ),
                                    _ => false,
                                };
                            if opened != actual && !cyclic {
                                for v in foreign.values().filter(|_| own_slot) {
                                    if let Some(Type::TypeVar(id)) = v.as_type() {
                                        echoed.insert(*id);
                                    }
                                }
                                self.record_node_type(f.value.id, &opened);
                                // B-2026-11-17-133 — the value's own parts
                                // took the same out-of-scope `T` from the
                                // slot: `VecDeque.new()` inside
                                // `values: Mutex.new(VecDeque.new())` typed
                                // `VecDeque[T]`, and its call frame said so.
                                // They take the variable too, or typed HIR
                                // meets a `T` it cannot lower.
                                self.reopen_foreign_params_under(&f.value, &foreign);
                                actual = opened;
                            }
                        }
                        // B-2026-11-18-50 — a borrowed `Copy` value read into a
                        // field is copied out, as it is for a non-generic field
                        // (`P { a: x }` with `x: ref i64`): `Pair { a: x }` binds
                        // `T = i64`, not `ref i64`, so it is a `Pair[i64]`.
                        let slot = projected
                            .clone()
                            .unwrap_or_else(|| substitute_type_params(expected_ty, &param_subs));
                        actual = self.copied_out_of_ref(actual, &slot);
                        // B-2026-11-19-135 — an empty `[]` synthesizes
                        // `Vec[Error]`: it names no element type of its own.
                        // In a field whose type mentions the struct's
                        // parameter (`xs: Vec[T]`, `kids: Vec[Tr[T]]`) it
                        // takes the slot's, which the other fields solve.
                        if Self::is_empty_list_literal(&f.value)
                            && matches!(&actual, Type::Named { name, args }
                                if name == "Vec" && matches!(args.as_slice(), [Type::Error]))
                            && matches!(&slot, Type::Named { name, .. } if name == "Vec")
                        {
                            actual = slot.clone();
                            self.record_node_type(f.value.id, &actual);
                            self.expr_types.insert(
                                crate::resolver::SpanKey::from_span(&f.value.span),
                                actual.clone(),
                            );
                        }
                        // A strong handle stored into a `weak` field
                        // downgrades (design.md § Storing into a `weak`
                        // field), so it solves the slot as the weak handle it
                        // becomes: `Bx { v: 2, back: a }` over `mut back:
                        // weak Bx[T]` (B-2026-11-19-136).
                        let downgraded;
                        let actual_for_slot = match (
                            resolve_type_var_top(&slot, &self.env.substitutions),
                            &actual,
                        ) {
                            (Type::Weak(_), Type::Named { name, .. }) if name != "Option" => {
                                downgraded = Type::Weak(Box::new(actual.clone()));
                                &downgraded
                            }
                            _ => &actual,
                        };
                        let unified = unify_types(
                            &slot,
                            actual_for_slot,
                            &mut self.env.substitutions,
                            &mut self.env.const_substitutions,
                        );
                        // B-2026-07-18-51 — a field value that CONFLICTS with the
                        // type param already bound by an earlier field
                        // (`Two[T] { a: 1, b: "s" }` — `a` pins `T = i64`, then
                        // `b` is a `String`) fails to unify. The solver
                        // historically DISCARDED this result and kept the greedy
                        // first binding, silently accepting the ill-typed literal
                        // (a `String` stored in an `i64`-typed `T` slot — a
                        // miscompile). Emit the mismatch instead. `unify_types`
                        // routes numeric-vs-numeric through `types_compatible`
                        // (`(Int, Int) => true`), so widening
                        // (`Two { a: 1i32, b: 2 }`) still unifies and does NOT
                        // error — only a genuine cross-kind conflict returns
                        // false. Both sides are deep-resolved and the check is
                        // skipped when either is still `Error` / `Never` /
                        // partially-unbound (already diagnosed, diverging, or not
                        // yet solvable) to avoid cascades and premature errors.
                        if !unified {
                            let empty_cn = HashMap::new();
                            let rslot = resolve_type_vars(
                                &slot,
                                &self.env.substitutions,
                                &id_to_name,
                                &self.env.const_substitutions,
                                &empty_cn,
                            );
                            let ract = resolve_type_vars(
                                actual_for_slot,
                                &self.env.substitutions,
                                &id_to_name,
                                &self.env.const_substitutions,
                                &empty_cn,
                            );
                            let benign = matches!(rslot, Type::Error | Type::Never)
                                || matches!(ract, Type::Error | Type::Never)
                                || super::types::contains_type_param(&rslot)
                                || super::types::contains_type_param(&ract);
                            if !benign {
                                self.type_error(
                                    format!(
                                        "field '{}' has type '{}', but the type \
                                         parameter was already bound to '{}' by an \
                                         earlier field of '{}'",
                                        f.name,
                                        super::types::type_display(&ract),
                                        super::types::type_display(&rslot),
                                        struct_name,
                                    ),
                                    f.span,
                                    TypeErrorKind::TypeMismatch,
                                );
                            }
                        }
                    }
                }
            } else {
                self.infer_expr(&f.value);
            }
        }

        // Shared-struct literals lower to Type::Shared so the literal's
        // type matches an annotated `let s: S = S { ... }` shape and the
        // method-resolution deref step (sub-item 3a) sees a consistent
        // receiver type. Sub-item 2's `lower_path_type` intercept handles
        // the annotation side; this is its construction-site twin.
        //
        // `sync struct` literals lower to `Type::Shared` for the same reason:
        // both `shared` and `par` are reference-semantics handle types (no
        // exclusive ownership — passing clones the handle). The Rc-vs-Arc and
        // cross-task distinctions are made via `StructInfo.is_par` in later
        // phases (codegen, cross-task-safe), not at the bare-`Type` level — so
        // no `Type::Par` variant is needed. See design.md § Part 5b ("Passing
        // to functions"). The cross-task-safe pass keys off `Type::Shared` to
        // reject; Slice B teaches it to exempt `is_par` types.
        // A generic one stays `Named` with its arguments, as a generic
        // `shared enum` does, so its `T` fields lower (B-2026-10-19-58).
        if (struct_info.is_shared || struct_info.is_par) && struct_info.generic_params.is_empty() {
            Type::Shared(struct_name)
        } else if struct_info.generic_params.is_empty() {
            Type::Named {
                name: struct_name,
                args: Vec::new(),
            }
        } else {
            // Resolve each type param's metavar to the concrete type bound from
            // the field values. An unsolved param resolves back to its
            // originating `TypeParam(name)` — the prior bare-arg behavior for
            // that position, so a partially-inferable literal is no worse off.
            let empty_const_names = HashMap::new();
            let args: Vec<Type> = struct_info
                .generic_params
                .iter()
                .map(|p| match param_subs.get(p).and_then(SubstValue::as_type) {
                    Some(Type::TypeVar(id))
                        if echoed.contains(id)
                            && matches!(
                                resolve_type_var_top(&Type::TypeVar(*id), &self.env.substitutions),
                                Type::TypeVar(_)
                            ) =>
                    {
                        Type::TypeVar(*id)
                    }
                    Some(var) => resolve_type_vars(
                        var,
                        &self.env.substitutions,
                        &id_to_name,
                        &self.env.const_substitutions,
                        &empty_const_names,
                    ),
                    None => Type::TypeParam(p.clone()),
                })
                .collect();
            // design.md § Generics: a bounded struct's bounds hold at an
            // unannotated literal too, judged on the arguments its fields
            // fixed (B-2026-11-06-15). An annotation is judged where it is
            // written; a parameter no field fixed is not judged here.
            if expected_type_args.is_none() && self.table_keys_live {
                let judged: Vec<Type> = struct_info
                    .generic_params
                    .iter()
                    .zip(&args)
                    .map(|(p, a)| match param_subs.get(p) {
                        Some(_) => a.clone(),
                        None => Type::Error,
                    })
                    .collect();
                self.judge_adt_bounds(&struct_name, &judged, *span);
            }
            Type::Named {
                name: struct_name,
                args,
            }
        }
    }

    // ── Enum struct-variant literals ────────────────────────────
    //
    // `Enum.Variant { field: value, ... }` — qualified construction of an
    // enum's struct-shaped variant. The parser produces the same
    // `StructLiteral` node a struct literal does, with `path = [.., Enum,
    // Variant]`; the dispatcher routes here when the leading segment names a
    // known enum whose `Variant` is a `VariantTypeInfo::Struct`. Without this
    // path the node falls to `infer_struct_literal`, which looks up the last
    // segment (`Variant`) as a *struct* and rejects it as "not a struct".

    /// If `Enum.Variant` names a struct-shaped variant of a known enum,
    /// return its declared `(field, type)` list (cloned). `None` otherwise
    /// (unit/tuple variant, unknown enum, or a plain struct path).
    pub(super) fn enum_struct_variant_fields(
        &self,
        enum_name: &str,
        variant: &str,
    ) -> Option<Vec<(String, Type)>> {
        let info = self.env.enums.get(enum_name)?;
        let (_, vinfo) = info.variants.iter().find(|(n, _)| n == variant)?;
        match vinfo {
            super::types::VariantTypeInfo::Struct(fields) => Some(fields.clone()),
            _ => None,
        }
    }

    /// Resolve an *unqualified* struct-variant construction `Variant { ... }`
    /// to its `(enum_name, declared_fields)` via the resolver. The resolver
    /// already binds the bare `Variant` segment of a `StructLiteral` to its
    /// `EnumVariant` symbol (handling scoping, imports, and ambiguity); we read
    /// that resolution back here so the typechecker can route to
    /// `infer_enum_struct_variant_literal` instead of rejecting `Variant` as a
    /// missing struct. The resolution is keyed by the literal's own span (see
    /// `resolve_block.rs`'s `StructLiteral` arm, which records the head segment
    /// against `expr.span`). Returns `None` when the span resolves to anything
    /// but a struct-shaped enum variant (a plain struct path, a unit/tuple
    /// variant, or an unresolved name). The qualified form `Enum.Variant { ... }`
    /// is handled separately by the `path[len-2]` dispatch and never reaches here.
    pub(super) fn unqualified_enum_struct_variant(
        &self,
        literal_span: &Span,
        variant: &str,
    ) -> Option<(String, Vec<(String, Type)>)> {
        use crate::resolver::{SpanKey, SymbolKind};
        let sym_id = self
            .resolve_result
            .resolutions
            .get(&SpanKey::from_span(literal_span))
            .copied()?;
        let sym = self.resolve_result.symbol_table.get_symbol(sym_id);
        let SymbolKind::EnumVariant { parent_enum, .. } = sym.kind else {
            return None;
        };
        let enum_name = self
            .resolve_result
            .symbol_table
            .get_symbol(parent_enum)
            .name
            .clone();
        let fields = self.enum_struct_variant_fields(&enum_name, variant)?;
        Some((enum_name, fields))
    }

    /// Type-check an `Enum.Variant { ... }` literal against the variant's
    /// declared struct fields and return the enum type. Mirrors
    /// `infer_struct_literal`'s missing/extra/field-type checks; like it,
    /// generic args are left empty (`Type::Named { args: [] }`) — context
    /// (`let e: Enum[T] = ...`) drives instantiation, not the literal.
    /// The type a value of type `actual` puts into a generic slot that its
    /// context has already fixed: a borrowed `Copy` value (`x: ref i64` from
    /// `for x in v.iter()`) is copied in, as it is into a field of a fixed
    /// type, so `let r: Reverse[i64] = Reverse { value: x }` checks
    /// (B-2026-11-18-50).
    pub(super) fn copied_out_of_ref(&self, actual: Type, slot: &Type) -> Type {
        // Only into a slot already fixed to a type that is not a borrow: an
        // open slot keeps the view (`Some(x)` alone is an `Option[ref i64]`,
        // library/core-types.md), as a bare literal does.
        let slot_now = resolve_type_var_top(slot, &self.env.substitutions);
        if matches!(
            slot_now,
            Type::TypeVar(_) | Type::TypeParam(_) | Type::Ref(_) | Type::MutRef(_)
        ) {
            return actual;
        }
        if let Type::Ref(inner) | Type::MutRef(inner) =
            resolve_type_var_top(&actual, &self.env.substitutions)
        {
            if self.is_copy_type_during_check(&inner) {
                return (*inner).clone();
            }
        }
        actual
    }

    pub(super) fn infer_enum_struct_variant_literal(
        &mut self,
        enum_name: &str,
        variant: &str,
        declared_fields: &[(String, Type)],
        fields: &[FieldInit],
        span: &Span,
        pinned: Option<&[Type]>,
    ) -> Type {
        // B-2026-11-04-80: a deprecated struct variant warns at construction,
        // keyed by its enum.
        self.check_deprecated_variant_use(enum_name, variant, span);
        let provided: HashSet<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        let mut claimed: HashMap<String, usize> = HashMap::new();
        for f in fields
            .iter()
            .filter(|f| !declared_fields.iter().any(|(n, _)| n == &f.name))
        {
            let cands: Vec<&str> = declared_fields
                .iter()
                .map(|(n, _)| n.as_str())
                .filter(|n| !provided.contains(n))
                .collect();
            if let Some(c) = crate::edit_distance::suggest_similar(&f.name, &cands) {
                *claimed.entry(c).or_default() += 1;
            }
        }
        for (fname, _) in declared_fields {
            if !provided.contains(fname.as_str()) {
                self.type_error(
                    format!("missing field '{fname}' in enum variant '{enum_name}.{variant}'"),
                    *span,
                    TypeErrorKind::MissingField,
                );
            }
        }
        // Solve the ENUM's generic args from the field values, exactly as
        // `infer_struct_literal_expected` does for a generic struct literal
        // (B-2026-07-03-23). Without this the literal typed as the bare head
        // (`MyErr`, never `MyErr[u8]`), so an annotated binding failed with
        // "expected 'MyErr[u8]', found 'MyErr'" and a pattern bound the
        // payload at the DECLARED param `D` rather than the instantiated type
        // — `value as i64` was refused with "cannot cast 'D' to 'i64'"
        // (B-2026-08-21-51). Each param becomes a fresh metavar that the
        // field check binds; a non-generic enum builds an empty `param_subs`
        // and behaves exactly as before.
        let generic_params: Vec<String> = self
            .env
            .enums
            .get(enum_name)
            .map(|e| e.generic_params.clone())
            .unwrap_or_default();
        let mut param_subs: HashMap<String, SubstValue> = HashMap::new();
        let mut id_to_name: HashMap<TypeVarId, String> = HashMap::new();
        // B-2026-09-14-4 — a PINNED argument binds its parameter outright
        // instead of getting a metavar to solve. Two things need it, and the
        // second is the reason the pin exists at all:
        //
        //  * a PHANTOM parameter appears in no field, so nothing can solve it —
        //    `let x = Sh[i64].S { n: 3 };` over `enum Sh[T] { S { n: i64 }, E }`
        //    reported "cannot infer type parameter 'T'" with the answer written
        //    right there in the source. Same reasoning the struct-literal form
        //    records at `infer_struct_literal_expected`'s call site.
        //  * a WRONG pin has to be REJECTED rather than discarded. Binding the
        //    parameter concretely makes the field check compare against the
        //    pinned type, so `Sh[String].S { v: 3 }` fails on `v` instead of
        //    silently typing as `Sh[i64]` and passing.
        //
        // Arity is already checked by `lower_variant_literal_generic_args`,
        // which declines (and reports) on a mismatch, so a `pinned` that
        // arrives here and does not line up is treated as absent rather than
        // bound positionally against the wrong parameters.
        let pinned = pinned.filter(|p| p.len() == generic_params.len());
        for (i, p) in generic_params.iter().enumerate() {
            if let Some(t) = pinned.and_then(|ps| ps.get(i)) {
                param_subs.insert(p.clone(), SubstValue::Type(t.clone()));
                continue;
            }
            let var = self.env.fresh_type_var();
            if let Type::TypeVar(id) = var {
                id_to_name.insert(id, p.clone());
                param_subs.insert(p.clone(), SubstValue::Type(var));
            }
        }

        for f in fields {
            if let Some((_, expected_ty)) = declared_fields.iter().find(|(n, _)| n == &f.name) {
                // Never push a slot that is still a bare metavar or a
                // param-bearing type at `check_expr`: it reports a spurious
                // mismatch instead of binding. Push the RAW declared type
                // there and let the post-check unify do the binding — the
                // same split the struct path documents at B-2026-07-18-50.
                let raw = expected_ty.clone();
                let push_ty = if param_subs.is_empty() {
                    raw.clone()
                } else {
                    let sub = substitute_type_params(&raw, &param_subs);
                    let resolved = resolve_type_var_top(&sub, &self.env.substitutions);
                    if matches!(resolved, Type::TypeVar(_) | Type::TypeParam(_))
                        || super::types::contains_type_param(&raw)
                    {
                        raw.clone()
                    } else {
                        resolved
                    }
                };
                self.check_expr(&f.value, &push_ty);
                // A local or a place written into a `ref` field is lent
                // (`Parser { source: s, .. }`, design.md § Views;
                // B-2026-11-22-49).
                self.note_parts_lent_into_ref_slots(&f.value, &push_ty, true);
                // B-2026-09-03-20 — a struct-literal FIELD is a value
                // position: `Box2 { r: w.r }` moves `r` out of an own-`Drop`
                // `W` exactly as `let x = w.r;` does. Measured: two `R` bodies,
                // the second diverging run-vs-build.
                self.warn_partial_move_of_drop_struct(&f.value, &push_ty);
                // B-2026-09-06-31 — the borrowed-root twin: `W { r: w.r }`
                // copies too (measured two bodies).
                self.warn_borrow_projection_copy(&f.value, &push_ty);
                if !param_subs.is_empty() {
                    if let Some(actual) = self
                        .expr_types
                        .get(&crate::resolver::SpanKey::from_span(&f.value.span))
                        .cloned()
                    {
                        // B-2026-11-18-50 — as the struct path: a borrowed
                        // `Copy` value is copied into the field.
                        let slot = substitute_type_params(expected_ty, &param_subs);
                        let actual = self.copied_out_of_ref(actual, &slot);
                        // A field that CONFLICTS with a param already bound by
                        // an earlier field must be reported, not silently
                        // dropped in favour of the greedy first binding — the
                        // struct path's B-2026-07-18-51.
                        if !unify_types(
                            &slot,
                            &actual,
                            &mut self.env.substitutions,
                            &mut self.env.const_substitutions,
                        ) && !matches!(actual, Type::Error | Type::Never)
                        {
                            let empty_const_names = HashMap::new();
                            let rslot = resolve_type_vars(
                                &slot,
                                &self.env.substitutions,
                                &id_to_name,
                                &self.env.const_substitutions,
                                &empty_const_names,
                            );
                            if !matches!(rslot, Type::Error | Type::TypeVar(_)) {
                                self.type_error(
                                    format!(
                                        "field '{}' has type '{}', which conflicts with '{}' \
                                         already bound for '{enum_name}.{variant}'",
                                        f.name,
                                        super::types::type_display(&actual),
                                        super::types::type_display(&rslot),
                                    ),
                                    f.span,
                                    TypeErrorKind::TypeMismatch,
                                );
                            }
                        }
                    }
                }
            } else {
                let candidates: Vec<&str> = declared_fields
                    .iter()
                    .map(|(n, _)| n.as_str())
                    .filter(|n| !provided.contains(n))
                    .collect();
                let message = format!(
                    "unknown field '{}' in enum variant '{enum_name}.{variant}'",
                    f.name
                );
                match crate::edit_distance::suggest_similar(&f.name, &candidates) {
                    Some(c)
                        if claimed.get(&c).copied().unwrap_or(0) <= 1
                            && (if f.shorthand {
                                f.span.length == f.name.len()
                            } else {
                                let g = f.value.span.offset.saturating_sub(f.span.offset);
                                g == f.name.len() + 1 || g == f.name.len() + 2
                            }) =>
                    {
                        self.type_error_with_fix_it(
                            format!("{message}; did you mean '{c}'?"),
                            f.span,
                            TypeErrorKind::ExtraField,
                            super::FixIt {
                                span: Span {
                                    length: f.name.len(),
                                    ..f.span
                                },
                                replacement: if f.shorthand {
                                    format!("{c}: {}", f.name)
                                } else {
                                    c.to_string()
                                },
                            },
                        )
                    }
                    Some(c) => self.type_error(
                        format!("{message}; did you mean '{c}'?"),
                        f.span,
                        TypeErrorKind::ExtraField,
                    ),
                    None => self.type_error(message, f.span, TypeErrorKind::ExtraField),
                }
                self.infer_expr(&f.value);
            }
        }

        if generic_params.is_empty() {
            return Type::Named {
                name: enum_name.to_string(),
                args: Vec::new(),
            };
        }
        // An unsolved param resolves back to its own `TypeParam(name)`, which
        // is the prior bare-arg behaviour for that position — a partially
        // inferable literal is no worse off than before.
        let empty_const_names = HashMap::new();
        let args: Vec<Type> = generic_params
            .iter()
            .map(|p| match param_subs.get(p).and_then(SubstValue::as_type) {
                Some(var) => resolve_type_vars(
                    var,
                    &self.env.substitutions,
                    &id_to_name,
                    &self.env.const_substitutions,
                    &empty_const_names,
                ),
                None => Type::TypeParam(p.clone()),
            })
            .collect();
        Type::Named {
            name: enum_name.to_string(),
            args,
        }
    }

    /// The span of field `field`'s name in the declaration of the shared
    /// struct `type_name`, when this program declares it at top level.
    pub(super) fn shared_field_decl_name_span(&self, type_name: &str, field: &str) -> Option<Span> {
        self.program.items.iter().find_map(|item| match item {
            Item::StructDef(s) if s.name == type_name && s.is_shared => s
                .fields
                .iter()
                .find(|f| f.name == field && !f.is_mut)
                .map(|f| f.name_span),
            _ => None,
        })
    }
}
