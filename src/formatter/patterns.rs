//! Pattern printing for the canonical formatter.

use crate::ast::*;
use std::fmt::Write;

use super::{escape_string, float_suffix_str};

impl super::Formatter {
    pub(super) fn format_pattern(&mut self, pat: &Pattern) {
        match &pat.kind {
            PatternKind::Wildcard => self.write_str("_"),
            PatternKind::Binding(name) => {
                let key = crate::resolver::SpanKey::from_span(&pat.span);
                if self.mut_ref_binding_spans.contains(&key) {
                    self.write_str("mut ref ");
                } else if self.ref_binding_spans.contains(&key) {
                    self.write_str("ref ");
                }
                // A unit variant through its type, `E.A` or `Self.A`
                // (B-2026-11-18-40), is a path: each segment on its own.
                if name.contains('.') {
                    let segments: Vec<String> = name.split('.').map(str::to_string).collect();
                    self.write_path(&segments)
                } else {
                    self.write_ident(name)
                }
            }
            PatternKind::Literal(lit) => self.format_literal_pattern(lit, Some(&pat.span)),
            PatternKind::RangePattern {
                start,
                end,
                inclusive,
            } => {
                if let Some(s) = start {
                    self.format_range_bound(s);
                }
                if *inclusive {
                    self.write_str("..=");
                } else {
                    self.write_str("..");
                }
                if let Some(e) = end {
                    self.format_range_bound(e);
                }
            }
            PatternKind::AtBinding {
                name,
                pattern,
                by_ref,
            } => {
                if *by_ref {
                    self.write_str("ref ");
                }
                self.write_ident(name);
                self.write_str(" @ ");
                // `x @ (1 | 2)` keeps its parentheses: unparenthesized,
                // `x @ 1 | 2` parses as `(x @ 1) | 2` and binds `x` in one
                // alternative only.
                let grouped = matches!(pattern.kind, PatternKind::Or(_));
                if grouped {
                    self.write_str("(");
                }
                self.format_pattern(pattern);
                if grouped {
                    self.write_str(")");
                }
            }
            PatternKind::Struct {
                path,
                fields,
                has_rest,
            } => {
                self.write_path(path);
                self.write_str(" { ");
                for (i, f) in fields.iter().enumerate() {
                    if i > 0 {
                        self.write_str(", ");
                    }
                    self.write_ident(&f.name);
                    if let Some(ref p) = f.pattern {
                        self.write_str(": ");
                        self.format_pattern(p);
                    }
                }
                if *has_rest {
                    if !fields.is_empty() {
                        self.write_str(", ");
                    }
                    self.write_str("..");
                }
                self.write_str(" }");
            }
            PatternKind::TupleVariant { path, patterns } => {
                self.write_path(path);
                self.write_str("(");
                for (i, p) in patterns.iter().enumerate() {
                    if i > 0 {
                        self.write_str(", ");
                    }
                    self.format_pattern(p);
                }
                self.write_str(")");
            }
            PatternKind::Tuple(patterns) => {
                self.write_str("(");
                for (i, p) in patterns.iter().enumerate() {
                    if i > 0 {
                        self.write_str(", ");
                    }
                    self.format_pattern(p);
                }
                // `(p,)` destructures a one-element tuple; `(p)` is `p`
                // (B-2026-11-05-14).
                if patterns.len() == 1 {
                    self.write_str(",");
                }
                self.write_str(")");
            }
            PatternKind::Or(alts) => {
                for (i, p) in alts.iter().enumerate() {
                    if i > 0 {
                        self.write_str(" | ");
                    }
                    self.format_pattern(p);
                }
            }
            PatternKind::Slice {
                prefix,
                rest,
                suffix,
            } => {
                self.write_str("[");
                let mut first = true;
                for p in prefix {
                    if !first {
                        self.write_str(", ");
                    }
                    self.format_pattern(p);
                    first = false;
                }
                if let Some(r) = rest {
                    if !first {
                        self.write_str(", ");
                    }
                    match r {
                        RestPattern::Ignored => self.write_str(".."),
                        RestPattern::Bound(name, mut_ref) => {
                            self.write_str(if *mut_ref { "..mut ref " } else { ".." });
                            self.write_ident(name);
                        }
                    }
                    first = false;
                }
                for p in suffix {
                    if !first {
                        self.write_str(", ");
                    }
                    self.format_pattern(p);
                    first = false;
                }
                self.write_str("]");
            }
        }
    }

    pub(super) fn format_literal_pattern(
        &mut self,
        lit: &LiteralPattern,
        span: Option<&crate::token::Span>,
    ) {
        use crate::token::Token;
        // As written, when the pattern's span is the one literal
        // (design.md § karac fmt, "Literals keep their spelling").
        let written = span.and_then(|span| {
            self.literal_text(span, |t| match (lit, t) {
                (LiteralPattern::Integer(n, sfx, _), Token::Integer(v, s)) => v == n && s == sfx,
                (LiteralPattern::Integer(n, sfx, _), Token::IntegerOutOfRange(v, s)) => {
                    *v as i128 == *n && s == sfx
                }
                (LiteralPattern::Integer(n, _, true), Token::ByteLiteral(b)) => *b as i128 == *n,
                (LiteralPattern::Float(f, sfx), Token::Float(v, s)) => v == f && s == sfx,
                (LiteralPattern::Char(c), Token::CharLiteral(v)) => v == c,
                (LiteralPattern::String(st), Token::StringLiteral(v)) => v == st,
                _ => false,
            })
        });
        if let Some(written) = written {
            self.write_str(&written);
            return;
        }
        match lit {
            LiteralPattern::Integer(n, _, true) if (0..=255).contains(n) => {
                self.write_str(&super::byte_literal(*n as u8))
            }
            LiteralPattern::Integer(n, sfx, _) => self.write_str(&super::int_literal(*n, *sfx)),
            LiteralPattern::Float(f, sfx) => {
                write!(self.output, "{f:?}").unwrap();
                if let Some(s) = sfx {
                    self.write_str(float_suffix_str(*s));
                }
            }
            LiteralPattern::Char(c) => write!(self.output, "'{}'", super::escape_char(*c)).unwrap(),
            LiteralPattern::String(s) => {
                self.write_str("\"");
                self.write_str(&escape_string(s));
                self.write_str("\"");
            }
            LiteralPattern::Bool(b) => self.write_str(if *b { "true" } else { "false" }),
        }
    }

    /// Render a range-pattern bound: a literal or a dotted const path.
    pub(super) fn format_range_bound(&mut self, bound: &RangeBound) {
        match bound {
            RangeBound::Literal(lit) => self.format_literal_pattern(lit, None),
            RangeBound::Path { segments, .. } => self.write_path(segments),
        }
    }
}
