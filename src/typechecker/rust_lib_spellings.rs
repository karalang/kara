//! Rust library spellings whose Kāra form is a different call, found
//! mending a ripgrep-shaped search package (kara-katas apps/lib/search).
//!
//! - `s.rsplit(sep).next()`, the text after the last separator, is
//!   `s.split(sep).last()` (B-2026-12-03-22).
//! - `meta.file_type().is_symlink()` (and `is_dir`, `is_file`) is the field
//!   `meta.is_symlink`: Kāra's `Metadata` carries the kind
//!   (B-2026-12-03-21).
//! - `fs::read_dir(d)?.filter_map(|e| e.ok()).map(|e|
//!   e.file_name().to_string_lossy().into_owned()).collect()` is
//!   `fs.read_dir(d)?`, which already returns the names (B-2026-12-03-21).
//! - `path.display()` on a `String` (Rust's `PathBuf`, as `env::temp_dir()`
//!   returns) is the text itself (B-2026-12-03-21).
//! - The `regex` crate's `find_iter` / `captures_iter` are `find_all` /
//!   `captures_all`, and a `Match`'s `start()`, `end()` and `as_str()` are
//!   its fields `start`, `end` and `text` (B-2026-12-03-20).

use crate::ast::{CallArg, Expr, ExprKind};
use crate::resolver::{SpanKey, TextEdit};
use crate::token::Span;

use super::{Type, TypeChecker, TypeErrorKind};

fn is_text(ty: &Type) -> bool {
    match super::expr_ops::strip_refs_for_compare(ty) {
        Type::Str => true,
        Type::Named { name, .. } => name == "String" || name == "StringSlice",
        _ => false,
    }
}

/// Kāra's `Str`, the view of text (`Type::Str` is the owned `String`).
fn str_view() -> Type {
    Type::Named {
        name: "StringSlice".to_string(),
        args: vec![],
    }
}

fn is_named(ty: &Type, want: &str) -> bool {
    matches!(
        super::expr_ops::strip_refs_for_compare(ty),
        Type::Named { name, .. } if name == want
    )
}

/// Where the source text of `e` ends, for the shapes the read_dir rewrite
/// meets: a method call, or a `?` right after one.
fn expr_end(e: &Expr) -> Option<usize> {
    match &e.kind {
        ExprKind::MethodCall {
            args_close_span, ..
        } if args_close_span.length > 0 => Some(args_close_span.offset + args_close_span.length),
        ExprKind::Question(inner) => expr_end(inner).map(|end| end + 1),
        _ => None,
    }
}

/// Whether `e` is a `read_dir` call, through `?`, `.unwrap()`,
/// `.expect(..)` and `.map_err(..)`.
fn reads_a_dir(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Question(inner) => reads_a_dir(inner),
        ExprKind::MethodCall { object, method, .. } => match method.as_str() {
            "unwrap" | "expect" | "map_err" => reads_a_dir(object),
            "read_dir" => true,
            _ => false,
        },
        ExprKind::Call { callee, .. } => match &callee.kind {
            ExprKind::Path { segments, .. } => segments.last().is_some_and(|s| s == "read_dir"),
            _ => false,
        },
        _ => false,
    }
}

fn edit(offset: usize, length: usize, text: &str) -> TextEdit {
    TextEdit {
        offset,
        length,
        replacement: text.to_string(),
    }
}

impl TypeChecker<'_> {
    fn local_type(&self, e: &Expr) -> Option<Type> {
        let ExprKind::Identifier(name) = &e.kind else {
            return None;
        };
        let ty = self.local_scope.lookup(name)?.clone();
        Some(super::inference::resolve_type_var_top(
            &ty,
            &self.env.substitutions,
        ))
    }

    /// The chained spellings, judged before the receiver is inferred: the
    /// call's type, with one error carrying the fix, or `None`.
    pub(super) fn mend_rust_lib_chain(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        args_close_span: &Span,
    ) -> Option<Type> {
        if args_close_span.length == 0 {
            return None;
        }
        let outer_end = args_close_span.offset + args_close_span.length;
        let ExprKind::MethodCall {
            object: reader,
            method: inner,
            args: inner_args,
            args_close_span: inner_close,
            ..
        } = &object.kind
        else {
            return None;
        };
        let reader_end = reader.span.offset + reader.span.length;
        match (inner.as_str(), method) {
            ("rsplit", "next") if inner_args.len() == 1 && args.is_empty() => {
                let ty = self.local_type(reader)?;
                let sep = &inner_args[0].value;
                if !is_text(&ty)
                    || sep.span.offset != reader_end + ".rsplit(".len()
                    || args_close_span.offset != inner_close.offset + ").next(".len()
                {
                    return None;
                }
                self.infer_expr(sep);
                let span = reader.span;
                self.type_error(
                    "no method 'rsplit' on type 'Str': the first piece of Rust's \
                     `rsplit(sep)` is the last piece of `split(sep)`, so `s.rsplit(sep).next()` \
                     is `s.split(sep).last()`, and `rsplit_once(sep)` gives the text on each \
                     side of the last one (library/strings.md)"
                        .to_string(),
                    span,
                    TypeErrorKind::NoMethodFound,
                );
                self.error_fix_diffs.insert(
                    SpanKey::from_span(&span),
                    vec![
                        edit(reader_end + 1, "rsplit".len(), "split"),
                        edit(inner_close.offset + 2, "next".len(), "last"),
                    ],
                );
                Some(Type::Named {
                    name: "Option".to_string(),
                    args: vec![str_view()],
                })
            }
            ("file_type", "is_symlink" | "is_dir" | "is_file")
                if inner_args.is_empty() && args.is_empty() =>
            {
                let ty = self.local_type(reader)?;
                if !is_named(&ty, "Metadata") || reader.span.length == 0 {
                    return None;
                }
                let span = reader.span;
                self.type_error(
                    format!(
                        "no method 'file_type' on type 'Metadata': Kāra's `Metadata` carries \
                         the kind as the fields `is_symlink`, `is_dir` and `is_file` \
                         (library/io.md § Files): read `.{method}`"
                    ),
                    span,
                    TypeErrorKind::NoMethodFound,
                );
                self.error_fix_diffs.insert(
                    SpanKey::from_span(&span),
                    vec![edit(
                        reader_end,
                        outer_end - reader_end,
                        &format!(".{method}"),
                    )],
                );
                Some(Type::Bool)
            }
            ("map", "collect") if inner_args.len() == 1 && args.is_empty() => {
                // `map(|e| e.file_name()..)`, after an optional
                // `filter_map(|e| e.ok())`, over a `read_dir` result.
                let names = crate::formatter::render_expr(&inner_args[0].value);
                if !names.contains("file_name()") {
                    return None;
                }
                let base = match &reader.kind {
                    ExprKind::MethodCall {
                        object: base,
                        method: m,
                        args: a,
                        ..
                    } if m == "filter_map"
                        && a.len() == 1
                        && crate::formatter::render_expr(&a[0].value).contains(".ok()") =>
                    {
                        base.as_ref()
                    }
                    _ => reader.as_ref(),
                };
                if !reads_a_dir(base) {
                    return None;
                }
                let from = expr_end(base)?;
                if from >= outer_end {
                    return None;
                }
                let ty = self.infer_expr(base);
                let span = Span {
                    offset: from,
                    length: outer_end - from,
                    ..*args_close_span
                };
                self.type_error(
                    "Rust's `read_dir` gives entries to unwrap and name; Kāra's \
                     `fs.read_dir(path)` returns the names themselves, a `Vec[String]` sorted \
                     byte-wise (library/io.md § Files): drop the adaptors after it"
                        .to_string(),
                    span,
                    TypeErrorKind::NoMethodFound,
                );
                self.error_fix_diffs.insert(
                    SpanKey::from_span(&span),
                    vec![edit(from, outer_end - from, "")],
                );
                Some(ty)
            }
            _ => None,
        }
    }

    /// The single-call spellings, once the receiver's type is known.
    pub(super) fn mend_rust_lib_method(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        span: &Span,
        args_close_span: &Span,
        obj_ty: &Type,
    ) -> Option<Type> {
        if args_close_span.length == 0 || object.span.length == 0 {
            return None;
        }
        let object_end = object.span.offset + object.span.length;
        let outer_end = args_close_span.offset + args_close_span.length;
        // `.name(` right after the receiver, so the name's place is known.
        let adjacent = |n: usize| match args.first() {
            Some(a) => a.value.span.offset == object_end + 2 + n,
            None => args_close_span.offset == object_end + 2 + n,
        };
        let (message, edits, ty) = if is_text(obj_ty) && method == "display" && args.is_empty() {
            (
                "no method 'display' on type 'String': Rust's `Path::display()` makes a path \
                 printable, and a Kāra path is already its text (library/path.md): drop the \
                 `.display()`"
                    .to_string(),
                vec![edit(object_end, outer_end - object_end, "")],
                super::expr_ops::strip_refs_for_compare(obj_ty).clone(),
            )
        } else if is_named(obj_ty, "Regex")
            && matches!(method, "find_iter" | "captures_iter")
            && args.len() == 1
            && adjacent(method.len())
        {
            let (to, item) = if method == "find_iter" {
                ("find_all", "Match")
            } else {
                ("captures_all", "Captures")
            };
            self.infer_expr(&args[0].value);
            (
                format!(
                    "no method '{method}' on type 'Regex': the `regex` crate's `{method}` is \
                     `{to}`, which returns every match as a `Vec[{item}]` (library/regex.md)"
                ),
                vec![edit(object_end + 1, method.len(), to)],
                Type::Named {
                    name: "Vec".to_string(),
                    args: vec![Type::Named {
                        name: item.to_string(),
                        args: vec![],
                    }],
                },
            )
        } else if is_named(obj_ty, "Match")
            && matches!(method, "start" | "end" | "as_str")
            && args.is_empty()
            && adjacent(method.len())
        {
            let (field, ty) = match method {
                "as_str" => ("text", Type::Str),
                m => (m, Type::Int(super::IntSize::I64)),
            };
            (
                format!(
                    "no method '{method}' on type 'Match': a `Match` is a struct, and the \
                     `regex` crate's `{method}()` is its field `{field}` (library/regex.md)"
                ),
                vec![edit(
                    object_end,
                    outer_end - object_end,
                    &format!(".{field}"),
                )],
                ty,
            )
        } else {
            return None;
        };
        let _ = span;
        let at = Span {
            offset: object_end + 1,
            length: method.len(),
            ..object.span
        };
        self.type_error(message, at, TypeErrorKind::NoMethodFound);
        self.error_fix_diffs.insert(SpanKey::from_span(&at), edits);
        Some(ty)
    }
}
