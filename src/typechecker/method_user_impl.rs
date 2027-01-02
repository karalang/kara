//! User-`impl` method dispatch — the terminal arm of `infer_method_call`.
//!
//! Sixth slice of the `infer_method_call` decomposition
//! ([`docs/spikes/state-decomposition-codegen-methodcall.md`]). This is the
//! **tail** of the first-match-wins chain: everything the built-in surfaces
//! above did not claim lands here, where the receiver is resolved to an
//! `impl` table key, candidate `impl` blocks are collected, one is picked
//! (including trait-bound gating and specialization), and the call is typed
//! against the chosen signature — or a diagnostic is produced.
//!
//! Because it is the last link rather than a guard, it returns `Type`
//! directly instead of `Option<Type>`: reaching it *is* the decision. The
//! `no method 'X' on T` diagnostics — with their candidate listing,
//! near-miss detection and bound-gate explanations — all live here.
//!
//! Lives in a sibling `impl<'a> super::TypeChecker<'a>` block.

use crate::ast::*;
use crate::resolver::SpanKey;
use crate::token::Span;

use super::env::{FunctionSig, ImplInfo};
use super::inference::{resolve_type_var_top, substitute_type_params};
use super::types::{
    method_callee_type_name, type_display, types_compatible, IntSize, SubstValue, Type,
};
use super::{FixIt, TypeErrorKind};
use crate::typechecker::type_to_concrete_or_param_name;
use rustc_hash::FxHashMap;
use std::collections::HashMap;

/// `Slice[T]` methods an `Array[T, N]` receiver reaches through a slice
/// view (B-2026-10-15-60). Its own read arm already covers `len`, `get`,
/// `first`, `last`, `contains` and the iterator sources. The ones in
/// `SLICE_MUTATING_METHODS` take a mutable view: an array "has every
/// `Slice[T]` method" (docs/library/collections.md; B-2026-10-21-30).
pub(crate) const ARRAY_SLICE_METHODS: &[&str] = &[
    "to_vec",
    "try_into_array",
    "binary_search",
    "windows",
    "chunks",
    "split_at",
    "sort",
    "sort_by",
    "sort_by_key",
    "reverse",
    "swap",
    "fill",
    "split_at_mut",
];

impl<'a> super::TypeChecker<'a> {
    /// Dispatch a method call to a user `impl` block.
    ///
    /// The terminal arm of `infer_method_call`'s chain — called once, from
    /// the end, with the receiver already normalized to
    /// `receiver_for_lookup`. Returns the call's type, or `Type::Error`
    /// after emitting a diagnostic.
    /// Does any user `impl` on the `Array` head declare `method`?
    ///
    /// The single predicate behind B-2026-08-18-13's split: a fixed-array
    /// receiver whose method a user impl declares is normalized to a `Named`
    /// receiver and looked up in the impl table, and one whose method nothing
    /// declares keeps the dedicated Array REJECTION path — the one that renders
    /// "no method 'map' on type 'Array': iterator adaptors/terminals require an
    /// explicit `.iter()`". Both call sites read this, so the two halves cannot
    /// disagree about which receiver goes where.
    /// The library type whose source inherent `impl` declares `method`, for
    /// a receiver of one of [`crate::prelude::LIBRARY_SOURCE_TYPES`].
    pub(super) fn library_source_method_owner(
        &self,
        receiver: &Type,
        method: &str,
    ) -> Option<String> {
        let name = match receiver {
            Type::Named { name, .. } => name.as_str(),
            Type::Str => "String",
            Type::Slice { .. } => "Slice",
            _ => return None,
        };
        if !crate::prelude::LIBRARY_SOURCE_TYPES.contains(&name) {
            return None;
        }
        self.env
            .impls
            .iter()
            .any(|imp| {
                // A collection's `into_iter` is its `IntoIterator` impl's
                // (B-2026-10-20-32).
                imp.target_type == name
                    && (imp.trait_name.is_none()
                        || imp.trait_name.as_deref() == Some("IntoIterator"))
                    && imp.methods.contains_key(method)
            })
            .then(|| name.to_string())
    }

    /// The position reads the library's iterator sources step with
    /// (runtime/stdlib/source/collections.kara): `entry_at(i)` borrows the
    /// `i`th entry of a set or map in iteration order (a map's entry is its
    /// `(key, value)` pair), `char_at_byte(i)` reads the char starting at byte
    /// `i` of a `String` (`char_before_byte(i)` the one ending there), and `len_utf8()` is a char's width in bytes. They
    /// are natives of the MIR backends, typed on the library pipeline only.
    pub(super) fn library_cursor_method(
        &mut self,
        receiver: &Type,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Option<Type> {
        let (owner, params, ret) = match (receiver, method) {
            (Type::Named { name, args: targs }, "entry_at") => {
                let entry = match (
                    name.as_str(),
                    crate::typechecker::types::element_args(name, targs),
                ) {
                    ("Set" | "SortedSet" | "VecDeque", [t]) => t.clone(),
                    ("Map" | "SortedMap", [k, v]) => Type::Tuple(vec![k.clone(), v.clone()]),
                    _ => return None,
                };
                (name.clone(), 1, Type::Ref(Box::new(entry)))
            }
            // `drain_entries()` moves every entry out of a set or map, in
            // iteration order, and leaves it empty: what the library's
            // `into_iter` takes the elements with (B-2026-10-13-14).
            (Type::Named { name, args: targs }, "drain_entries") => {
                let entry = match (
                    name.as_str(),
                    crate::typechecker::types::element_args(name, targs),
                ) {
                    ("Set" | "SortedSet", [t]) => t.clone(),
                    ("Map" | "SortedMap", [k, v]) => Type::Tuple(vec![k.clone(), v.clone()]),
                    _ => return None,
                };
                let vec = Type::Named {
                    name: "Vec".to_string(),
                    args: vec![entry],
                };
                (name.clone(), 0, vec)
            }
            // `take_entry_at(i)` moves the `i`th entry out of a set or map
            // (`pop_first` / `pop_last`), and `value_at_mut(i)` lends the
            // `i`th value of a map in place (`values_mut`), B-2026-11-05-41.
            (Type::Named { name, args: targs }, "take_entry_at" | "value_at_mut") => {
                let ret = match (
                    method,
                    name.as_str(),
                    crate::typechecker::types::element_args(name, targs),
                ) {
                    ("take_entry_at", "Set" | "SortedSet", [t]) => t.clone(),
                    ("take_entry_at", "Map" | "SortedMap", [k, v]) => {
                        Type::Tuple(vec![k.clone(), v.clone()])
                    }
                    ("value_at_mut", "Map" | "SortedMap", [_, v]) => {
                        Type::MutRef(Box::new(v.clone()))
                    }
                    _ => return None,
                };
                (name.clone(), 1, ret)
            }
            // `bound_at(k, past)`: the position of the first key `>= k`
            // (`> k` when `past`) of a sorted set or map, one tree descent;
            // the library's `range` bounds (B-2026-11-14-16).
            (Type::Named { name, args: targs }, "bound_at")
                if matches!(name.as_str(), "SortedSet" | "SortedMap") =>
            {
                let key = crate::typechecker::types::element_args(name, targs)
                    .first()
                    .cloned()?;
                if args.len() != 2 {
                    self.type_error(
                        format!("'{method}' takes 2 argument(s)"),
                        *span,
                        TypeErrorKind::WrongNumberOfArgs,
                    );
                }
                if let [k, past] = args {
                    // The key comes borrowed, as `contains` takes it.
                    self.check_expr(&k.value, &Type::Ref(Box::new(key)));
                    self.check_expr(&past.value, &Type::Bool);
                }
                self.record_method_callee(SpanKey::from_span(span), format!("{name}.{method}"));
                return Some(Type::Int(IntSize::I64));
            }
            (Type::Str, "char_at_byte" | "char_before_byte") => {
                ("String".to_string(), 1, Type::Char)
            }
            // A `Str` reads through the same natives (B-2026-10-13-26).
            (Type::Named { name, args: targs }, "char_at_byte" | "char_before_byte")
                if name == "StringSlice" && targs.is_empty() =>
            {
                ("String".to_string(), 1, Type::Char)
            }
            // `find_at_byte(needle, from)`: the first `needle` at or after
            // byte `from`, the step of the library's splitters.
            (Type::Str, "find_at_byte") => {
                return self.library_find_at_byte(args, span);
            }
            (Type::Named { name, args: targs }, "find_at_byte")
                if name == "StringSlice" && targs.is_empty() =>
            {
                return self.library_find_at_byte(args, span);
            }
            (Type::Char, "len_utf8") => ("char".to_string(), 0, Type::Int(IntSize::I64)),
            _ => return None,
        };
        if args.len() != params {
            self.type_error(
                format!("'{method}' takes {params} argument(s)"),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
        }
        for arg in args {
            self.check_expr(&arg.value, &Type::Int(IntSize::I64));
        }
        self.record_method_callee(SpanKey::from_span(span), format!("{owner}.{method}"));
        Some(ret)
    }

    /// `s.find_at_byte(needle, from) -> Option[i64]`, a native of the MIR
    /// backends typed on the library pipeline only.
    fn library_find_at_byte(&mut self, args: &[CallArg], span: &Span) -> Option<Type> {
        if args.len() != 2 {
            self.type_error(
                "'find_at_byte' takes 2 argument(s)".to_string(),
                *span,
                TypeErrorKind::WrongNumberOfArgs,
            );
        }
        let str_view = Type::Named {
            name: "StringSlice".to_string(),
            args: Vec::new(),
        };
        for (i, arg) in args.iter().enumerate() {
            let want = if i == 0 {
                str_view.clone()
            } else {
                Type::Int(IntSize::I64)
            };
            self.check_expr(&arg.value, &want);
        }
        self.record_method_callee(SpanKey::from_span(span), "String.find_at_byte".to_string());
        Some(Type::Named {
            name: "Option".to_string(),
            args: vec![Type::Int(IntSize::I64)],
        })
    }

    fn array_user_impl_declares(&self, method: &str) -> bool {
        self.env
            .impls
            .iter()
            .any(|imp| imp.target_type == "Array" && imp.methods.contains_key(method))
    }

    /// The receiver as the "write `{recv}.iter().{method}(...)`" hint shows
    /// it: the source text when it is short and on one line, so the fix can
    /// be copied as is (`s.bytes().iter()`), and a placeholder otherwise.
    pub(super) fn iter_hint_receiver(object: &Expr) -> String {
        if let ExprKind::Identifier(n) = &object.kind {
            return n.clone();
        }
        let text = crate::formatter::render_expr(object);
        if text.len() <= 40 && !text.contains('\n') {
            text
        } else {
            "xs".to_string()
        }
    }

    /// The `.iter()` the hint asks for, inserted after the receiver, so
    /// `karac fix` makes the edit the message names (B-2026-10-29-3).
    /// Offered on a receiver that ends where its span ends: a place, a call
    /// or a method call (whose end is its closing paren).
    /// The source offset just past a method call's receiver, for a receiver
    /// whose span is known to end there.
    pub(super) fn receiver_end(object: &Expr) -> Option<usize> {
        let end = match &object.kind {
            ExprKind::MethodCall {
                args_close_span, ..
            } => args_close_span.offset + args_close_span.length,
            ExprKind::Identifier(_)
            | ExprKind::SelfValue
            | ExprKind::FieldAccess { .. }
            | ExprKind::TupleIndex { .. }
            | ExprKind::Call { .. }
            | ExprKind::Index { .. }
            // A list literal, `["a", "b"].map(..)` (B-2026-11-19-35).
            | ExprKind::ArrayLiteral(_)
            | ExprKind::PrefixCollectionLiteral { .. } => object.span.offset + object.span.length,
            _ => return None,
        };
        (object.span.length > 0 && end > object.span.offset).then_some(end)
    }

    /// The fix for a `.flatten()` over collection items: the call, from its
    /// receiver's end to its `)`, becomes `.flat_map(|v| v.<walk>())`
    /// (B-2026-11-04-52).
    pub(super) fn flatten_fix(&self, call: &Span, spelling: &str) -> Option<FixIt> {
        self.flatten_calls
            .get(&SpanKey::from_span(call))
            .map(|span| FixIt {
                span: *span,
                replacement: spelling.to_string(),
            })
    }

    /// What to write in place of `.flatten()` over items of type `item`,
    /// which are not iterators. A collection is walked with `iter` when the
    /// items are references and `into_iter` when they are owned; an
    /// `Option` or `Result` has no iterator, so its values are kept with
    /// `filter_map`.
    pub(super) fn flatten_spelling(item: &Type) -> String {
        let (owned, by_ref) = match item {
            Type::Ref(t) | Type::MutRef(t) => (t.as_ref(), true),
            t => (t, false),
        };
        match (owned, by_ref) {
            (Type::Named { name, .. }, false) if name == "Option" => ".filter_map(|v| v)".into(),
            (Type::Named { name, .. }, true) if name == "Option" => {
                ".filter_map(|v| v.as_ref())".into()
            }
            (Type::Named { name, .. }, false) if name == "Result" => {
                ".filter_map(|v| v.ok())".into()
            }
            (Type::Named { name, .. }, true) if name == "Result" => {
                ".filter_map(|v| v.clone().ok())".into()
            }
            (_, true) => ".flat_map(|v| v.iter())".into(),
            (_, false) => ".flat_map(|v| v.into_iter())".into(),
        }
    }

    pub(super) fn iter_hint_fix(object: &Expr, hop: &str) -> Option<FixIt> {
        let end = Self::receiver_end(object)?;
        Some(FixIt {
            span: Span {
                offset: end,
                length: 0,
                line: object.span.line,
                column: object.span.column,
            },
            replacement: format!(".{hop}()"),
        })
    }

    /// The iterator a `Vec` receiver is walked with: `iter` for a place,
    /// `into_iter` for a call's result or a list literal.
    /// `pkt.split(p).iter().collect()` would lend from a temporary dropped
    /// at the end of the statement (E0516), where `into_iter` hands its
    /// items over (B-2026-11-11-46); Rust's array `map` takes the items by
    /// value too (B-2026-11-19-35).
    pub(super) fn iter_hop(object: &Expr) -> &'static str {
        if matches!(
            object.kind,
            ExprKind::MethodCall { .. }
                | ExprKind::Call { .. }
                | ExprKind::ArrayLiteral(_)
                | ExprKind::PrefixCollectionLiteral { .. }
        ) {
            "into_iter"
        } else {
            "iter"
        }
    }

    /// `type_error` carrying [`Self::iter_hint_fix`] when there is one.
    pub(super) fn iter_hint_error(&mut self, object: &Expr, message: String, span: Span) {
        self.iter_hint_error_by(object, message, span, "iter");
    }

    /// [`Self::iter_hint_error`] inserting `.{hop}()`.
    pub(super) fn iter_hint_error_by(
        &mut self,
        object: &Expr,
        message: String,
        span: Span,
        hop: &str,
    ) {
        match Self::iter_hint_fix(object, hop) {
            Some(fix) => {
                self.type_error_with_fix_it(message, span, TypeErrorKind::NoMethodFound, fix)
            }
            None => self.type_error(message, span, TypeErrorKind::NoMethodFound),
        }
    }

    /// A collection's count hop needs an arity check. Python's
    /// `sequence.count(value)` counts equal elements; Iterator.count()
    /// takes no arguments. A blind hop produces a still-invalid call,
    /// and duplicating an effectful value in a filter would change its
    /// evaluation count (B-2026-12-25-3).
    pub(super) fn sequence_iter_hint_error(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        mut message: String,
        span: Span,
        hop: &str,
    ) {
        let recv = Self::iter_hint_receiver(object);
        if method == "count" && !args.is_empty() {
            message.push_str(": an iterator's `count()` takes no arguments and counts every item");
            if matches!(args, [arg] if arg.label.is_none() && !arg.mut_marker) {
                message.push_str(&format!(
                    "; to count occurrences, bind the value once, then write \
                     `{recv}.{hop}().filter(|item| item == value).count()` \
                     (library/iterators.md)"
                ));
            }
            self.type_error(message, span, TypeErrorKind::NoMethodFound);
            return;
        }
        message.push_str(&format!(
            ": iterator adaptors/terminals require an explicit `.{hop}()` — write `{recv}.{hop}().{method}(...)`"
        ));
        self.iter_hint_error_by(object, message, span, hop);
    }

    /// The traits whose blanket impl over its own parameter declares
    /// `method` for `recv` ([`Self::blanket_impl_method`]).
    pub(super) fn blanket_impl_candidates(
        &self,
        recv: &Type,
        method: &str,
    ) -> Vec<(String, crate::ast::TraitMethod)> {
        if matches!(
            recv,
            Type::TypeParam(_) | Type::TypeVar(_) | Type::Error | Type::Never
        ) {
            return Vec::new();
        }
        // The program's own blanket impls: the library's (`impl[I: Iterator]
        // IntoIterator for I`) answer through their own surfaces, which
        // refuse `(1..).into_iter()` with a fix rather than accept it.
        let library = self.program.library_start.unwrap_or(usize::MAX);
        let blankets: Vec<(String, Vec<String>)> = self
            .env
            .impls
            .iter()
            .enumerate()
            .filter(|(i, imp)| {
                !self.baked_impls.contains(i)
                    && imp.target_span.is_some_and(|s| {
                        s.offset < library && crate::prelude::gated_module_at(s.offset).is_none()
                    })
            })
            .map(|(_, imp)| imp)
            .filter(|imp| imp.trait_args.is_empty())
            .filter_map(|imp| {
                let tr = imp.trait_name.as_ref()?;
                let p = imp
                    .generic_params
                    .as_ref()?
                    .params
                    .iter()
                    .find(|p| p.name == imp.target_type)?;
                let bounds = p
                    .bounds
                    .iter()
                    .filter_map(|b| b.path.last().cloned())
                    .collect::<Vec<_>>();
                Some((tr.clone(), bounds))
            })
            .collect();
        let mut found: Vec<(String, crate::ast::TraitMethod)> = Vec::new();
        for (tr, bounds) in blankets {
            if found.iter().any(|(t, _)| *t == tr) {
                continue;
            }
            if let Some((t, m)) = &self.env.ufcs_trait {
                if m == method && *t != tr {
                    continue;
                }
            }
            if bounds.contains(&tr) || !bounds.iter().all(|b| self.type_satisfies_bound(recv, b)) {
                continue;
            }
            let Some(m) = self.find_trait_method(&tr, method) else {
                continue;
            };
            if m.self_param.is_none() {
                continue;
            }
            found.push((tr, m.clone()));
        }
        found
    }

    /// A method of a blanket impl over the impl's own parameter
    /// (`impl[T: Display] Twice for T`) on a concrete receiver that meets
    /// the parameter's bounds (design.md § Coherence, B-2026-11-04-16). It is
    /// recorded as a call of the trait's method, as under a bound, and the
    /// MIR builder instances the blanket impl at the receiver. `None` when no
    /// such impl declares `method` for the receiver.
    pub(super) fn blanket_impl_method(
        &mut self,
        recv: &Type,
        method: &str,
        args: &[CallArg],
        span: &Span,
    ) -> Option<Type> {
        let mut found = self.blanket_impl_candidates(recv, method);
        match found.len() {
            0 => None,
            1 => {
                let (tr, m) = found.pop().unwrap();
                self.method_typeparam_trait_key
                    .insert(SpanKey::from_span(span), format!("{tr}.{method}"));
                let key = SpanKey::from_span(span);
                self.blanket_method_spans.insert(key);
                // A `Type.method` callee recorded before the lookup got here
                // would send the call to a function that does not exist.
                self.method_callee_types.remove(&key);
                if let Some((node, call_key)) = self.current_call_node {
                    if call_key == key {
                        self.node_method_callees.remove(&node);
                    }
                }
                Some(self.dispatch_trait_method_on(recv.clone(), &m, &[], None, None, args, span))
            }
            _ => {
                for arg in args {
                    self.infer_expr(&arg.value);
                }
                let traits = found
                    .iter()
                    .map(|(t, _)| format!("`{t}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                self.type_error(
                    format!(
                        "ambiguous method '{method}' on type '{}': the blanket impls of {traits} \
                         each apply. Use UFCS `Trait.{method}(receiver, ...)` to disambiguate.",
                        type_display(recv)
                    ),
                    *span,
                    TypeErrorKind::AmbiguousAssocFn,
                );
                Some(Type::Error)
            }
        }
    }

    pub(super) fn dispatch_user_impl_method(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        span: &Span,
        receiver_for_lookup: &Type,
    ) -> Type {
        // B-2026-08-18-13 — a fixed-size `Array[T, N]` receiver whose method a
        // user impl actually declares is looked up like a `Named` receiver,
        // under the head name `env_add_impl` registers it by ("Array") and its
        // ELEMENT as the single arg (the size is not part of the key; see that
        // arm for why).
        //
        // Normalized here, rather than by widening the `Str | Slice` arm below,
        // to keep the Array REJECTION path exactly where it was. That path — the
        // `_` arm's Array branch — is what renders "no method 'map' on type
        // 'Array': iterator adaptors/terminals require an explicit `.iter()`",
        // and routing every Array receiver through the impl table would land an
        // absent method in the table's own not-found tail instead, which does
        // not know about `.iter()` and (for a non-user-defined, non-prelude name
        // like "Array") falls silent. Measured: with the wider arm,
        // `a.map(...)` and a plain typo both went from a clear rejection to
        // "All checks passed". So only a receiver with a MATCHING user impl is
        // normalized, and everything else keeps the diagnostic it had.
        // The receiver's length, which an impl's `const N` written there
        // binds to (B-2026-11-26-68).
        let array_len = match receiver_for_lookup {
            Type::Array { size, .. } => Some(super::types::const_arg_type(size.clone())),
            _ => None,
        };
        let array_user_impl_receiver: Option<Type> = match receiver_for_lookup {
            Type::Array { element, .. } if self.array_user_impl_declares(method) => {
                Some(Type::Named {
                    name: "Array".to_string(),
                    args: vec![(**element).clone()],
                })
            }
            _ => None,
        };
        if array_user_impl_receiver.is_some() {
            // Name the resolved head for the BACKENDS. The interpreter cannot
            // work it out: a fixed `Array[T, N]` and a `Vec[T]` are both
            // `Value::Array` at runtime and `value_type_name` reports "Vec" for
            // either, so the key it builds is `Vec.<method>` while the env holds
            // `Array.<method>` — the call died with "not found on type 'Vec'
            // (no interpreter dispatch arm)" on a program `karac check` and
            // `karac build` both accepted. That run-vs-build split is the exact
            // failure that got the `Slice` version of this row reverted twice
            // (B-2026-08-13-7), so it is not a detail to leave for later.
            //
            // `method_impl_dispatch` is the right table rather than
            // `method_callee_types`, and the difference is not cosmetic: it is
            // keyed by (span, METHOD), so the chained-call span aliasing cannot
            // clobber it. Measured on the first attempt through the other
            // table — `a.head_or(-1).to_string()` shares one span, and the
            // OUTER call had overwritten the entry with "i64.to_string", so the
            // recovery correctly declined its own stale recording and the
            // interpreter still failed.
            //
            // Codegen reads the same table through `impl_dispatch_segment_at`,
            // whose fallback is the bare head name — which for an Array
            // receiver is already "Array". So this is inert there, and the
            // compiled backends behave exactly as they did.
            self.method_impl_dispatch.insert(
                (SpanKey::from_span(span), method.to_string()),
                "Array".to_string(),
            );
        }
        let receiver_for_lookup: &Type = array_user_impl_receiver
            .as_ref()
            .unwrap_or(receiver_for_lookup);
        // `Trait.m(x)` names the trait: on a type with no impl of it of its
        // own, its blanket impl's `m`, even where the type has an inherent
        // `m` too (B-2026-11-04-16).
        if let Some((t, m)) = self.env.ufcs_trait.clone() {
            let own_impl =
                super::types::impl_table_key(receiver_for_lookup).is_none_or(|(name, _)| {
                    self.env.impls.iter().any(|i| {
                        i.trait_name.as_deref() == Some(t.as_str()) && i.target_type == name
                    })
                });
            if m == method && !own_impl {
                if let Some(ty) = self.blanket_impl_method(receiver_for_lookup, method, args, span)
                {
                    return ty;
                }
            }
        }

        // `self` of a generic `impl[R] G[R]` is typed by the bare name `G`;
        // its method calls take the impl's own arguments, so a callee's `R`
        // is the caller's (`self.read(..)` in `impl[R] BufReader[R]`,
        // B-2026-11-11-62).
        let normalized_receiver;
        let receiver_for_lookup = if matches!(self.current_impl_target, Some(Type::Named { .. })) {
            normalized_receiver = self.impl_self_with_args(receiver_for_lookup.clone());
            &normalized_receiver
        } else {
            receiver_for_lookup
        };
        // `Iterator.cycle` restarts from a copy of the iterator (`where Self:
        // Clone`, B-2026-11-17-80, -97). A library adaptor that is not `Clone`
        // holds a closure: name it and the two rewrites. A program's own
        // iterator gets the derive. Either way the call stops here, so the
        // adaptors chained after it do not each report the same bound.
        if method == "cycle" {
            if let Type::Named { name, .. } = receiver_for_lookup {
                if self.library_iter_item_type(receiver_for_lookup).is_some()
                    && !self.type_satisfies_bound(receiver_for_lookup, "Clone")
                {
                    let library = !self.program_declares_type(name);
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                    let message = if library && holds_library_closure(receiver_for_lookup) {
                        format!(
                            "no method 'cycle' on type '{name}': `cycle` starts each \
                             round from a copy of the iterator, and this one holds a \
                             closure (`map`, `filter`, ..), which is not `Clone`. Cycle \
                             the source and adapt after it (`v.iter().cycle().map(..)`), \
                             or collect the items into a `Vec` and cycle over its `iter()` \
                             (library/iterators.md § `cycle`)"
                        )
                    } else if library {
                        // An owning iterator (`into_iter()`) or a view the
                        // library does not make `Clone` (B-2026-11-20-89):
                        // no closure to blame.
                        format!(
                            "no method 'cycle' on type '{name}': `cycle` starts each \
                             round from a copy of the iterator (`where Self: Clone`), and \
                             `{name}` is not `Clone`: an owning iterator (`into_iter()`) is \
                             not, nor is a view library/iterators.md § `cycle` does not \
                             list. Cycle a view over a `Vec`, `Array`, `Slice` or \
                             `VecDeque` (`v.iter().cycle()`) and clone what you keep, or \
                             collect the items into a `Vec` and cycle over its `iter()`"
                        )
                    } else {
                        format!(
                            "no method 'cycle' on type '{name}': `cycle` starts each \
                             round from a copy of the iterator (`where Self: Clone`), and \
                             `{name}` is not `Clone`; add `#[derive(Clone)]` to its \
                             declaration (library/iterators.md § `cycle`)"
                        )
                    };
                    self.type_error(message, *span, TypeErrorKind::NoMethodFound);
                    return Type::Error;
                }
            }
        }
        let (type_name, type_args) = match receiver_for_lookup {
            Type::Unit => {
                // A unit-returning call (e.g. `v.sort()`) is not the
                // collection it modified. Diagnose the outer method here
                // rather than returning silent poison which reaches MIR as
                // an internal E0516 (B-2026-12-25-7).
                for arg in args {
                    self.infer_expr(&arg.value);
                }
                self.type_error(
                    format!("no method '{method}' on type '()': unit carries no data"),
                    *span,
                    TypeErrorKind::NoMethodFound,
                );
                return Type::Error;
            }
            Type::Named { name, args } => (name.clone(), args.clone()),
            // B-2026-08-12-32 — a `String` receiver reaching here has already
            // been declined by the builtin surface (the early return above
            // routes every name in `STRING_BUILTIN_METHODS`), so the only way
            // to arrive is a method that surface does not have. Keyed through
            // `impl_table_key` so this cannot drift from what `env_add_impl`
            // registers.
            //
            // `Slice` joins it in B-2026-08-13-7 and on the same terms: its
            // gate near the top of this function declines only names the
            // builtin surface does not answer, so a slice receiver reaching
            // here has a user impl waiting for it. `Array`/`Vector` are still
            // OUT — they have no such gate, so widening to them intercepts
            // every absent-method call ahead of the branch below that renders
            // the "iterator adaptors require an explicit `.iter()`" hint,
            // turning a helpful rejection into a silent `Type::Error`
            // (`test_absent_fixed_array_methods_rejected_with_iter_hint`).
            //
            // Without this arm they fell to the `else` branch below, which
            // type-checks the arguments and returns `Type::Error` in SILENCE —
            // the historical fall-through that comment describes. That silence
            // is why the row's declaration-side symptom looked like a missing
            // feature rather than a hole: nothing complained anywhere.
            Type::Str | Type::Slice { .. } | Type::Tuple(_) | Type::Pointer { .. } => {
                match super::types::impl_table_key(receiver_for_lookup) {
                    Some(key) => key,
                    None => {
                        for arg in args {
                            self.infer_expr(&arg.value);
                        }
                        return Type::Error;
                    }
                }
            }
            // A refinement receiver that survived the base-deref above
            // (i.e. it declares this method itself) resolves under its
            // nominal name. Non-generic at v1, so no type args.
            Type::Refinement { name, .. } => (name.clone(), Vec::new()),
            Type::TypeParam(name) if name == "Self" => {
                // Self-receiver dispatch (slice 3.5 of the method-resolution
                // CR — `phase-4-interpreter.md` item 8). `self.method()`
                // inside a trait default body resolves through the enclosing
                // trait's own methods + supertrait closure. Outside trait
                // bodies (`enclosing_trait == None`) the dispatcher returns
                // `Type::Error` to preserve the pre-existing silent
                // fallthrough — impl-method bodies bind `Self` via
                // `current_self_type`, a different mechanism.
                let type_receiver = matches!(object.kind, ExprKind::SelfType);
                return self.dispatch_self_receiver_method(method, args, span, type_receiver);
            }
            Type::TypeParam(name) => {
                // Receiver-form generic call-site dispatch (slice 2 of the
                // method-resolution CR — see `phase-4-interpreter.md` item 8).
                // The complement to type-prefixed `T.method()` dispatch via
                // `try_dispatch_typeparam_assoc_fn` (`infer_call`): for
                // `t.method(args)` where `t: T` and `T: SomeTrait` declares
                // `method`, look up T's bounds in `enclosing_bounds`, find
                // the trait declaring `method`, and lower the trait method's
                // signature with `Self → Type::TypeParam(T)` substitution.
                // Multiple matching bounds → AmbiguousAssocFn (UFCS hint);
                // zero matches → NoMethodFound; exactly one → dispatch.
                //
                // `Self` is handled in the arm above (slice 3.5) — it
                // routes to `dispatch_self_receiver_method` which consults
                // the enclosing trait being defined, not just bounds.
                return self.dispatch_typeparam_receiver_method(name, method, args, span);
            }
            // B-2026-10-19-8 — a value of a projection a where clause bounds
            // (`x: I.Item` under `where I.Item: Clone`) takes that bound's
            // methods, as a type parameter takes its own. It fell to the
            // silent `Type::Error` below, so `x.clone()` checked as anything.
            Type::AssocProjection {
                param,
                assoc,
                args: pargs,
                receiver_args,
                ..
            } if pargs.is_empty()
                && receiver_args.is_empty()
                && self
                    .enclosing_proj_bounds
                    .contains_key(&(param.clone(), assoc.clone())) =>
            {
                let bounds = self.enclosing_proj_bounds[&(param.clone(), assoc.clone())].clone();
                let name = format!("{param}.{assoc}");
                let self_ty = receiver_for_lookup.clone();
                return self
                    .dispatch_bounded_receiver_method(&name, self_ty, bounds, method, args, span);
            }
            Type::Existential { .. } => {
                // `impl Trait` slice 6 — TAIT and return-position
                // existentials dispatch through the declared trait
                // surface. Find the trait's own method by name; if
                // missing, emit `E_TAIT_NOT_IMPLEMENTED_YET` (slice 6)
                // when the existential is TAIT-sourced (the witness's
                // own non-trait method might exist but resolving it
                // requires the witness-inference pipeline that lands
                // in P1), or the generic no-method-on-trait diagnostic
                // for return-position existentials. Method calls that
                // hit the trait surface succeed exactly as if the
                // receiver were a `Type::TypeParam` with the trait as
                // its only bound — slice 3's `enclosing_bounds` story
                // already covers the lookup machinery.
                let receiver_existential = receiver_for_lookup.clone();
                return self.dispatch_existential_receiver_method(
                    &receiver_existential,
                    method,
                    args,
                    span,
                );
            }
            _ => {
                // A SCALAR PRIMITIVE receiver (`i64`, `u32`, `f64`, `char`,
                // `bool`) with a USER trait/inherent impl method (`impl Dbl for
                // u8 { fn dbl(self) -> Self { ... } }`) dispatches through the
                // same impl-table path a `Named` receiver uses: register it as
                // `(prim, [])` and fall through to the resolution below. The
                // builtin comparison ops have dedicated backend arms and their
                // baked stdlib impls (`Ord`/`Eq`/… on primitives) carry a
                // `(self, other)`-shaped signature that the impl-table dispatch
                // mis-counts (`a.cmp(b)` → "expects 2 args, found 1"); keep them
                // on the historical poison-with-diagnostic path. So route ONLY a
                // NON-builtin method that has a real impl candidate; everything
                // else falls through to the poison branch. B-2026-07-03-5.
                //
                // `cast` was on this list until B-2026-08-11-4 and did not
                // belong: it names no dispatchable method anywhere. Kāra spells
                // conversion with the `as` OPERATOR (design.md § Numeric
                // Semantics defines every legal pair; the fallible int→char form
                // is the static `char.try_from`), and grepping `src/` and
                // `runtime/src/` found the string `"cast"` in this list and in no
                // dispatch arm, trait, test, example or `.kara` source. So the
                // entry exempted a method that does not exist, which cost two
                // things: `v.cast()` was check-green then run-red on EVERY
                // primitive alike, and a user `impl i64 { fn cast(self) -> f64 }`
                // was unreachable, because the exemption short-circuits ahead of
                // the impl lookup. Removing it needs no replacement — the normal
                // path already does the right thing in both directions.
                //
                // `char` and `bool` joined the numeric primitives here in
                // B-2026-08-11-2. They had been left on the silent fall-through
                // below, which made them the ONLY receivers in the language that
                // accepted any method name at all: `c.completely_bogus()`
                // typechecked, and because the poison `Type::Error` is
                // universally assignable it also unified with whatever the use
                // site asked for (`let n: i64 = …`, `let s: String = …`, `let v:
                // Vec[i64] = …` all passed off the same call). The program then
                // died at run time — under `--interp` with "no interpreter
                // dispatch arm", and under `build` with a message telling the
                // author they had found a CODEGEN BUG and should go add a
                // dispatcher arm. A typo on a `char` method is user error; it
                // must not read as a compiler defect. Their surface is closed
                // and small (the early intercepts above: `clone`/`to_string` on
                // both, plus `is_*`/`to_ascii_*case`/`to_digit` on `char`), so
                // an unknown name here is a genuine typo — exactly the numeric
                // receivers' argument. Routing real impls through the table is a
                // second win: a `impl char { fn shout(self) -> String }` call
                // used to poison to `Type::Error` too, so `let n: i64 =
                // c.shout()` passed; now its return type is checked.
                // B-2026-08-31-15 — the name-keyed exemption that used to sit
                // here (`PRIMITIVE_VALUE_METHODS = ["cmp", "eq", "ne", "lt",
                // "le", "gt", "ge"]`) is GONE. It shielded those seven names on
                // a non-float scalar receiver from the impl-table dispatch
                // below, and what it did was route them into the branch that
                // type-checks the ARGUMENTS and returns `Type::Error`. That
                // poison is universally assignable, so `let s: String =
                // n.cmp(m)` type-checked and printed `Less` into a String slot,
                // and `let v: Vec[i64] = n.cmp(m)` type-checked too — the same
                // silent-poison class this function's comments above record
                // closing for `char`/`bool` (B-2026-08-11-2) and for the float
                // receivers (B-2026-08-11-9). It survived those because it
                // predates them and read as an arity workaround rather than as
                // a resolution bypass.
                //
                // It was kept once, deliberately, on a trade that MEASUREMENT
                // later refuted. The reasoning was: routing the six
                // operator-named methods through the impl table makes them
                // type-check and then fail `karac build` with "no handler for
                // method 'eq'", and turning a silently-poisoned call into a
                // check-green build-red one is the worse trade. The premise was
                // false — that divergence was ALREADY the state of `main`,
                // exemption or not. Measured across the receiver classes that
                // accept them, `eq`/`ne`/`lt`/`le`/`gt`/`ge` were check-green,
                // interp-working and build-failing in 36 cells. `String` is the
                // independent proof: it is not in the exempted receiver gate at
                // all, typed correctly as `bool` through this very table, and
                // still failed to build — with a different message ("Vec/String
                // method 'eq' is not yet supported in codegen"), which is what
                // shows the gap was codegen's and never the exemption's. The
                // value-receiver arms landed in `compile_method_call` alongside
                // this change, so all 36 now build and agree with the
                // interpreter, and dropping the exemption costs nothing.
                //
                // What the impl table now gives these seven: `cmp` types as
                // `Ordering` and the six as `bool`, so `let s: String =
                // n.cmp(m)` fails exactly as it already did on a String
                // receiver. The `(self, other)` arity mis-count that was the
                // exemption's ORIGINAL justification is gone too —
                // B-2026-08-31-13 made the value-receiver arity structural by
                // dropping a leading `self` param in this function's pick
                // branch below, which is also why `partial_cmp` never needed to
                // be on the list.
                //
                // FLOATS ARE STILL CARVED OUT, and the carve-out needs NO
                // PREDICATE — which is the part worth reading before touching
                // this. `env_build.rs`'s
                // `eq_ord_targets` registers `Eq`/`Ord` for the integers,
                // `bool`, `char`, `String` and the F32/F64 wrapper types, and
                // DELIBERATELY skips `f32`/`f64` — "IEEE NaN breaks Eq/Ord",
                // which matches Rust (`f64: PartialOrd` but not `Ord`). A bare
                // float has no baked candidate, so `find_methods_with_args`
                // comes back empty and the existing error branch says `no
                // method 'cmp' on type 'f64'` — the right answer, and the one
                // B-2026-08-11-9 closed. So the correct amount of float-specific
                // code here is NONE, and writing any is how it breaks: the first
                // attempt at this change kept a float arm of the old predicate,
                // which INVERTED its meaning (the flag means "skip the table AND
                // skip the error, return poison" — floats had been outside it,
                // which is what produced the error) and re-poisoned all seven
                // float cells in one line. Measured on the probe, not reasoned
                // about, which is the only reason it was caught.
                // `partial_cmp` is the spelling that serves them, and it
                // resolves through the table on every receiver including
                // floats. The `==` / `<` / `>` OPERATORS on floats are a
                // separate lowering and are untouched.
                if matches!(
                    receiver_for_lookup,
                    Type::Int(_) | Type::UInt(_) | Type::Float(_) | Type::Bool | Type::Char
                ) {
                    if let Some(prim) = method_callee_type_name(receiver_for_lookup) {
                        if !self
                            .env
                            .find_methods_with_args(&prim, &[], method)
                            .is_empty()
                        {
                            // Route to impl-table dispatch (arg inference /
                            // label validation / Self resolution happen there).
                            (prim, Vec::new())
                        } else if let Some(t) =
                            self.blanket_impl_method(receiver_for_lookup, method, args, span)
                        {
                            return t;
                        } else {
                            // For non-impl methods, just type-check args and
                            // return Error. Close the silent-poison hole for
                            // numeric receivers: their method surface is closed
                            // (registered builtin ops + a small value-receiver
                            // special set), so an unknown method here is a
                            // genuine typo, not a partially-implicit prelude
                            // surface. Without the error it returned
                            // `Type::Error` (poison, universally assignable, so
                            // `let s: String = x.bogus()` typechecked clean) and
                            // then exploded in the backend. `abs`/`clone`/
                            // `to_string` are handled in the early intercept
                            // above and never reach here.
                            let arg_types: Vec<Type> =
                                args.iter().map(|arg| self.infer_expr(&arg.value)).collect();
                            // `c.min(d)` on a `char` or `bool`: the free
                            // `min(a, b)`, as on a tuple (kata 2697).
                            let same =
                                matches!(arg_types.as_slice(), [t] if t == receiver_for_lookup);
                            if self.ord_method_on_comparable(
                                object,
                                method,
                                args,
                                span,
                                receiver_for_lookup,
                                same,
                            ) {
                                return Type::Error;
                            }
                            {
                                let mut msg = format!("no method '{}' on type '{}'", method, prim);
                                let plain = msg.len();
                                // `char` has no numeric-value method — the route
                                // is the cast. This is the exact spelling the
                                // dogfood that filed B-2026-08-11-2 guessed
                                // (`c.to_i64()`), so name the replacement rather
                                // than leaving the author to search a surface
                                // that does not have one.
                                if matches!(receiver_for_lookup, Type::Char)
                                    && matches!(
                                        method,
                                        "to_i64"
                                            | "as_i64"
                                            | "to_int"
                                            | "to_u32"
                                            | "as_u32"
                                            | "code_point"
                                            | "ord"
                                    )
                                {
                                    msg.push_str(
                                        ": a `char`'s numeric value comes from the cast — \
                                         write `c as i64` (or `as u32`)",
                                    );
                                }
                                // `is_power_of_two` / `next_power_of_two` are
                                // unsigned-only (method_numeric.rs), so on a
                                // signed receiver the bare "no method" read as
                                // if the method did not exist at all. Name the
                                // unsigned sibling, and the sign test the cast
                                // needs: `i32.MIN as u32` is 2^31, a power of
                                // two (B-2026-10-05-25).
                                if let Type::Int(size) = receiver_for_lookup {
                                    if matches!(method, "is_power_of_two" | "next_power_of_two") {
                                        let unsigned = match size {
                                            IntSize::I8 => "u8",
                                            IntSize::I16 => "u16",
                                            IntSize::I32 => "u32",
                                            IntSize::I64 => "u64",
                                            IntSize::I128 => "u128",
                                            IntSize::Isize => "usize",
                                        };
                                        msg.push_str(&format!(
                                            ": `{method}` is defined on unsigned integers \
                                             only; cast to `{unsigned}` (`n as {unsigned}`), \
                                             after ruling out negative values, since a \
                                             negative `{prim}` reinterprets as a large \
                                             `{unsigned}`"
                                        ));
                                    }
                                }
                                // The `is_digit` hint that sat here (B-2026-08-11-2)
                                // is gone because the method is no longer missing
                                // (B-2026-08-12-25). A bare `c.is_digit()` now lands
                                // on the radix arm's arity error, which carries the
                                // same two routes.
                                // B-2026-10-19-3: otherwise the nearest method
                                // of the number's type, or Kāra's name for a
                                // Rust spelling (`powf` is `pow`).
                                if msg.len() == plain {
                                    if let Some(s) = super::method_numeric::number_method_suggestion(
                                        method,
                                        receiver_for_lookup,
                                    ) {
                                        msg.push_str(&format!(", did you mean '{s}'?"));
                                    }
                                }
                                self.type_error(msg, *span, TypeErrorKind::NoMethodFound);
                            }
                            return Type::Error;
                        }
                    } else {
                        for arg in args {
                            self.infer_expr(&arg.value);
                        }
                        return Type::Error;
                    }
                } else if matches!(receiver_for_lookup, Type::Array { .. })
                    && !self.array_user_impl_declares(method)
                    && ARRAY_SLICE_METHODS.contains(&method)
                {
                    // design.md § Method resolution: an `Array[T, N]`
                    // receiver also finds `Slice[T]`'s methods, after its
                    // own. The read-only ones type as on a `Slice[T]` view
                    // (`MAGIC.to_vec()`, B-2026-10-15-60).
                    let element = match &receiver_for_lookup {
                        Type::Array { element, .. } => (**element).clone(),
                        _ => unreachable!(),
                    };
                    let mutable = super::expr_method_call::SLICE_MUTATING_METHODS.contains(&method);
                    return self.infer_slice_method(&element, mutable, object, method, args, span);
                } else if matches!(receiver_for_lookup, Type::Array { .. })
                    && !self.array_user_impl_declares(method)
                {
                    // A fixed-size `Array[T, N]` receiver whose method was not
                    // resolved by the modelled read arm (`len`/`is_empty`/`get`/
                    // `first`/`last`/`contains`), the iterator-source arm
                    // (`iter`/`into_iter`), or `as_slice`/`as_ptr`: the method is
                    // genuinely absent on both backends (`to_vec`/`slice`/`rev`
                    // are interp 'method not found'; a direct iterator adaptor
                    // `a.map(...)` miscompiles). Reject rather than the silent
                    // `Type::Error` (B-2026-07-17-19), with the same actionable
                    // `.iter()` hint Vec uses when the name is an iterator-
                    // surface method (a fixed array is iterable).
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                    let mut msg = format!("no method '{}' on type 'Array'", method);
                    if Self::is_iterator_surface_method(method) {
                        self.sequence_iter_hint_error(object, method, args, msg, *span, "iter");
                    } else {
                        if let Some(twin) = rust_sequence_method_twin("Array", method) {
                            msg.push_str(": ");
                            msg.push_str(twin);
                        }
                        self.type_error(msg, *span, TypeErrorKind::NoMethodFound);
                    }
                    return Type::Error;
                } else {
                    // For other non-named types (chiefly a bare `Type::Str`
                    // receiver, left on the historical silent fall-through —
                    // String has a large partially-implicit method surface not
                    // modelled in the impl table), just type-check args and
                    // return Error. `char`/`bool` used to sit here too; they
                    // moved up to the scalar-primitive arm in B-2026-08-11-2.
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                    return Type::Error;
                }
            }
        };

        // Normalize a still-generic type argument to the ONE spelling the
        // impl-table machinery recognizes, before ANY of it runs
        // (B-2026-09-02-42).
        //
        // Both `impl_bounds_discharge` (which filters candidates) and
        // `first_unsatisfied_bound` (which explains why none survived) skip a
        // `Type::TypeParam` argument on purpose: inside a generic body the
        // bound cannot be discharged yet, so it defers to the instantiation
        // site. Neither recognizes the OTHER spelling of the same parameter,
        // and both then discharge it against the impl table, where a type
        // parameter has no entry and so fails every bound. `items.rs`'s
        // associated-fn arm documents that asymmetry in the same words.
        //
        // Both spellings genuinely reach here for one parameter: a SIGNATURE
        // position lowers `T` to `TypeParam("T")`, while a function-BODY
        // annotation (`let w: T = v;`) deliberately leaves
        // `Named { name: "T", args: [] }` — type params are excluded from
        // `current_body_dim_scope` on purpose, the Named-vs-TypeParam trap of
        // B-2026-07-13-5 leg B. So this cannot be fixed by lowering body
        // annotations differently, the way the associated-fn case was; the
        // consumer has to accept both, exactly as `same_type_param` taught the
        // arithmetic arms in fe82c7b.
        //
        // Scoped by `enclosing_bounds`, which `collect_param_bounds`
        // pre-populates with EVERY generic param name (bounded or not) and
        // documents as doubling as the names-in-scope set. That is what makes
        // this safe in the direction that matters: a `Named` naming a real
        // nominal type is never in that map, so a concrete receiver argument
        // still has its bounds checked here rather than silently deferred.
        let type_args: Vec<Type> = type_args
            .into_iter()
            .map(|a| match self.type_param_name(&a) {
                Some(name) => Type::TypeParam(name.clone()),
                None => a,
            })
            .collect();

        // Look up method on the receiver type with inherent-beats-trait
        // priority per design.md § Method Resolution Step 3, plus
        // conditional-impl filtering against the receiver's concrete
        // generic args (slice 1 of the method-resolution CR — see
        // `phase-4-interpreter.md`). All-candidates collection lets us
        // detect Step-4 ambiguity (slice 3): >1 surviving candidate at
        // the same priority tier (e.g. two trait impls when no inherent
        // matches) emits AmbiguousMethod and returns Type::Error.
        // Impls of one generic trait at different arguments (`impl
        // Extend[char] for String` beside `impl Extend[String] for String`):
        // the one whose argument is the call's first argument, or the item
        // it yields.
        let same_trait = {
            let c = self
                .env
                .find_methods_with_args(&type_name, &type_args, method);
            // B-2026-10-28-18 — an operator trait's impl written without
            // its argument (`impl Mul for f64`) takes `Rhs = Self`, so it
            // sits beside `impl Mul[Col] for f64` the same way.
            c.len() > 1
                && c.iter().all(|(imp, _)| {
                    imp.trait_name.is_some()
                        && imp.trait_name == c[0].0.trait_name
                        && imp.trait_args.len() <= 1
                })
                && c.iter().any(|(imp, _)| imp.trait_args.len() == 1)
        };
        let first_arg = match args.first() {
            Some(first) if same_trait => {
                let mark = (self.errors.len(), self.warnings.len());
                let at = self.infer_expr(&first.value);
                self.errors.truncate(mark.0);
                self.warnings.truncate(mark.1);
                let mut at = self.read_as_value(&at);
                let mut item = self.element_type_of(&at);
                // A type parameter's items are what its bound fixes:
                // `items: own I` under `I: IntoIterator[Item = char]` picks
                // `Extend[char]` (B-2026-12-03-43).
                if let Type::TypeParam(p) = Self::peel_borrow(&at) {
                    let te = self
                        .enclosing_assoc_eqs
                        .iter()
                        .find(|((param, assoc, _), _)| param == p && assoc == "Item")
                        .map(|(_, te)| te.clone());
                    if let Some(te) = te {
                        let scope: Vec<String> = self.enclosing_bounds.keys().cloned().collect();
                        item = self.lower_assoc_eq(&te, &scope);
                        // A bare parameter fits every impl's argument, so
                        // the item is what is matched.
                        at = item.clone();
                    }
                }
                Some((at, item))
            }
            _ => None,
        };
        let mut candidates = self
            .env
            .find_methods_with_args(&type_name, &type_args, method);
        if let Some((at, item)) = &first_arg {
            let receiver = Self::peel_borrow(receiver_for_lookup);
            let want = |imp: &ImplInfo| imp.trait_args.first().unwrap_or(receiver).clone();
            // An argument of exactly one impl's type picks it, before a
            // looser fit does: `col.mul(2.0)` beside `Mul[i64]` and
            // `Mul[Col]` is the `Mul[f64]` impl.
            let arg = Self::peel_borrow(at);
            let exact: Vec<_> = candidates
                .iter()
                .filter(|(imp, _)| Self::peel_borrow(&want(imp)) == arg)
                .cloned()
                .collect();
            let fits: Vec<_> = if exact.len() == 1 {
                exact
            } else {
                candidates
                    .iter()
                    .filter(|(imp, _)| {
                        let want = want(imp);
                        // The item read through a borrow, as a `.iter()`
                        // yields it: `s.extend(chars.iter())` is the
                        // `Extend[char]` impl (B-2026-11-10-20).
                        types_compatible(&want, at)
                            || (!matches!(item, Type::Error)
                                && (types_compatible(&want, item)
                                    || types_compatible(&want, Self::peel_borrow(item))))
                    })
                    .cloned()
                    .collect()
            };
            if fits.len() == 1 {
                candidates = fits;
            }
        }
        // In a trait's default body, `self` is `Self: Trait`, so `self.m()`
        // has the one candidate that trait gives, though the copy's `self` is
        // a concrete type that other traits' `m` also fit (B-2026-11-04-40),
        // and though the type has an inherent `m` of its own, which a direct
        // call would take: the body is written against the bound, as a
        // generic function's is, so `self.def1()` in a default `def2` is the
        // trait's `def1` and never `impl B { fn def1 }` (B-2026-11-15-130). The trait's
        // own impl first, then a supertrait's.
        if matches!(object.kind, ExprKind::SelfValue) {
            if let Some(t) = self.current_default_trait.clone() {
                let pool = if candidates.iter().all(|(imp, _)| imp.trait_name.is_none()) {
                    self.env
                        .find_trait_methods_with_args(&type_name, &type_args, method)
                } else {
                    candidates.clone()
                };
                let traits = std::iter::once(t.clone())
                    .chain(self.env.supertrait_closure_traits(&t))
                    .collect::<Vec<_>>();
                for tr in &traits {
                    let own: Vec<_> = pool
                        .iter()
                        .filter(|(imp, _)| imp.trait_name.as_deref() == Some(tr.as_str()))
                        .cloned()
                        .collect();
                    if own.len() == 1 {
                        candidates = own;
                        break;
                    }
                }
            }
        }
        let method_pick: Option<(ImplInfo, FunctionSig)> = if candidates.len() > 1 {
            // Render each candidate as `Trait.method(receiver)` (or
            // `Type.method(receiver)` for the rare inherent-vs-inherent
            // case). The signature display includes the receiver-then-args
            // tuple plus return type so the programmer can tell the
            // candidates apart at a glance.
            // A generic trait is named with its arguments, the one form
            // that picks between two instances of it (design.md §9 UFCS,
            // B-2026-11-08-77).
            let candidate_lines: Vec<String> = candidates
                .iter()
                .map(|(imp, sig)| {
                    let dispatcher = match &imp.trait_name {
                        Some(t) if !imp.trait_args.is_empty() => format!(
                            "{t}[{}]",
                            imp.trait_args
                                .iter()
                                .map(type_display)
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        Some(t) => t.clone(),
                        None => imp.target_type.clone(),
                    };
                    let params_display = std::iter::once(type_name.clone())
                        .chain(sig.params.iter().map(type_display))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(
                        "    `{}.{}({})` -> {}{}",
                        dispatcher,
                        method,
                        params_display,
                        type_display(&sig.return_type),
                        self.impl_method_effects_text(imp, method),
                    )
                })
                .collect();
            let receiver_display = if type_args.is_empty() {
                type_name.clone()
            } else {
                format!(
                    "{}[{}]",
                    type_name,
                    type_args
                        .iter()
                        .map(type_display)
                        .collect::<Vec<_>>()
                        .join(", "),
                )
            };
            self.type_error(
                format!(
                    "ambiguous method '{}' on receiver of type '{}': \
                     multiple candidates apply. Use UFCS to disambiguate:\n{}",
                    method,
                    receiver_display,
                    candidate_lines.join("\n"),
                ),
                *span,
                TypeErrorKind::AmbiguousMethod,
            );
            for arg in args {
                self.infer_expr(&arg.value);
            }
            return Type::Error;
        } else {
            candidates
                .into_iter()
                .next()
                .map(|(imp, sig)| (imp.clone_without_methods(), sig.clone()))
        };

        match method_pick {
            Some((imp, sig)) => {
                if imp.trait_name.is_none() {
                    self.check_cross_module_method_access(&type_name, method, span);
                }
                // B-2026-11-06-7: a receiver whose type argument a later use
                // will fix (`heap.push(x)` on `PriorityQueue.new()`) cannot
                // have the impl's bounds checked yet; they are checked once
                // the program has been (`report_unsolved_call_vars`).
                if type_args.iter().any(super::exprs::contains_type_var)
                    && imp.generic_params.is_some()
                {
                    self.deferred_receiver_bounds.push((
                        *span,
                        imp.clone_without_methods(),
                        type_args.clone(),
                        method.to_string(),
                    ));
                }
                // B-2026-08-13-8 — name the WINNER for the backends. This is
                // the one point in the compiler that knows which of several
                // same-head impls a call resolved to: `find_methods_with_args`
                // has just compared `target_args` vector-wise, so `imp` is the
                // right impl even when `Vec[i64]` and `Vec[String]` both define
                // `describe`. Neither runtime can redo that — codegen's
                // `inferred_receiver_type` yields a bare head name and the
                // interpreter's `value_type_name` reads a type-erased runtime
                // value — so both used to rebuild `Vec.describe` and get
                // whichever impl their own lookup order happened to surface
                // (LLVM's first, the env's last). Recording the resolved impl's
                // qualified segment here is what lets them agree with each
                // other AND with check.
                //
                // Nothing is recorded unless the impl is in a colliding group,
                // so this table is empty for almost every program.
                if let Some(target_span) = imp.target_span.as_ref() {
                    if let Some(qualified) = self
                        .impl_dispatch_names
                        .get(&SpanKey::from_span(target_span))
                    {
                        self.method_impl_dispatch.insert(
                            (SpanKey::from_span(span), method.to_string()),
                            qualified.clone(),
                        );
                    }
                }
                // B-2026-08-31-15 — the SECOND population of this table, for a
                // second resolution neither runtime can redo, and for exactly
                // the reason above. A user `impl i64 { fn lt(self, other: i64)
                // -> String }` now wins over the baked `Ord` for `a.lt(b)`
                // (removing `PRIMITIVE_VALUE_METHODS` is what made the impl
                // reachable at all), and both backends have to agree with that.
                //
                // Codegen can: its arm consults `user_impl_method_exists`,
                // which reads the same static receiver type the typechecker
                // did. The INTERPRETER cannot — `value_type_name` reads a
                // type-erased `Value::Int`, which says `i64` for a receiver
                // that is statically `u32`, so a bare env lookup applied the
                // `impl i64` method to a `u32` receiver. Measured: with that
                // lookup, `c.lt(d)` on `u32` answered `user` under `--interp`
                // and `false` compiled, where the typechecker types it `bool`
                // — the compiled side was right. Recording the winner here is
                // what lets the interpreter ask "did CHECK pick a user impl
                // for this call site?" instead of guessing from the value.
                //
                // Inert for codegen, like the Array insert above:
                // `impl_dispatch_segment_at`'s fallback is the bare head name,
                // which for an `i64` receiver is already `i64`.
                //
                // `target_span.is_some()` is the USER-vs-BAKED discriminator,
                // and it is load-bearing: `register_builtin_impl` puts the
                // baked `Ord`/`Eq` in this same table, reaching this same
                // `method_pick` branch with `target_type == "i64"`. Recording
                // those too made the interpreter's gate fire for EVERY
                // primitive comparison and stand the builtin aside with nothing
                // behind it — 40 of 41 cells went from agreeing to "method 'lt'
                // not found on type 'i64' (no interpreter dispatch arm)". A
                // synthesized impl has no source target to point at; a written
                // one does.
                if imp.target_span.is_some()
                    && matches!(method, "cmp" | "eq" | "ne" | "lt" | "le" | "gt" | "ge")
                    && crate::prelude::PRELUDE_PRIMITIVES.contains(&imp.target_type.as_str())
                {
                    self.method_impl_dispatch.insert(
                        (SpanKey::from_span(span), method.to_string()),
                        imp.target_type.clone(),
                    );
                }
                // B-2026-09-01-20 — instance-method DEFAULT ARGUMENT fill.
                //
                // This is the first phase that can do it. `default_args`'s
                // pre-resolve pass fills a free function's and an associated
                // function's calls, because their callee is named
                // syntactically; a method's is named through the RECEIVER, so
                // the impl cannot be picked until the receiver has a type. It
                // has one here, and `sig` is the resolved winner, so the key
                // below is exact rather than a guess by method name — which is
                // what makes this safe where a name-keyed fill in the earlier
                // pass would not be (a stdlib method of the same name could
                // claim a call on a type that does not have it, silently).
                //
                // The plan comes from the SAME `try_fill` the other two
                // spellings use, so labels, contiguity and the
                // no-name-destructuring rule cannot drift between them; it
                // self-gates on arity, so calling it unconditionally is safe.
                // The completed list is recorded for `lowering` to splice into
                // the AST — before effectcheck, ownership, the interpreter and
                // codegen — so every surface sees one ordinary full-arity call.
                //
                // BEFORE `validate_labels`, not after: a fill exists precisely
                // to let a label SKIP a defaulted parameter (`h.g(1, c: 9)`),
                // and validating the author's shorter list rejects that as
                // "label 'c' does not match parameter 'b' at position 2" —
                // measured. Every check from here on sees the completed list,
                // which is what the author would have written out in full.
                let default_filled: Option<Vec<CallArg>> = self
                    .method_defaults
                    .get(&format!("{type_name}.{method}"))
                    .and_then(|info| crate::default_args::try_fill(args, info));
                if let Some(list) = &default_filled {
                    let key = SpanKey::from_span(span);
                    if let Some((node, _)) = self
                        .current_call_node
                        .filter(|(node, k)| *k == key && !node.is_dummy())
                    {
                        self.node_default_fills.insert(node, list.clone());
                    }
                    self.method_default_fills
                        .insert((key, method.to_string()), list.clone());
                }
                // A method with named parameters whose call the fill
                // declined: say which label rule it broke.
                let named_diag = if default_filled.is_none() {
                    self.method_defaults
                        .get(&format!("{type_name}.{method}"))
                        .filter(|i| i.named_from < i.names.len())
                        .and_then(|i| {
                            crate::default_args::diagnose_named(args, i).map(|(msg, at)| {
                                (msg, at, crate::default_args::named_call_fix(args, i))
                            })
                        })
                } else {
                    None
                };
                let named_reported = named_diag.is_some();
                let args: &[CallArg] = default_filled.as_deref().unwrap_or(args);
                if let Some((msg, at, fix)) = named_diag {
                    let at = at.unwrap_or(*span);
                    if !fix.is_empty() {
                        self.error_fix_diffs.insert(SpanKey::from_span(&at), fix);
                    }
                    self.type_error(msg, at, TypeErrorKind::LabelMismatch);
                } else {
                    // Validate labels against method parameter names
                    self.validate_labels(args, &sig.param_names, span);
                }
                // Pre-bind the impl's generic params to the receiver's
                // concrete type args (mirroring the concrete-type UFCS path
                // above) BEFORE solving the call args. Without this, a method
                // whose only `T`-position is the return type or a
                // closure-return param — e.g. `OnceLock[T].get_or_init(init:
                // Fn() -> T) -> ref T` — leaves `T` unsolved (nothing in the
                // non-closure args pins it), so the receiver's concrete
                // `[i64]` never reaches the signature and inference fails with
                // "cannot infer type parameter 'T'". Binding here makes the
                // value-receiver path consistent with UFCS dispatch; for a
                // non-generic receiver (empty `type_args` / no impl generics)
                // `recv_subs` is empty and behavior is unchanged.
                //
                // The params are bound by matching the impl's TARGET against
                // the receiver, not by position: under `impl[T]
                // Option[Option[T]]` a receiver `Option[Option[i64]]` binds
                // `T` to `i64`, where zipping the impl's params with the
                // receiver's args bound it to `Option[i64]`. Positional zipping
                // remains only for an impl whose target args were not recorded.
                // A `Map` / `Set` receiver that names no hasher has the default
                // one, which a library impl written over any hasher
                // (`impl[K, V, H: BuildHasher] Map[K, V, H]`) binds its `H` to
                // (B-2026-11-21-3).
                let padded_args;
                let type_args: &[Type] = match super::types::hasher_slot(&type_name) {
                    Some(n) if type_args.len() == n => {
                        let mut padded = type_args.clone();
                        padded.push(super::types::default_hasher());
                        padded_args = padded;
                        &padded_args
                    }
                    // An array's length after its element, as its impl's
                    // written target carries it.
                    _ if type_name == "Array" && type_args.len() == 1 && array_len.is_some() => {
                        let mut with_len = type_args.clone();
                        with_len.extend(array_len.clone());
                        padded_args = with_len;
                        &padded_args
                    }
                    _ => &type_args,
                };
                let recv_subs: HashMap<String, SubstValue> = if imp.target_generic_args.is_empty() {
                    imp.generic_params
                        .as_ref()
                        .map(|gp| {
                            gp.params
                                .iter()
                                .zip(type_args.iter())
                                .map(|(p, t)| (p.name.clone(), SubstValue::Type(t.clone())))
                                .collect()
                        })
                        .unwrap_or_default()
                } else {
                    let mut bound = HashMap::new();
                    super::env::bind_impl_params(&imp.target_generic_args, type_args, &mut bound);
                    bound
                        .into_iter()
                        .map(|(p, t)| (p, SubstValue::Type(t)))
                        .collect()
                };
                // The method's own generic parameters shadow the impl's: a
                // trait's provided `filter[F]` called on `IterMap[I, F, U]` has
                // its own `F`, not the adaptor's.
                let recv_subs: HashMap<String, SubstValue> = recv_subs
                    .into_iter()
                    .filter(|(p, _)| !sig.generic_params.iter().any(|g| g == p))
                    .collect();
                self.record_node_impl_subs(span, &recv_subs);
                if let Some(target) = imp.target_span.as_ref() {
                    self.record_node_method_impl(span, target);
                }
                // B-2026-08-30-43 — hand the same binding to the interpreter.
                // It is computed here anyway; the tree-walk had no way to see
                // it, because an impl binds `T` from the RECEIVER's type args
                // and only free-function calls ever pushed a substitution
                // frame. Keyed by `(span, method)` like `method_impl_dispatch`
                // above, since `MethodCall.span == receiver.span` aliases a
                // chain. Entries that do not name a concrete type are dropped
                // rather than recorded as themselves: `resolve_type_param`
                // treats any hit as an answer, so recording `T -> "T"` would
                // shadow an OUTER frame that does know what `T` is, turning a
                // resolvable nested call into an unresolvable one.
                if !recv_subs.is_empty() {
                    let frame: FxHashMap<String, String> = recv_subs
                        .iter()
                        .filter_map(|(name, sv)| match sv {
                            SubstValue::Type(t) => type_to_concrete_or_param_name(t)
                                .filter(|resolved| resolved != name)
                                .map(|resolved| (name.clone(), resolved)),
                            _ => None,
                        })
                        .collect();
                    if !frame.is_empty() {
                        self.method_impl_type_subs
                            .insert((SpanKey::from_span(span), method.to_string()), frame);
                    }
                }
                // Resolve `Self` in the signature to the concrete receiver
                // type. `recv_subs` only binds the impl's own generic params
                // (e.g. `T`); a method declared `-> Self` (or taking
                // `other: Self`) otherwise leaves `Self` unresolved at the call
                // site, so `a.m()` would type as `Self` and downstream field
                // access / codegen field-offset recovery fails (reads 0). In a
                // concrete-receiver dispatch `Self` always names the receiver's
                // type. (Self-receiver dispatch returned earlier at the
                // `TypeParam("Self")` arm, so `receiver_for_lookup` is concrete
                // here.)
                // `Self.Item` in a trait default method's signature names
                // the receiver's own `Item`, as `Self` names the receiver.
                let mut self_subs: HashMap<String, SubstValue> = std::iter::once((
                    "Self".to_string(),
                    SubstValue::Type(receiver_for_lookup.clone()),
                ))
                .collect();
                // `Iterator`'s `sum`, `product`, `reduce` and `collect` read
                // their items as values: their `ItemV` is `T` when `Self.Item`
                // is a `ref T` of a `Copy` `T`, and `Self.Item` otherwise
                // (docs/library/iterators.md). `cloned` copies what a `ref`
                // item views. The parameter's name is unusual on purpose:
                // these substitutions are keyed by name, and an iterator
                // struct's own `V` (`SortedMapIter[K, V]`) must not take it.
                if self.library_methods_from_source
                    && matches!(method, "sum" | "product" | "reduce" | "collect" | "cloned")
                    && sig.generic_params.iter().any(|g| g == "ItemV")
                    && self.find_trait_method("Iterator", method).is_some()
                {
                    let item = Type::AssocProjection {
                        param: "Self".to_string(),
                        assoc: "Item".to_string(),
                        args: Vec::new(),
                        receiver_args: Vec::new(),
                        trait_name: None,
                    };
                    let item =
                        self.resolve_assoc_projections(&substitute_type_params(&item, &self_subs));
                    // An adaptor that keeps its source's items (`IterFilter`,
                    // `IterTake`) names them `I.Item`; under the enclosing
                    // `I: Iterator[Item = i64]` that is an `i64`
                    // (B-2026-10-24-16).
                    let item = self.resolve_enclosing_assoc_eqs(&item);
                    // `cloned`'s `ItemV` is the type a `ref` item views,
                    // whether or not it is `Copy`.
                    let value = match &item {
                        Type::Ref(t) | Type::MutRef(t)
                            if method == "cloned" || self.is_copy_type_during_check(t) =>
                        {
                            (**t).clone()
                        }
                        // A `ref` handle, alone or as a tuple's part, reads
                        // as the handle (§6.1, B-2026-10-26-3).
                        _ if method != "cloned" => self.read_as_value(&item),
                        _ => item,
                    };
                    if !matches!(value, Type::AssocProjection { .. }) {
                        let v: HashMap<String, SubstValue> =
                            std::iter::once(("ItemV".to_string(), SubstValue::Type(value.clone())))
                                .collect();
                        self.record_node_impl_subs(span, &v);
                        self_subs.insert("ItemV".to_string(), SubstValue::Type(value));
                    }
                }
                let params: Vec<Type> = sig
                    .params
                    .iter()
                    .map(|p| substitute_type_params(p, &recv_subs))
                    .map(|p| Self::resolve_self_in_type(p, receiver_for_lookup))
                    .map(|p| {
                        self.resolve_assoc_projections(&substitute_type_params(&p, &self_subs))
                    })
                    .collect();
                let return_type = Self::resolve_self_in_type(
                    substitute_type_params(&sig.return_type, &recv_subs),
                    receiver_for_lookup,
                );
                let return_type = self
                    .resolve_assoc_projections(&substitute_type_params(&return_type, &self_subs));
                // B-2026-08-31-13 — a BAKED builtin impl carries its receiver
                // IN `params`: `register_builtin_impl`'s comparison signatures
                // are `param_names: [self, other], params: [ty, ty]`. A USER
                // impl does not — its receiver rides `self_param` and never
                // reaches `FunctionSig::params` — which is why the comment
                // below could say "excluding self" and be right for every case
                // that had been exercised.
                //
                // So the value-receiver spelling of a baked two-arg method
                // counted 2 expected against 1 given: `x.partial_cmp(y)` was
                // rejected with "expects 2 argument(s), found 1" on every
                // concrete receiver. `cmp` escaped only because a name-keyed
                // exemption above routed it away from this dispatch entirely —
                // into a branch that returns `Type::Error`, so it was never
                // really checked either.
                //
                // Dropping the leading `self` here is structural rather than
                // name-keyed, so it covers every baked method with a `self`
                // param at once; the exemption list then no longer has to grow
                // a name each time one is added.
                let params: Vec<Type> = if sig.param_names.first().map(Option::as_deref)
                    == Some(Some("self"))
                    && params.len() == sig.param_names.len()
                    && !params.is_empty()
                {
                    params[1..].to_vec()
                } else {
                    params
                };
                // B-2026-10-18-39: `get_mut` takes the key's view, as the
                // other lookups do (docs/library/collections.md, "Lookup by
                // view").
                if let Some(ret) =
                    self.get_mut_by_key_view(&type_name, method, args, &recv_subs, &return_type)
                {
                    return ret;
                }
                // Check argument count (excluding self)
                if args.len() != params.len() {
                    // A defaulted method's expectation is a RANGE, phrased the
                    // way the free-function path phrases it — otherwise
                    // "expects 2, found 1" is actively misleading about a
                    // signature one of whose parameters is optional.
                    let optional = self
                        .method_defaults
                        .get(&format!("{type_name}.{method}"))
                        .map(|i| i.defaults.iter().filter(|d| d.is_some()).count())
                        .unwrap_or(0);
                    let expected = if optional > 0 && optional < params.len() {
                        format!("{} to {}", params.len() - optional, params.len())
                    } else {
                        params.len().to_string()
                    };
                    if !named_reported {
                        let message = format!(
                            "method '{}' expects {} argument(s), found {}",
                            method,
                            expected,
                            args.len()
                        );
                        let elem = match type_name.as_str() {
                            "SortedSet" => recv_subs.get("T"),
                            "SortedMap" => recv_subs.get("K"),
                            _ => None,
                        }
                        .and_then(|s| match s {
                            SubstValue::Type(t) => {
                                Some(resolve_type_var_top(t, &self.env.substitutions))
                            }
                            _ => None,
                        });
                        match self.range_arg_fix(
                            &type_name,
                            method,
                            args,
                            params.len(),
                            span,
                            elem.as_ref(),
                        ) {
                            Some((advice, Some(fix))) => self.type_error_with_fix_it(
                                format!("{message}: {advice}"),
                                *span,
                                TypeErrorKind::WrongNumberOfArgs,
                                fix,
                            ),
                            Some((advice, None)) => self.type_error(
                                format!("{message}: {advice}"),
                                *span,
                                TypeErrorKind::WrongNumberOfArgs,
                            ),
                            None => {
                                self.type_error(message, *span, TypeErrorKind::WrongNumberOfArgs)
                            }
                        }
                    }
                    for arg in args {
                        self.infer_expr(&arg.value);
                    }
                    // Without a well-formed argument list the method's own
                    // generic parameters cannot be solved. Do not expose a
                    // fabricated adaptor result to later method calls (e.g.
                    // three-way `zip` followed by `map`, B-2026-12-25-7).
                    // Retain recovery for a result fixed by the receiver.
                    let mut unresolved = Vec::new();
                    super::expr_method_call::collect_type_param_names(
                        &return_type,
                        &mut unresolved,
                    );
                    if unresolved
                        .iter()
                        .any(|name| sig.generic_params.contains(name))
                    {
                        return Type::Error;
                    }
                    return return_type;
                }
                // Reuse the round-10.1 closure-pushdown helper so any
                // remaining method-level generics solve from non-closure args
                // before checking closure args. `apply_call_site_marker` is
                // `false`: per design.md, the call-site `mut` marker rule
                // applies only to free-function calls, never to method calls.
                // B-2026-08-22-3 — hand the method's OWN where clause and
                // formal generic-param names to the substitution checker, so
                // the call-site bound discharge actually runs here.
                //
                // This path used to call the thin `check_call_args_with_substitution`
                // wrapper, which passes `None` for the where clause — so a
                // method discharged NOTHING: not the assoc-type-equality bound
                // this row is about, not a plain `T: Trait`, not a projection
                // bound, not a const predicate. The free-function path
                // (`expr_call.rs`) always passed its clause, so the same
                // program was checked on one spelling and unchecked on the
                // other. Found while fixing the assoc-eq discharge and fixed
                // with it, because the spec's motivating example for that
                // bound (`fn extend[I: Iterator[Item = T]]`) is a METHOD —
                // fixing only free functions would have left it unenforced
                // exactly where it is written.
                //
                // `apply_call_site_marker` stays `false`: per design.md the
                // call-site `mut` marker rule applies only to free-function
                // calls. `explicit_generic_args` stays `None` — this dispatch
                // has no turbofish surface to pass along.
                let mut receiver_subs = recv_subs.clone();
                receiver_subs.extend(self_subs);
                // The enclosing function's type parameters the receiver's
                // type names (`IterFilter[I, F]` inside `fn f[I: Iterator]`)
                // stay themselves (B-2026-10-21-60).
                let mut rigid = Vec::new();
                for v in receiver_subs.values() {
                    if let SubstValue::Type(t) = v {
                        super::expr_method_call::collect_type_param_names(t, &mut rigid);
                    }
                }
                rigid.retain(|n| !sig.generic_params.contains(n));
                self.call_rigid_params = rigid;
                let saved = self.call_bound_receiver_subs.replace(receiver_subs);
                self.call_borrowed_fn_params =
                    self.d5_borrowed_fn_params(&format!("{type_name}.{method}"));
                self.call_mut_fn_params = self.mut_fn_params(&format!("{type_name}.{method}"));
                let ret = self.check_call_args_with_substitution_full(
                    args,
                    &params,
                    &return_type,
                    span,
                    /* apply_call_site_marker = */ false,
                    None,
                    Some(&sig.generic_params),
                    sig.where_clause.as_ref(),
                    span,
                );
                self.call_bound_receiver_subs = saved;
                self.call_rigid_params.clear();
                ret
            }
            None => {
                if let Some(t) = self.blanket_impl_method(receiver_for_lookup, method, args, span) {
                    return t;
                }
                for arg in args {
                    self.infer_expr(&arg.value);
                }
                // Tightening: error only for user-defined types whose impls
                // are exhaustively known. Built-in prelude types (`Option`,
                // `Result`, `Vec`, `Regex`, etc. — see `prelude::PRELUDE_TYPES`)
                // have a partially-implicit method surface (`.unwrap()`,
                // `.is_ok()`, regex methods that route through Type::Named
                // dispatch above but may not match every name) so they keep
                // the historical silent fall-through.
                let is_user_defined = (self.env.structs.contains_key(&type_name)
                    || self.env.enums.contains_key(&type_name)
                    // Distinct types have an exhaustively-known method surface
                    // (inherent impls only — no base deref), so an unresolved
                    // method on one is a real `NoMethodFound`, not the
                    // historical silent prelude fall-through.
                    || self.env.distinct_bases.contains_key(&type_name))
                    && !crate::prelude::PRELUDE_TYPES.contains(&type_name.as_str());
                // These prelude types have method surfaces EXHAUSTIVELY
                // resolved before this fall-through, so a method that reaches
                // here is genuinely absent. For `Option`/`Result` the surface
                // is small and every valid method (`unwrap`, `map`, `is_some`,
                // `ok_or`, `map_err`, …) resolves via a dedicated arm above or
                // a baked stdlib impl. For `Vec`/`VecDeque` the native
                // surface (`push`/`pop`/`get`/`len`/`sort`/`sum`/`join`/…)
                // resolves in dedicated arms, and the iterator ADAPTOR/TERMINAL
                // surface (`map`/`filter`/`collect`/`fold`/…) resolves only
                // through an explicit `.iter()` (the `Iterator[T]` dispatch
                // above) — a direct `v.map(...)` runs on NO backend
                // (interpreter: "method not found"; AOT: link/miscompile), so
                // accepting it was a pure check/execution hole
                // (B-2026-07-17-12, extended to `Tensor`/`DataFrame`).
                // For `Tensor`/`DataFrame` the numerical surface
                // (`reshape`/`zip_with`/`matmul`/`map`/`sum`/…) resolves in
                // `infer_tensor_*` / the dataframe arms; an absent name that
                // slips past them ran on no backend just the same. (The
                // fixed-size `Array[T, N]` type is a STRUCTURAL `Type::Array`,
                // not `Type::Named{"Array"}`, so it never reaches this
                // Named-keyed arm — its own unknown-method hole is a separate
                // follow-up.) The common
                // way to reach here is either that iter-less adaptor call or a
                // wrong-container call — invoking an inner-type method on an
                // un-unwrapped optional (`opt.len()`, `res.push(x)`,
                // `grid.get(i).len()` where `get` returns `Option[Vec[_]]`).
                // The silent fall-through poisoned those to `Type::Error`
                // (universally assignable), so they typechecked clean and then
                // detonated at runtime — an interpreter `unreachable!` (“the
                // typechecker accepted .len() on a type without one”) or a
                // codegen “no handler for method”. Reject them here like a
                // user-defined type, the same silent-poison tightening applied
                // to numeric receivers (B-2026-07-03-5) and user types.
                const EXHAUSTIVE_PRELUDE: &[&str] =
                    &["Option", "Result", "Vec", "VecDeque", "Tensor", "DataFrame"];
                let is_exhaustive_prelude = EXHAUSTIVE_PRELUDE.contains(&type_name.as_str());
                // B-2026-07-31-1 — a BAKED stdlib handle type (`File`,
                // `TcpStream`, `Mutex`, `Regex`, `Pool`, `Interner`,
                // `Semaphore`, `Arena`, `BufReader`/`BufWriter`, …) has its
                // ENTIRE method surface declared as real `impl` blocks in
                // `runtime/stdlib/*.kara`, spliced in by `register_baked_stdlib`.
                // Those impls resolve through the `Some(...)` dispatch above, so
                // reaching this `None` arm means the method genuinely is not on
                // the type — yet the blanket `PRELUDE_TYPES` exclusion in
                // `is_user_defined` let every such name fall through silently,
                // so `f.totally_bogus_method_xyz()` on a `File` typechecked
                // clean while the same call on `String`/`Vec`/`Map` was
                // correctly rejected (11 of 11 resolvable baked handle types
                // affected). `is_baked_stdlib_nominal_type` restores the check
                // by scanning the baked programs for a struct/enum/distinct of
                // this name — the `defining_stdlib_origin` flag can't be used,
                // as `STDLIB_PROGRAMS` items carry it `false` at parse time (a
                // baked `File` reads the same `false` a user struct does). The
                // compiler-native prelude collections
                // (`Vec`/`VecDeque`/`Option`/`Result`/`Tensor`/`DataFrame`) are
                // declared in the baked sources too but are already covered by
                // `is_exhaustive_prelude`; `Map`/`Set`/`SortedMap`/… reject via
                // their own dedicated arms above and never reach here — so any
                // method that DOES reach this arm on a baked type is genuinely
                // absent (a dedicated arm, if one existed for it, would have
                // matched first).
                let is_baked_stdlib_type = crate::prelude::is_baked_stdlib_nominal_type(&type_name);
                // Args-specialization tightening: even on prelude types, fire
                // NoMethodFound when the method exists on a *different*
                // args-specialization of this type-name (e.g.,
                // `Option[i32].is_lt()` when only `impl Option[Ordering]`
                // declares `is_lt`). Preserves the silent fall-through when
                // the method is genuinely absent (`Vec[i32].some_typo()`
                // stays silent) while surfacing the args-mismatch case that
                // would otherwise silently reach the interpreter and produce
                // a wrong answer through unrelated dispatch.
                let method_on_other_specialization =
                    self.env.impls.iter().any(|imp| {
                        imp.target_type == type_name && imp.methods.contains_key(method)
                    });
                // A comptime-derived type (e.g. `#[derive(Message)]`) gains
                // methods only after typecheck, so its method set is open here —
                // suppress the not-found diagnostic for such types.
                // Before the generic "no method" message: the method may
                // genuinely EXIST on a matching impl that was FILTERED OUT of
                // `find_methods_with_args` because the receiver's element type
                // fails one of the impl's bounds (`impl[T: Ord] Trait for
                // Column[T]` invoked on `Column[f64]` — f64 is deliberately not
                // `Ord`). "no method 'span'" hides that; surface the failing
                // bound instead (reusing the float-`Ord`/`Eq`/`Hash` → wrapper
                // hint). This is the clarity B-2026-07-04-15 lacked — the
                // rejection there was CORRECT-BY-DESIGN, but read as a
                // container/monomorphization bug because the message named the
                // wrong problem.
                let bound_gate = self.env.impls.iter().find_map(|imp| {
                    if imp.target_type != type_name
                        || !imp.methods.contains_key(method)
                        || !super::types::impl_args_match(&imp.target_args, &type_args)
                    {
                        return None;
                    }
                    self.env
                        .first_unsatisfied_bound(imp, &type_args)
                        .map(|(pn, b, cty)| (imp.trait_name.clone(), pn, b, cty))
                });
                if let Some((trait_of_impl, param_name, bound, concrete)) = bound_gate {
                    // An ERROR-typed argument means the type parameter was never
                    // INFERRED, not that some concrete type fails the bound
                    // (B-2026-08-25-26). `W.from([])` on `impl[T: Ord] W[T]`
                    // leaves `T = Type::Error`, and rendering the bound message
                    // for it produced three wrong things at once: it blamed the
                    // bound rather than the inference failure, printed `<error>`
                    // as though it were a type name, and then listed every type
                    // implementing `Ord` — none of which is the fix. The fix is
                    // an annotation on the literal.
                    //
                    // The sibling discharge path in `exprs.rs` already skips
                    // `Type::Error` for exactly this reason ("already-error —
                    // upstream diagnostics handle. Avoid noise."); this gate was
                    // simply never given the same guard. It cannot skip outright,
                    // though: when the un-inferrable literal is the BARE `[]`
                    // form nothing upstream reports it, so skipping would accept
                    // the program in silence. So: stay silent when the root cause
                    // is already on the record (the `Vec[]` prefix form, which
                    // reports at the literal's own span), and otherwise say what
                    // is actually wrong.
                    if matches!(concrete, Type::Error) {
                        if !self.reported_uninferrable_empty_literal {
                            // Anchor the caret on the empty literal that caused
                            // this, when the receiver is a binding whose origin
                            // was recorded exactly (B-2026-08-25-31). Pre-fix
                            // the caret always landed on the USE, which sits an
                            // unbounded number of lines from the edit the
                            // message asks for — and the sibling `Vec[]` form
                            // already reports at its own literal, so pointing
                            // there makes the two halves of one rule agree.
                            //
                            // Falls back to the call span whenever provenance
                            // is not exact, which keeps a wrong caret off the
                            // screen: a confidently mis-placed underline reads
                            // worse than a correct but distant one.
                            let origin = match &object.kind {
                                ExprKind::Identifier(name) => {
                                    self.uninferrable_binding_origins.get(name).copied()
                                }
                                _ => None,
                            };
                            let msg = format!(
                                "method '{}' is not callable on this `{}`: the type \
                                 argument for `{}` could not be inferred — annotate the \
                                 value it came from, e.g. `let v: Vec[i64] = [];`",
                                method, type_name, param_name
                            );
                            self.type_error(
                                msg,
                                origin.unwrap_or(*span),
                                TypeErrorKind::TypeMismatch,
                            );
                        }
                        return Type::Error;
                    }
                    let bound_trait = bound.path.last().cloned().unwrap_or_default();
                    // The adapter call that took the collection already said
                    // to write `.into_iter()` (B-2026-10-20-33).
                    if type_name == "IterFlatten"
                        && bound_trait == "Iterator"
                        && self.flatten_hinted
                    {
                        return Type::Error;
                    }
                    if bound_trait == "Iterator"
                        && self.into_iter_hinted
                        && self.iteration_method(&concrete).is_some()
                    {
                        return Type::Error;
                    }
                    let detail = self.render_unsatisfied_bound_message(
                        &param_name,
                        &bound_trait,
                        &concrete,
                        &bound,
                    );
                    let via = trait_of_impl
                        .map(|t| format!(" (via `impl {} for {}`)", t, type_name))
                        .unwrap_or_default();
                    let mut msg = format!(
                        "method '{}' is not callable on this `{}`{}: {}",
                        method, type_name, via, detail
                    );
                    // `flatten()` over items that are collections, not
                    // iterators (`mat.iter().flatten()` on a `Vec[Vec[T]]`):
                    // say what to write, as the spec's own example does.
                    let mut flatten_fix = None;
                    if type_name == "IterFlatten" && bound_trait == "Iterator" {
                        let spelling = Self::flatten_spelling(&concrete);
                        flatten_fix = self.flatten_fix(span, &spelling);
                        msg = format!(
                            "`flatten` needs items that are themselves iterators \
                             (docs/library/iterators.md: `where Self.Item: Iterator`), \
                             and `{}` is not one: write `{spelling}` in place of \
                             `.flatten()`",
                            type_display(&concrete)
                        );
                    }
                    // A local type missing `Clone` is fixed by deriving it.
                    let derive = (bound_trait == "Clone")
                        .then(|| {
                            let owned = match &concrete {
                                Type::Ref(t) | Type::MutRef(t) => (**t).clone(),
                                t => t.clone(),
                            };
                            self.copy_derive_fix(&owned)
                        })
                        .flatten()
                        .filter(|f| f.adds_clone())
                        .or(flatten_fix);
                    match derive {
                        Some(fix) => self.type_error_with_fix_it(
                            msg,
                            *span,
                            TypeErrorKind::NoMethodFound,
                            fix,
                        ),
                        None => self.type_error(msg, *span, TypeErrorKind::NoMethodFound),
                    }
                    return Type::Error;
                }
                if (is_user_defined
                    || is_exhaustive_prelude
                    || method_on_other_specialization
                    || is_baked_stdlib_type)
                    && !self.type_has_comptime_derive(&type_name)
                {
                    // A `Vec` method on a name bound to a library iterator
                    // (`let parts = s.split(","); parts.len()`): collect it
                    // where it is bound (B-2026-10-12-7).
                    if VEC_ONLY_METHODS.contains(&method) {
                        if let Some(name) = self.iter_let_of(object, receiver_for_lookup) {
                            let msg = format!("no method '{method}' on type '{type_name}'");
                            if self.report_iter_let_use(
                                &name,
                                None,
                                msg,
                                *span,
                                TypeErrorKind::NoMethodFound,
                            ) {
                                for arg in args {
                                    self.infer_expr(&arg.value);
                                }
                                return Type::Error;
                            }
                        }
                    }
                    // `len()` on an iterator that is not a bound name
                    // (`s.split(",").len()`): `count()` walks it.
                    if method == "len"
                        && args.is_empty()
                        && self.library_iter_item_type(receiver_for_lookup).is_some()
                    {
                        let to = span.offset + span.length;
                        let from = no_arg_call_start(object, method, to);
                        if to > from {
                            self.type_error_with_fix_it(
                                format!(
                                    "no method 'len' on type '{type_name}', an iterator: \
                                     `count()` walks it and counts the items"
                                ),
                                *span,
                                TypeErrorKind::NoMethodFound,
                                FixIt {
                                    span: Span {
                                        line: object.span.line,
                                        column: object.span.column,
                                        offset: from,
                                        length: to - from,
                                    },
                                    replacement: ".count()".to_string(),
                                },
                            );
                            return Type::Error;
                        }
                    }
                    // `.iter()` on an iterator (`s.split(",").iter()`, a
                    // `SortedMap.range`): it already is one, so drop the hop.
                    if matches!(method, "iter" | "into_iter")
                        && args.is_empty()
                        && self.library_iter_item_type(receiver_for_lookup).is_some()
                    {
                        let to = span.offset + span.length;
                        let from = no_arg_call_start(object, method, to);
                        if to > from {
                            self.type_error_with_fix_it(
                                format!(
                                    "no method '{method}' on type '{type_name}', which is \
                                     already an iterator: drop `.{method}()`"
                                ),
                                *span,
                                TypeErrorKind::NoMethodFound,
                                FixIt {
                                    span: Span {
                                        line: object.span.line,
                                        column: object.span.column,
                                        offset: from,
                                        length: to - from,
                                    },
                                    replacement: String::new(),
                                },
                            );
                            return Type::Error;
                        }
                    }
                    // `.rev()` on a library iterator that is not double-ended
                    // (`chain`, `flat_map`, an open range; iterators.md lists
                    // which are): name the trait, and the collect-then-rev
                    // spelling where there is a back to walk from
                    // (B-2026-11-17-6).
                    if method == "rev" && args.is_empty() {
                        if let Some(item) = self.library_iter_item_type(receiver_for_lookup) {
                            let why = if type_name == "RangeFrom" {
                                format!(
                                    "`{type_name}` has no back: an open range never ends, so \
                                     there is no last item to start from"
                                )
                            } else {
                                format!(
                                    "`{type_name}` is not one (docs/library/iterators.md lists \
                                     which iterators are) -- collect it first and reverse the \
                                     `Vec`: `let v: Vec[{}] = it.collect(); v.into_iter().rev()`",
                                    type_display(&item)
                                )
                            };
                            self.type_error(
                                format!(
                                    "no method 'rev' on type '{type_name}': `rev` needs a \
                                     `DoubleEndedIterator`, one that can also be walked from \
                                     the back; {why}"
                                ),
                                *span,
                                TypeErrorKind::NoMethodFound,
                            );
                            return Type::Error;
                        }
                    }
                    // `.clone()` on a library iterator that is not `Clone`
                    // (one holding a closure; a view, a range and the
                    // closure-free adaptors are, B-2026-11-17-80): the
                    // edit-distance neighbour `cloned` maps the items, so it
                    // is not offered (kata 2111). A second walk builds the
                    // iterator again or walks a collected `Vec`.
                    if method == "clone"
                        && args.is_empty()
                        && self.library_iter_item_type(receiver_for_lookup).is_some()
                    {
                        let why = if holds_library_closure(receiver_for_lookup) {
                            "an iterator that holds a closure (`map`, `filter`, ..) is not `Clone`"
                        } else {
                            // B-2026-11-20-89: no closure to blame.
                            "an owning iterator (`into_iter()`) is not `Clone`, nor is a view \
                             library/iterators.md § `cycle` does not list"
                        };
                        self.type_error(
                            format!(
                                "no method 'clone' on type '{type_name}', an iterator: \
                                 {why} -- for a second walk, build the iterator again \
                                 from its source, or `collect` it once into a `Vec` and walk \
                                 that"
                            ),
                            *span,
                            TypeErrorKind::NoMethodFound,
                        );
                        return Type::Error;
                    }
                    // Rust's `m.lock().unwrap()`: Kāra's `lock` cannot fail
                    // (no poisoning, docs/library/concurrency.md), so its
                    // guard has no `unwrap`; drop it (kata 1114).
                    if type_name == "MutexGuard" && method == "unwrap" && args.is_empty() {
                        let to = span.offset + span.length;
                        let from = no_arg_call_start(object, method, to);
                        if to > from {
                            self.type_error_with_fix_it(
                                "no method 'unwrap' on type 'MutexGuard': Kāra's `lock` \
                                 returns the guard itself, as a lock is never poisoned; \
                                 drop `.unwrap()`"
                                    .to_string(),
                                *span,
                                TypeErrorKind::NoMethodFound,
                                FixIt {
                                    span: Span {
                                        line: object.span.line,
                                        column: object.span.column,
                                        offset: from,
                                        length: to - from,
                                    },
                                    replacement: String::new(),
                                },
                            );
                            return Type::Error;
                        }
                    }
                    // `group.join()`, as a Rust scoped thread is joined:
                    // dropping a group joins every task it started
                    // (concurrency.md), so a group a binding names is
                    // `drop(group)` (B-2026-11-13-72).
                    if type_name == "TaskGroup" && method == "join" && args.is_empty() {
                        let msg = "no method 'join' on type 'TaskGroup': dropping a group \
                                   joins every task it started, so `drop(group)` waits for \
                                   them; `spawn` returns a `TaskHandle`, whose `join` waits \
                                   for one task and returns its value \
                                   (docs/library/concurrency.md)"
                            .to_string();
                        let to = span.offset + span.length;
                        match &object.kind {
                            ExprKind::Identifier(name) if to > object.span.offset => self
                                .type_error_with_fix_it(
                                    msg,
                                    *span,
                                    TypeErrorKind::NoMethodFound,
                                    FixIt {
                                        span: Span {
                                            line: object.span.line,
                                            column: object.span.column,
                                            offset: object.span.offset,
                                            length: to - object.span.offset,
                                        },
                                        replacement: format!("drop({name})"),
                                    },
                                ),
                            _ => self.type_error(msg, *span, TypeErrorKind::NoMethodFound),
                        }
                        return Type::Error;
                    }
                    // A method of the guarded value called on the guard
                    // (`m.lock().send(x)`): method lookup does not pass
                    // through the guard, so it is reached as `.value`.
                    if type_name == "MutexGuard" {
                        for arg in args {
                            self.infer_expr(&arg.value);
                        }
                        let end = object.span.offset + object.span.length;
                        self.type_error_with_fix_it(
                            format!(
                                "no method '{method}' on type 'MutexGuard': a guard's value \
                                 is its `value` field, so call `.value.{method}(..)` \
                                 (docs/library/concurrency.md § `Mutex[T]`)"
                            ),
                            *span,
                            TypeErrorKind::NoMethodFound,
                            FixIt {
                                span: Span {
                                    line: object.span.line,
                                    column: object.span.column,
                                    offset: end,
                                    length: 0,
                                },
                                replacement: ".value".to_string(),
                            },
                        );
                        return Type::Error;
                    }
                    // `it.to_vec()`: Rust's slice method on an iterator, as
                    // where Rust's array `.map(f)` became `.into_iter().map(f)`
                    // and its `.to_vec()` followed. An iterator's items become
                    // a `Vec` by `collect()` (kata 2744, B-2026-11-20-141).
                    if method == "to_vec"
                        && args.is_empty()
                        && self.library_iter_item_type(receiver_for_lookup).is_some()
                    {
                        let from = object.span.offset + object.span.length;
                        let to = span.offset + span.length;
                        if to > from {
                            self.type_error_with_fix_it(
                                format!(
                                    "no method 'to_vec' on type '{type_name}', an iterator: \
                                     `to_vec` copies a `Vec` / `Slice` / `Array`, and an \
                                     iterator's items become a `Vec` by `collect()`"
                                ),
                                *span,
                                TypeErrorKind::NoMethodFound,
                                FixIt {
                                    span: Span {
                                        line: object.span.line,
                                        column: object.span.column,
                                        offset: from,
                                        length: to - from,
                                    },
                                    replacement: ".collect()".to_string(),
                                },
                            );
                            return Type::Error;
                        }
                    }
                    // `chunks` / `windows` are slice methods, not iterator
                    // adaptors (B-2026-10-22-22): `v.iter().chunks(n)` drops
                    // the `.iter()` hop, any other iterator collects first.
                    if let Some(item) = matches!(method, "chunks" | "windows")
                        .then(|| self.library_iter_item_type(receiver_for_lookup))
                        .flatten()
                    {
                        let item = match item {
                            Type::Ref(t) | Type::MutRef(t) => *t,
                            t => t,
                        };
                        for arg in args {
                            self.infer_expr(&arg.value);
                        }
                        let base = format!(
                            "no method '{method}' on type '{type_name}', an iterator: \
                             `{method}` is a `Vec` / `Slice` / `Array` method"
                        );
                        if let ExprKind::MethodCall {
                            object: source,
                            method: hop,
                            args: hop_args,
                            ..
                        } = &object.kind
                        {
                            let to = object.span.offset + object.span.length;
                            let from = no_arg_call_start(source, hop, to);
                            if hop == "iter"
                                && hop_args.is_empty()
                                && matches!(type_name.as_str(), "VecIter" | "SliceIter")
                                && to > from
                            {
                                self.type_error_with_fix_it(
                                    format!("{base}; drop `.iter()`"),
                                    *span,
                                    TypeErrorKind::NoMethodFound,
                                    FixIt {
                                        span: Span {
                                            line: object.span.line,
                                            column: object.span.column,
                                            offset: from,
                                            length: to - from,
                                        },
                                        replacement: String::new(),
                                    },
                                );
                                return Type::Error;
                            }
                        }
                        self.type_error(
                            format!(
                                "{base}; collect the items into a `Vec` first \
                                 (`let items: Vec[{}] = it.collect();`), then call \
                                 `items.{method}(n)`",
                                type_display(&item)
                            ),
                            *span,
                            TypeErrorKind::NoMethodFound,
                        );
                        return Type::Error;
                    }
                    let mut msg = format!("no method '{}' on type '{}'", method, type_name);
                    // Rust's `meta.len()`: a getter whose Kāra twin is the
                    // field itself (`Metadata.len`), so the fix drops the
                    // `()` (B-2026-11-27-97).
                    let field = args
                        .is_empty()
                        .then(|| self.env.structs.get(&type_name))
                        .flatten()
                        .and_then(|info| {
                            info.fields
                                .iter()
                                .find(|(n, _, _)| n == method)
                                .map(|f| f.1.clone())
                        });
                    let name_end = object.span.offset + object.span.length + 1 + method.len();
                    let end = span.offset + span.length;
                    if let Some(ty) = field.filter(|_| end == name_end + 2) {
                        // Rust's `Metadata::len()` is a `u64`, and Kāra's
                        // field an `i64`: the fix keeps the program's width.
                        let rust_u64 = type_name == "Metadata" && method == "len";
                        self.type_error_with_fix_it(
                            format!(
                                "{msg}: `{method}` is a field of `{type_name}`, read without \
                                 parentheses: write `.{method}`{}",
                                if rust_u64 {
                                    ", an `i64` (`.len as u64` is Rust's `u64`)"
                                } else {
                                    ""
                                }
                            ),
                            *span,
                            TypeErrorKind::NoMethodFound,
                            FixIt {
                                span: Span {
                                    offset: name_end,
                                    length: 2,
                                    ..*span
                                },
                                replacement: if rust_u64 { " as u64" } else { "" }.to_string(),
                            },
                        );
                        return if rust_u64 {
                            Type::UInt(super::types::UIntSize::U64)
                        } else {
                            ty
                        };
                    }
                    // A dependency trait the file does not import has it
                    // (design.md § Method resolution, B-2026-11-16-180).
                    let hidden = self.env.hidden_trait_providers(&type_name, method);
                    if !hidden.is_empty() {
                        let named: Vec<String> = hidden
                            .iter()
                            .map(|(t, path)| format!("`{t}` (`import {path}.{t};`)"))
                            .collect();
                        let (list, verb) = match named.split_last() {
                            Some((last, rest)) if !rest.is_empty() => {
                                (format!("{} and {last}", rest.join(", ")), "are")
                            }
                            _ => (named.join(""), "is"),
                        };
                        msg.push_str(&format!(
                            ": it is a method of {list}, which {verb} not in scope here; \
                             a trait supplies methods only where its name is in scope (design.md § Method resolution)"
                        ));
                        self.type_error(msg, *span, TypeErrorKind::NoMethodFound);
                        return Type::Error;
                    }
                    // Python's list.append(x) inserts one element. A
                    // PriorityQueue has only push(x), which maintains the
                    // heap order. A real append method or hidden trait has
                    // already been handled above. The appended library's
                    // declaration can also be in user_type_decl_spans, so
                    // distinguish a real user shadow by the library boundary.
                    if type_name == "PriorityQueue"
                        && method == "append"
                        && self
                            .env
                            .user_type_decl_spans
                            .get(&type_name)
                            .is_none_or(|decl| {
                                decl.offset >= self.program.library_start.unwrap_or(usize::MAX)
                            })
                        && type_args.len() == 1
                        && matches!(
                            self.env.find_methods_with_args(&type_name, &type_args, "push").as_slice(),
                            [(imp, sig)] if imp.trait_name.is_none()
                                && !imp.assoc_fns.contains("push")
                                && (sig.params.len() == 1
                                    || (sig.params.len() == 2
                                        && sig.param_names.first().map(Option::as_deref)
                                            == Some(Some("self"))))
                        )
                    {
                        msg.push_str(
                            ": insert one element with `push(x)` (library/collections.md)",
                        );
                        let end = object.span.offset + object.span.length;
                        // Only rename the token when `.append(` is directly
                        // adjacent to the receiver and the sole positional
                        // argument. In particular, do not consume trivia or
                        // try to turn a multi-argument call into a push.
                        if matches!(args, [arg] if arg.label.is_none()
                            && !arg.mut_marker
                            && arg.value.span.offset == end + ".append(".len())
                        {
                            self.type_error_with_fix_it(
                                msg,
                                *span,
                                TypeErrorKind::NoMethodFound,
                                FixIt {
                                    span: Span {
                                        offset: end + 1,
                                        length: method.len(),
                                        line: object.span.line,
                                        column: object.span.column + object.span.length + 1,
                                    },
                                    replacement: "push".to_string(),
                                },
                            );
                        } else {
                            self.type_error(msg, *span, TypeErrorKind::NoMethodFound);
                        }
                        return Type::Error;
                    }
                    // Iterator adaptors/terminals (`map`/`filter`/`collect`/…)
                    // are not methods on a `Vec`/`VecDeque` directly — they live
                    // on `Iterator[T]`, reached via `.iter()`. A direct
                    // `v.map(...)` reaches here (silent `Type::Error` pre-fix,
                    // runs on no backend). When the absent method IS an iterator
                    // method, the actionable fix is the `.iter()` hop, not an
                    // edit-distance neighbour — surface that instead
                    // (B-2026-07-17-12). Scoped to the iterable sequence types;
                    // `Tensor`/`DataFrame` are not `.iter()`-adapted, so an
                    // absent method there falls to the edit-distance suggestion.
                    if matches!(type_name.as_str(), "Vec" | "VecDeque")
                        && Self::is_iterator_surface_method(method)
                    {
                        let hop = Self::iter_hop(object);
                        self.sequence_iter_hint_error(object, method, args, msg, *span, hop);
                        return Type::Error;
                    } else {
                        let candidates = self.env.collect_method_names(&type_name, &[]);
                        let mut candidate_refs: Vec<&str> =
                            candidates.iter().map(String::as_str).collect();
                        // B-2026-10-19-12: most of `Vec`'s methods are
                        // builtin arms, not impl-table entries.
                        if type_name == "Vec" {
                            candidate_refs.extend(super::expr_method_call::VEC_METHOD_NAMES);
                        }
                        if type_name == "Vec"
                            && super::expr_method_call::VEC_METHOD_NAMES.contains(&method)
                        {
                            // A guarded arm refused the call's shape, not
                            // the name (`v.push()`).
                            msg.push_str(&format!(
                                " taking these arguments: `{method}` takes {}",
                                if args.is_empty() {
                                    "arguments"
                                } else {
                                    "other arguments"
                                }
                            ));
                        } else if Self::index_place_accessor(&type_name, method) {
                            // B-2026-11-06-39: Rust's `last_mut`/`first_mut`
                            // are not in the library; a write goes through
                            // an index. A deque's `back_mut`, `front_mut`
                            // and `get_mut` the same (B-2026-12-05-8).
                            let (v, what) = if type_name == "Vec" {
                                ("v", "vector")
                            } else {
                                ("dq", "deque")
                            };
                            let (at, check) = match method {
                                "last_mut" | "back_mut" => (
                                    format!("{v}[{v}.len() - 1]"),
                                    format!("the {what} is not empty"),
                                ),
                                "get_mut" => {
                                    (format!("{v}[i]"), "the index is in range".to_string())
                                }
                                _ => (format!("{v}[0]"), format!("the {what} is not empty")),
                            };
                            msg.push_str(&format!(
                                ": write through an index instead (`{at} = ..`, or \
                                 `{at}.field = ..`), after checking {check}"
                            ));
                            // The `match`/`if let` around it rewrites
                            // mechanically (B-2026-11-08-46).
                            if let Some((whole, text)) = self.end_mut_rewrite(&object.span) {
                                if text.contains('\n') {
                                    msg.push_str(
                                        "; this one rewrites mechanically, as `karac fix` writes it",
                                    );
                                } else {
                                    msg.push_str(&format!(": write `{text}`"));
                                }
                                self.error_fix_diffs.insert(
                                    SpanKey::from_span(span),
                                    vec![crate::resolver::TextEdit {
                                        offset: whole.offset,
                                        length: whole.length,
                                        replacement: text,
                                    }],
                                );
                            } else if let Some(edits) = self.end_mut_let_rewrite(&object.span) {
                                // B-2026-11-10-51: `let x = v.last_mut().unwrap();`
                                // and the statements after it.
                                msg.push_str(
                                    "; this `let` and the uses of its binding after it \
                                     rewrite mechanically, as `karac fix` writes them",
                                );
                                self.error_fix_diffs.insert(SpanKey::from_span(span), edits);
                            }
                        } else if let Some(twin) = rust_sequence_method_twin(&type_name, method) {
                            msg.push_str(": ");
                            msg.push_str(twin);
                        } else if let Some(suggestion) =
                            crate::edit_distance::suggest_method(method, &candidate_refs)
                        {
                            msg.push_str(&format!(", did you mean '{}'?", suggestion));
                        }
                    }
                    // B-2026-10-18-32: `v.clone()` on a type that does not
                    // derive `Clone` names the derive and adds it above the
                    // declaration.
                    // B-2026-10-18-35: `parse` returns a `Result` now, so
                    // the `Option` spelling `.ok_or(e)` is `.map_err(|_| e)`.
                    if type_name == "Result" && method == "ok_or" && args.len() == 1 {
                        let from = object.span.offset + object.span.length;
                        let to = args[0].value.span.offset;
                        if to > from {
                            msg.push_str(
                                ": a `Result` already carries an error; replace it with \
                                 `.map_err(|_| ..)`",
                            );
                            self.type_error_with_fix_it(
                                msg,
                                *span,
                                TypeErrorKind::NoMethodFound,
                                FixIt {
                                    span: Span {
                                        line: object.span.line,
                                        column: object.span.column,
                                        offset: from,
                                        length: to - from,
                                    },
                                    replacement: ".map_err(|_| ".to_string(),
                                },
                            );
                            return Type::Error;
                        }
                    }
                    if let Some(fix) = self.missing_derive_fix_it(&type_name, method, &mut msg) {
                        self.type_error_with_fix_it(msg, *span, TypeErrorKind::NoMethodFound, fix);
                        return Type::Error;
                    }
                    // `*v.last_mut().unwrap() = x`: the index the message
                    // names, written for the whole left side (kata 1520).
                    if Self::index_place_accessor(&type_name, method) {
                        if let Some(fix) = self.last_mut_writes.get(&object.span.offset).cloned() {
                            self.type_error_with_fix_it(
                                msg,
                                *span,
                                TypeErrorKind::NoMethodFound,
                                fix,
                            );
                            return Type::Error;
                        }
                    }
                    self.type_error(msg, *span, TypeErrorKind::NoMethodFound);
                }
                Type::Error
            }
        }
    }
}

impl<'a> super::TypeChecker<'a> {
    /// A `Map`/`SortedMap` `get_mut` whose key argument is the key's view
    /// (`Str` for a `String` key): the lookup is checked as `get`'s is, and
    /// the call returns `Option[mut ref V]`. Likewise a `Vec`/`VecDeque`
    /// `contains` whose needle is the element's view (B-2026-11-08-55),
    /// which returns `bool`. `None` for every other call.
    fn get_mut_by_key_view(
        &mut self,
        type_name: &str,
        method: &str,
        args: &[CallArg],
        recv_subs: &HashMap<String, SubstValue>,
        return_type: &Type,
    ) -> Option<Type> {
        let param = match (method, type_name) {
            ("get_mut", "Map" | "SortedMap") => "K",
            ("contains", "Vec" | "VecDeque") => "T",
            _ => return None,
        };
        if args.len() != 1 {
            return None;
        }
        let Some(SubstValue::Type(key)) = recv_subs.get(param) else {
            return None;
        };
        let key = resolve_type_var_top(key, &self.env.substitutions);
        let errors = self.errors.len();
        let arg_ty = if param == "T" {
            self.infer_needle(&args[0].value, &key)
        } else {
            self.infer_expr(&args[0].value)
        };
        let arg_ty = match arg_ty {
            Type::Ref(inner) | Type::MutRef(inner) => *inner,
            t => t,
        };
        let view = if param == "T" {
            self.is_elem_view(&key, &arg_ty)
        } else {
            self.is_key_view(&key, &arg_ty)
        };
        if !view {
            self.errors.truncate(errors);
            return None;
        }
        Some(return_type.clone())
    }

    /// The fix-it that derives the trait a missing method belongs to, on a
    /// struct or enum this program declares (B-2026-10-18-32). Appends the
    /// explanation to `msg`.
    fn missing_derive_fix_it(
        &self,
        type_name: &str,
        method: &str,
        msg: &mut String,
    ) -> Option<FixIt> {
        let tr = match method {
            "clone" => "Clone",
            "eq" | "ne" => "PartialEq",
            "partial_cmp" => "PartialOrd",
            "cmp" => "Ord",
            "hash" => "Hash",
            _ => return None,
        };
        self.derive_trait_fix_it(type_name, tr, msg)
    }

    /// The fix-it that adds `#[derive(tr)]` to a struct or enum this program
    /// declares and that does not derive `tr` yet, appending the explanation
    /// to `msg`. Also `assert_eq`'s `Debug` (B-2026-11-16-189).
    pub(super) fn derive_trait_fix_it(
        &self,
        type_name: &str,
        tr: &str,
        msg: &mut String,
    ) -> Option<FixIt> {
        let decl = self.env.user_type_decl_spans.get(type_name)?;
        // A library type is not the program's to derive on: say what it
        // lacks instead of where to add a derive (B-2026-11-09-48).
        if decl.offset >= self.program.library_start.unwrap_or(usize::MAX) {
            msg.push_str(&format!(
                ": the library's `{type_name}` does not implement `{tr}`"
            ));
            return None;
        }
        let derived = match (
            self.env.structs.get(type_name),
            self.env.enums.get(type_name),
        ) {
            (Some(s), _) => &s.derived_traits,
            (None, Some(e)) => &e.derived_traits,
            (None, None) => return None,
        };
        if derived.contains(tr) {
            return None;
        }
        msg.push_str(&format!(
            ": `{type_name}` does not derive `{tr}`; add `#[derive({tr})]` to its declaration"
        ));
        (decl.column == 1).then(|| FixIt {
            span: Span {
                line: decl.line,
                column: 1,
                offset: decl.offset,
                length: 0,
            },
            replacement: format!("#[derive({tr})]\n"),
        })
    }
}

/// `Vec` methods an iterator lacks: one of them called on a name bound to a
/// library iterator means a `Vec` was wanted.
pub(super) const VEC_ONLY_METHODS: &[&str] = &[
    "len", "is_empty", "iter", "get", "first", "last", "pop", "push", "join", "sort", "reverse",
    "contains", "swap", "truncate", "remove", "insert", "concat",
];

/// Where `.method()` starts in a no-argument call ending at `to`. A
/// parenthesised receiver's span stops inside its `)`, so the end of the
/// receiver is not the start of the call (B-2026-10-21-46).
fn no_arg_call_start(object: &Expr, method: &str, to: usize) -> usize {
    let object_end = object.span.offset + object.span.length;
    to.saturating_sub(method.len() + ".()".len())
        .max(object_end)
}

impl<'a> super::TypeChecker<'a> {
    /// Notes Rust's `*v.last_mut().unwrap()` (or `first_mut`, or
    /// `.expect(..)`) as an assignment's left side over a plain place `v`
    /// (a name, or a field path of one): the library has no `last_mut`, and
    /// the write is `v[v.len() - 1] = ..` / `v[0] = ..` (kata 1520). A field
    /// or an element written through it, `v.last_mut().unwrap().f = ..` or
    /// `..unwrap()[i] = ..`, is the same index (B-2026-11-18-30).
    pub(super) fn note_last_mut_write(&mut self, target: &Expr) {
        match &target.kind {
            ExprKind::Unary {
                op: UnaryOp::Deref,
                operand,
            } => self.note_last_mut_unwrap(operand, Some(target.span), &[]),
            ExprKind::FieldAccess { object, .. } => self.note_last_mut_unwrap(object, None, &[]),
            ExprKind::Index { object, index } => {
                self.note_last_mut_unwrap(object, None, &[index.as_ref()])
            }
            _ => {}
        }
    }

    /// Notes Rust's `v.last_mut().unwrap()` as the receiver of a call:
    /// `stack.last_mut().unwrap().push(c)` is `stack[stack.len() - 1].push(c)`
    /// (kata 1190, B-2026-11-18-30).
    /// Rust's in-place accessors that Kāra spells as an index place:
    /// `Vec`'s `last_mut`/`first_mut`, and a `VecDeque`'s `back_mut`,
    /// `front_mut` and `get_mut` (collections.md § VecDeque,
    /// B-2026-12-05-8).
    fn index_place_accessor(type_name: &str, method: &str) -> bool {
        matches!(
            (type_name, method),
            ("Vec", "last_mut" | "first_mut") | ("VecDeque", "back_mut" | "front_mut" | "get_mut")
        )
    }

    pub(super) fn note_last_mut_receiver(&mut self, object: &Expr, args: &[CallArg]) {
        if !matches!(&object.kind, ExprKind::MethodCall { method, .. }
            if method == "unwrap" || method == "expect")
        {
            return;
        }
        let rest: Vec<&Expr> = args.iter().map(|a| &a.value).collect();
        self.note_last_mut_unwrap(object, None, &rest);
    }

    /// `unwrapped` is `v.last_mut().unwrap()`: the fix replaces it, from
    /// `from` (the `*` of a write through it) or else from `v`, with the
    /// index. `rest` is what else the expression evaluates (a call's
    /// arguments, an index); one that names `v`'s root is left alone, since
    /// the index reads `v` where Rust's borrow refused it.
    fn note_last_mut_unwrap(&mut self, unwrapped: &Expr, from: Option<Span>, rest: &[&Expr]) {
        let ExprKind::MethodCall {
            object: call,
            method: unwrap,
            args_close_span: close,
            ..
        } = &unwrapped.kind
        else {
            return;
        };
        if !matches!(unwrap.as_str(), "unwrap" | "expect") {
            return;
        }
        let ExprKind::MethodCall {
            object: recv,
            method,
            args,
            ..
        } = &call.kind
        else {
            return;
        };
        let Some(kind) = super::rust_last_mut::EndMut::of(method, args) else {
            return;
        };
        fn place(e: &Expr) -> Option<String> {
            match &e.kind {
                ExprKind::Identifier(name) => Some(name.clone()),
                ExprKind::SelfValue => Some("self".to_string()),
                ExprKind::FieldAccess { object, field } => {
                    Some(format!("{}.{field}", place(object)?))
                }
                _ => None,
            }
        }
        let Some(v) = place(recv) else {
            return;
        };
        let root = v.split('.').next().unwrap_or_default();
        if rest.iter().any(|e| super::rust_last_mut::names(e, root)) {
            return;
        }
        let from = from.unwrap_or(recv.span);
        let end = close.offset + close.length;
        if close.length == 0 || end <= from.offset {
            return;
        }
        let replacement = kind.element(&v);
        self.last_mut_writes.insert(
            recv.span.offset,
            FixIt {
                span: Span {
                    line: from.line,
                    column: from.column,
                    offset: from.offset,
                    length: end - from.offset,
                },
                replacement,
            },
        );
    }
}

/// Rust's methods of a sequence that Kāra keeps on another sequence, as the
/// rest of the sentence after "no method 'X' on type 'T'": edit distance
/// may miss or misleadingly suggest a method with different semantics (katas
/// 2164 and 2165; B-2026-12-25-1).
pub(super) fn rust_sequence_method_twin(type_name: &str, method: &str) -> Option<&'static str> {
    Some(match (type_name, method) {
        // Foreign spellings are not typos of methods with different
        // effects (B-2026-12-25-1). The result of C++ stack's top is the
        // retained element, not a pop; Rust's rchunks groups at the end,
        // not at the beginning. Name the distinction without a rename.
        ("Vec", "top") => {
            "read the stack's top without removing it with `v.last()` (an Option); \
             `v.pop()` removes the element (library/collections.md)"
        }
        ("Vec" | "Slice" | "Array", "rchunks") => {
            "`rchunks` groups from the end of the sequence; `chunks` groups from \
             the start. Use an explicit end-to-start indexing loop when the right-aligned \
             chunks are required (library/collections.md)"
        }
        ("VecDeque", "drain") => {
            "a `VecDeque` is emptied into a `Vec` by `mem.take(mut dq)` \
             and `into_iter().collect()`, or one element at a time by \
             `pop_front` (library/collections.md)"
        }
        // Kata 1255's harness reached for `s.parse_int()`: a string is
        // parsed by the type it becomes (strings.md, core-types.md).
        (
            "String" | "Str",
            "parse_int" | "parse_i64" | "parse_i32" | "parse_u64" | "parse_float" | "parse_f64"
            | "to_int" | "to_i64" | "to_i32" | "to_float" | "to_f64" | "to_number",
        ) => {
            "a string is parsed by the type it becomes: `i64.parse(s)` (or \
             `f64.parse(s)`), which gives a `Result` (library/core-types.md#parsing)"
        }
        // Rust's checked cut `s.get(a..b)` (kata 1256's first draft).
        ("String" | "Str", "get") => {
            "a string is cut by `s[a..b]`, a `Str` view that panics out of range \
             or off a char boundary, or by `s.substring(a, b)`, an owned copy \
             whose bounds saturate (library/strings.md)"
        }
        // C++'s sorted-range bounds (B-2026-12-24-7): the index is
        // `partition_point` with the comparison as a closure.
        ("Vec" | "Slice", "lower_bound") => {
            "the first index not less than a value is \
             `partition_point(|t| *t < value)` (library/collections.md)"
        }
        ("Vec" | "Slice", "upper_bound") => {
            "the first index greater than a value is \
             `partition_point(|t| *t <= value)` (library/collections.md)"
        }
        // Python Counter's most_common (B-2026-12-25-5).
        ("Map", "most_common") => {
            "sort the entries by count and take the desired count: `m.entries().sorted_by(|a, b| b.1.cmp(a.1)).into_iter().take(n).collect()` (ties have no insertion order)"
        }
        _ => return None,
    })
}

/// Whether a library iterator type is, or wraps, an adaptor that stores a
/// closure (`map`, `filter`, ..): the reason such an iterator is not `Clone`.
/// An owning iterator or an unlisted view is refused `cycle` and `clone` for
/// another reason, and its diagnostic says so (B-2026-11-20-89).
fn holds_library_closure(ty: &Type) -> bool {
    const CLOSURE_ADAPTORS: &[&str] = &[
        "IterMap",
        "IterFilter",
        "IterFilterMap",
        "IterFlatMap",
        "IterTakeWhile",
        "IterSkipWhile",
        "IterInspect",
        "IterScan",
        "IterSuccessors",
    ];
    match ty {
        Type::Named { name, args } => {
            CLOSURE_ADAPTORS.contains(&name.as_str()) || args.iter().any(holds_library_closure)
        }
        _ => false,
    }
}

impl<'a> super::TypeChecker<'a> {
    /// ` with <effects>` of the method `method` in the impl `imp` as written,
    /// for an ambiguity diagnostic, which lists each candidate's effects
    /// (design.md § Method resolution, B-2026-11-20-116); empty for an
    /// impl method that declares none or one this cannot find.
    pub(super) fn impl_method_effects_text(&self, imp: &ImplInfo, method: &str) -> String {
        let found = self.program.items.iter().find_map(|item| {
            let Item::ImplBlock(b) = item else {
                return None;
            };
            let trait_last = b.trait_name.as_ref().and_then(|t| t.segments.last());
            if trait_last != imp.trait_name.as_ref() {
                return None;
            }
            let crate::ast::TypeKind::Path(p) = &b.target_type.kind else {
                return None;
            };
            if p.segments.last() != Some(&imp.target_type) {
                return None;
            }
            b.items.iter().find_map(|it| match it {
                ImplItem::Method(f) if f.name == method => Some(f),
                _ => None,
            })
        });
        match found.and_then(|f| f.effects.as_ref()) {
            Some(e) if !e.items.is_empty() => {
                format!(" with {}", crate::formatter::render_effect_list(e))
            }
            _ => String::new(),
        }
    }
}
