//! Rust's closure bound (example:litesql): `fn transaction<T, F>(&self,
//! body: F) -> Result<T> where F: FnOnce(&Connection) -> Result<T>`. Its
//! names are Rust's (`FnOnce`, `FnMut`), and a parameter bounded by one must
//! be `own` to be called. A function type is a type in Kāra (design.md §
//! Function types and kinds), so the fix writes it as the parameter's own
//! (`body: own OnceFn(&Connection) -> Result<T>`, whose Rust spellings the
//! next pass mends) and deletes the generic parameter and the predicate.
//! Kāra's own bounds (`F: MutFn(..)`, `F: OnceFn(..)`, `F: Fn(..)`) are left
//! as written.

use crate::ast::{Param, TypeKind};
use crate::resolver::{SpanKey, TextEdit};
use crate::token::Token;

/// One function-type bound of a where clause, by token index: the
/// predicate's first token (the parameter's name), the bound's first token
/// (`FnOnce`), and the token after the bound.
pub(crate) struct FnBound {
    pub param: String,
    pub kind: &'static str,
    pub pred_from: usize,
    pub ty_from: usize,
    pub to: usize,
}

impl super::Parser {
    /// Kāra's kind for the Rust function-trait bound the current token
    /// begins (`FnOnce(` is `OnceFn`), or `None`. `Fn(..)` is spelled the
    /// same in both languages and is a bound Kāra reads.
    pub(crate) fn fn_type_bound_kind(&self) -> Option<&'static str> {
        let kind = match self.peek_token_ref() {
            Token::Identifier { name, raw: false } => match name.as_str() {
                "FnMut" => "MutFn",
                "FnOnce" => "OnceFn",
                _ => return None,
            },
            _ => return None,
        };
        matches!(self.peek_token_ref_at(1), Token::LeftParen).then_some(kind)
    }

    /// Moves each bound onto the one parameter whose type is its generic
    /// parameter, when the signature names that parameter nowhere else.
    pub(crate) fn move_rust_fn_bounds(
        &mut self,
        bounds: Vec<FnBound>,
        generics: (usize, usize),
        params: &[Param],
        where_clause: (usize, usize),
    ) {
        for b in bounds {
            let span = |p: &Self, i: usize| p.tokens[i].span;
            let pred_start = span(self, b.pred_from);
            let last = span(self, b.to - 1);
            let pred = crate::token::Span {
                length: last.offset + last.length - pred_start.offset,
                ..pred_start
            };
            let written = match &self.tokens[b.ty_from].token {
                Token::Identifier { name, .. } => name.clone(),
                _ => b.kind.to_string(),
            };
            let message = format!(
                "`{}: {written}(..)` is Rust's closure bound -- Kāra's kind is `{}`, and the \
                 parameter's type is the function type itself, `own {}(..) -> R`, with no \
                 generic parameter",
                b.param, b.kind, b.kind
            );
            let edits = self.rust_fn_bound_edits(&b, generics, params, where_clause);
            self.error_at(&message, pred);
            let Some(edits) = edits else { continue };
            // The bound's own Rust spellings are mended where the fix moves
            // them, on the next pass; their edits here would overlap its
            // deletion of the predicate.
            let (from, to) = (pred.offset, pred.offset + pred.length);
            let inside = |e: &TextEdit| e.offset >= from && e.offset < to;
            self.fix_edits.retain(|_, e| !inside(e));
            self.fix_diffs.retain(|_, es| !es.iter().any(inside));
            self.fix_diffs.insert(SpanKey::from_span(&pred), edits);
        }
    }

    fn rust_fn_bound_edits(
        &self,
        b: &FnBound,
        (gen_from, gen_to): (usize, usize),
        params: &[Param],
        (where_from, where_to): (usize, usize),
    ) -> Option<Vec<TextEdit>> {
        let tok = |i: usize| self.tokens.get(i).map(|t| &t.token);
        let is_name =
            |i: usize| matches!(tok(i), Some(Token::Identifier { name, .. }) if *name == b.param);
        // The one parameter of type `F`.
        let mut typed = params.iter().filter(|p| match &p.ty.kind {
            TypeKind::Path(path) => {
                path.segments.len() == 1
                    && path.segments[0] == b.param
                    && path.generic_args.is_none()
            }
            _ => false,
        });
        let param = typed.next()?;
        if typed.next().is_some() {
            return None;
        }
        // `F` in the generic list, and nowhere else in the signature but
        // that parameter's type.
        let g = (gen_from + 1..gen_to.saturating_sub(1)).find(|&i| {
            is_name(i)
                && matches!(tok(i - 1), Some(Token::LeftBracket | Token::Comma))
                && matches!(tok(i + 1), Some(Token::Comma | Token::RightBracket))
        })?;
        if (gen_to..where_from).filter(|&i| is_name(i)).count() != 1 {
            return None;
        }
        let mut edits = Vec::new();
        let at = |i: usize| self.tokens[i].span;
        let end = |i: usize| at(i).offset + at(i).length;
        // The generic parameter, with its separator; the brackets too when
        // it is the only one.
        if matches!(tok(g - 1), Some(Token::LeftBracket))
            && matches!(tok(g + 1), Some(Token::RightBracket))
        {
            edits.push(TextEdit {
                offset: at(g - 1).offset,
                length: end(g + 1) - at(g - 1).offset,
                replacement: String::new(),
            });
        } else if matches!(tok(g + 1), Some(Token::Comma)) {
            edits.push(TextEdit {
                offset: at(g).offset,
                length: at(g + 2).offset - at(g).offset,
                replacement: String::new(),
            });
        } else {
            edits.push(TextEdit {
                offset: at(g - 1).offset,
                length: end(g) - at(g - 1).offset,
                replacement: String::new(),
            });
        }
        // The parameter's type: the bound, as Kāra's kind.
        let rest_from = at(b.ty_from + 1).offset;
        let rest = self
            .source_at(rest_from, end(b.to - 1) - rest_from)?
            .to_string();
        edits.push(TextEdit {
            offset: param.ty.span.offset,
            length: param.ty.span.length,
            replacement: format!("own {}{rest}", b.kind),
        });
        // The predicate: the whole `where` clause when it is the only one.
        // (with or without the trailing comma rustfmt writes).
        let only = b.pred_from == where_from + 1
            && (b.to == where_to
                || (b.to + 1 == where_to && matches!(tok(b.to), Some(Token::Comma))));
        if only {
            let before = end(where_from - 1);
            edits.push(TextEdit {
                offset: before,
                length: at(where_to).offset - before,
                replacement: " ".to_string(),
            });
        } else if matches!(tok(b.to), Some(Token::Comma)) {
            edits.push(TextEdit {
                offset: at(b.pred_from).offset,
                length: at(b.to + 1).offset - at(b.pred_from).offset,
                replacement: String::new(),
            });
        } else {
            edits.push(TextEdit {
                offset: end(b.pred_from - 2),
                length: end(b.to - 1) - end(b.pred_from - 2),
                replacement: String::new(),
            });
        }
        Some(edits)
    }
}
