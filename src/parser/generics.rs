//! Generics, trait bounds, `where`/`requires`/`ensures` clauses,
//! generic-type-args, and the struct body grammar.
//!
//! Houses `parse_optional_generic_params` / `parse_generic_params`
//! (the `[T, const N: i64, with E]` form), `parse_trait_bound`
//! (the `T: Trait + 'a`-style bound recognizer),
//! `parse_optional_where_clause` (the trailing `where` clause for
//! item signatures), `parse_requires_clauses` /
//! `parse_ensures_clauses` (Hoare-style pre/post conditions),
//! `parse_struct_body` (struct fields + invariants), and
//! `parse_generic_type_args` (the call-site `[T1, T2, …]` shape).
//!
//! Lives in a sibling `impl super::Parser` block.

use crate::ast::*;
use crate::lexer::IdentClass;
use crate::token::Token;

impl super::Parser {
    pub(crate) fn parse_optional_generic_params(&mut self) -> Option<GenericParams> {
        // `struct Bx<T>`, `impl<T>`: Rust's spelling of a declaration's
        // generic parameters. Named with the bracket edit, and the tokens
        // rewritten so the list parses as `[T]` (B-2026-11-04-6).
        if self.check(&Token::LessThan) {
            let name = match self.pos.checked_sub(1).map(|i| &self.tokens[i].token) {
                Some(Token::Identifier { name, .. }) => name.clone(),
                Some(Token::Impl) => "impl".to_string(),
                _ => String::new(),
            };
            if !name.is_empty() {
                self.angle_generic_list(&name, "parameters");
            }
        }
        if !self.check(&Token::LeftBracket) {
            return None;
        }
        self.parse_generic_params()
    }

    /// Rust lifetimes in a bracketed list, the current token being its `[`
    /// (`fn f['a](..)`, `Parser['a]`, `impl['a, T]` after the `<..>`
    /// rewrite): Kāra has none, a borrow being checked without one. Reported
    /// once, at the first, with the edits that delete each lifetime and its
    /// separator, or the whole list when it holds nothing else; the tokens
    /// go too, so the list parses without them (B-2026-11-14-25).
    /// Returns whether the whole list went.
    pub(crate) fn drop_lifetime_entries(&mut self) -> bool {
        let open = self.pos;
        if !matches!(
            self.tokens.get(open).map(|t| &t.token),
            Some(Token::LeftBracket)
        ) {
            return false;
        }
        let mut depth = 0usize;
        let mut entries: Vec<(usize, usize)> = Vec::new();
        let mut entry_start = open + 1;
        let mut close = None;
        for (i, t) in self.tokens.iter().enumerate().skip(open) {
            match t.token {
                Token::LeftBracket | Token::LeftParen => depth += 1,
                Token::RightBracket | Token::RightParen => {
                    depth -= 1;
                    if depth == 0 {
                        entries.push((entry_start, i));
                        close = Some(i);
                        break;
                    }
                }
                Token::Comma if depth == 1 => {
                    entries.push((entry_start, i));
                    entry_start = i + 1;
                }
                Token::EOF | Token::LeftBrace | Token::RightBrace | Token::Semicolon => {
                    return false;
                }
                _ => {}
            }
        }
        let Some(close) = close else {
            return false;
        };
        // A trailing comma leaves an empty last entry.
        entries.retain(|(s, e)| e > s);
        fn is_lifetime(tokens: &[crate::token::SpannedToken], (s, e): (usize, usize)) -> bool {
            matches!(tokens[s].token, Token::Label(_))
                && tokens[s + 1..e]
                    .iter()
                    .all(|t| matches!(t.token, Token::Label(_) | Token::Colon | Token::Plus))
        }
        let lifetimes: Vec<usize> = (0..entries.len())
            .filter(|&k| is_lifetime(&self.tokens, entries[k]))
            .collect();
        let Some(&first) = lifetimes.first() else {
            return false;
        };
        let at = self.tokens[entries[first].0].span;
        self.error_at(
            "`'a` is a Rust lifetime: Kāra has none (a borrow is checked without one), \
             so it goes",
            at,
        );
        let offset = |p: &Self, i: usize| p.tokens[i].span.offset;
        let end_of = |p: &Self, i: usize| p.tokens[i].span.offset + p.tokens[i].span.length;
        // Token ranges to delete, as [from, to).
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        let mut edits = Vec::new();
        let all = lifetimes.len() == entries.len();
        if all {
            ranges.push((open, close + 1));
            edits.push(crate::resolver::TextEdit {
                offset: offset(self, open),
                length: end_of(self, close) - offset(self, open),
                replacement: String::new(),
            });
        } else {
            // The lifetimes that end the list go with the comma before them;
            // any other goes with the comma after it.
            let mut tail = entries.len();
            while tail > 0 && is_lifetime(&self.tokens, entries[tail - 1]) {
                tail -= 1;
            }
            for &k in lifetimes.iter().filter(|&&k| k < tail) {
                let (s, e) = entries[k];
                ranges.push((s, e + 1));
                edits.push(crate::resolver::TextEdit {
                    offset: offset(self, s),
                    length: offset(self, e + 1) - offset(self, s),
                    replacement: String::new(),
                });
            }
            if tail < entries.len() {
                let from = entries[tail].0 - 1;
                let to = entries[entries.len() - 1].1;
                ranges.push((from, to));
                edits.push(crate::resolver::TextEdit {
                    offset: offset(self, from),
                    length: end_of(self, to - 1) - offset(self, from),
                    replacement: String::new(),
                });
            }
        }
        self.fix_diffs
            .insert(crate::resolver::SpanKey::from_span(&at), edits);
        ranges.sort();
        for (from, to) in ranges.into_iter().rev() {
            self.tokens.drain(from..to);
        }
        all
    }

    pub(crate) fn parse_generic_params(&mut self) -> Option<GenericParams> {
        let start = self.current_span();
        if self.drop_lifetime_entries() {
            return Some(GenericParams {
                params: Vec::new(),
                effect_params: Vec::new(),
                span: start,
            });
        }
        self.expect(&Token::LeftBracket)?;

        let mut params = Vec::new();
        let mut effect_params: Vec<EffectParam> = Vec::new();
        // Per design.md (line 4858): type params come first, then `with`
        // introduces effect-variable params. Once we've seen `with`, every
        // subsequent comma-separated identifier is an effect variable —
        // both the `[with E, F]` and `[with E, with F]` spellings are
        // accepted. Phase 6 slice 8ac (design.md line 736) adds the
        // type-param-style `E: Effect` form: a generic-param with a
        // leading `Effect`-bound is reclassified into `effect_params`
        // and may appear at any position in the list (not gated on the
        // sticky `with` mode). The two spellings are equivalent —
        // `[T, E: Effect]` and `[T, with E]` produce the same AST shape
        // modulo the `bounds: vec![Effect]` marker, which downstream
        // phases can consult for future granularity.
        let mut in_effect_params = false;
        loop {
            if self.check(&Token::RightBracket) {
                break;
            }
            // `with E[, F]` — `with` enters effect-vars mode (sticky).
            // A type parameter is never named `with` (PascalCase), so the
            // word starts the effect params unless it ends the entry.
            if self.at_kw("with")
                && !matches!(
                    self.peek_token_ref_at(1),
                    Token::Comma | Token::RightBracket | Token::Colon
                )
            {
                self.advance();
                in_effect_params = true;
            }
            // Optional leading variance marker — `+T` / `-T` / `=T`
            // (syntax.md §6.4 VARIANCE_MARKER; design.md § Variance).
            // Parsed up front for *every* param alternative so a marker
            // on a const / shape-variadic / effect param gets a focused
            // rejection below instead of a generic parse error; the
            // grammar attaches markers to type parameters only.
            let (variance, variance_span) = match self.peek_token_ref() {
                Token::Plus => {
                    let s = self.current_span();
                    self.advance();
                    (Variance::Covariant, Some(s))
                }
                Token::Minus => {
                    let s = self.current_span();
                    self.advance();
                    (Variance::Contravariant, Some(s))
                }
                Token::Equal => {
                    let s = self.current_span();
                    self.advance();
                    (Variance::Invariant, Some(s))
                }
                _ => (Variance::Invariant, None),
            };
            if variance_span.is_some()
                && (in_effect_params || self.check(&Token::DotDotDot) || self.check(&Token::Const))
            {
                self.error(
                    "variance markers (`+`/`-`/`=`) apply only to type parameters — const, \
                     shape-variadic, and effect parameters have no variance; remove the marker",
                );
                return None;
            }
            if in_effect_params {
                let ep_start = self.current_span();
                let name = self.expect_identifier()?;
                effect_params.push(EffectParam {
                    name,
                    bounds: Vec::new(),
                    span: self.span_from(&ep_start),
                });
                // `with E: no writes(R)` bounds an effect variable, a deferred
                // feature: say so rather than "Expected `]`, found `:`"
                // (B-2026-11-25-71).
                if self.check(&Token::Colon) {
                    self.error(
                        "an effect-variable bound (`with E: no writes(R)`) is deferred \
                         (docs/deferred.md § Effect Variable Bounds (`with E: no writes(R)`)) \
                         and not in 0.8; declare `with E` alone",
                    );
                    return None;
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
                continue;
            }
            let pstart = self.current_span();
            // `...S` — shape-variadic param (syntax.md § GENERIC_PARAM):
            // binds a full dim list (Shape kind). Bounds are not legal on
            // a variadic shape param at v1; the name follows the same
            // Type-class convention as type params.
            if self.check(&Token::DotDotDot) {
                self.advance();
                let name = self.expect_identifier()?;
                let pname_span = self.span_from(&pstart);
                self.check_ident_class(
                    &name,
                    IdentClass::Type,
                    "shape-variadic generic parameter",
                    pname_span,
                );
                params.push(GenericParam {
                    name,
                    bounds: Vec::new(),
                    is_const: false,
                    const_type: None,
                    variance: Variance::Invariant,
                    variance_span: None,
                    is_variadic_shape: true,
                    default: None,
                    span: self.span_from(&pstart),
                });
                if !self.eat(&Token::Comma) {
                    break;
                }
                continue;
            }
            // Check for const generic: `const N: Type`
            if self.check(&Token::Const) {
                self.advance();
                let name = self.expect_identifier()?;
                let pname_span = self.span_from(&pstart);
                // A const generic parameter is Const class, every letter
                // uppercase, as a `const` item is (design.md §3 CN-3,
                // CN-7; §8 Const generic parameters): `const ROWS: i64`.
                // A one-letter `N` is Const class too (CN-7, B-2026-11-18-24).
                let one_letter = name.len() == 1 && name.chars().all(|c| c.is_ascii_alphabetic());
                if one_letter && name.chars().all(|c| c.is_ascii_lowercase()) {
                    let upper = name.to_ascii_uppercase();
                    self.errors.push(super::ParseError {
                        kind: super::ParseErrorKind::Syntax,
                        message: format!(
                            "`{name}` is Value-class but const generic parameter names must be \
                             Const-class (SCREAMING_SNAKE_CASE, or one uppercase letter, CN-7); \
                             consider renaming to `{upper}`"
                        ),
                        span: pname_span,
                    });
                } else if !one_letter {
                    self.check_ident_class(
                        &name,
                        IdentClass::Const,
                        "const generic parameter",
                        pname_span,
                    );
                }
                self.expect(&Token::Colon)?;
                let ty = self.parse_type()?;
                params.push(GenericParam {
                    name,
                    bounds: Vec::new(),
                    is_const: true,
                    const_type: Some(ty),
                    variance: Variance::Invariant,
                    variance_span: None,
                    is_variadic_shape: false,
                    default: None,
                    span: self.span_from(&pstart),
                });
            } else {
                let name = self.expect_identifier()?;
                let pname_span = self.span_from(&pstart);
                self.check_ident_class(
                    &name,
                    IdentClass::Type,
                    "generic type parameter",
                    pname_span,
                );
                let mut bounds = Vec::new();
                if self.eat(&Token::Colon) {
                    loop {
                        let bound = self.parse_trait_bound()?;
                        bounds.push(bound);
                        if !self.eat(&Token::Plus) {
                            break;
                        }
                    }
                }
                // `Rhs = Self` (design.md § Default generic arguments).
                let default = if self.check(&Token::Equal) {
                    let dstart = self.current_span();
                    self.advance();
                    let ty = self.parse_type()?;
                    if !self.generic_defaults_ok {
                        self.error_at(
                            "a default generic argument (`T = Type`) is allowed on the type \
                             parameters of a trait, struct or enum only: a function's generic \
                             parameters take no defaults (design.md § Default generic \
                             arguments)",
                            self.span_from(&dstart),
                        );
                    }
                    Some(ty)
                } else {
                    if self.generic_defaults_ok
                        && params.iter().any(|p: &GenericParam| p.default.is_some())
                    {
                        self.error_at(
                            "a generic parameter without a default cannot follow one with a \
                             default (design.md § Default generic arguments)",
                            pname_span,
                        );
                    }
                    None
                };
                // Slice 8ac (phase 6 line 26): a bound list whose first
                // entry is the bare `Effect` trait reclassifies the
                // generic-param into an effect-parameter. The check is
                // purely structural — `Effect` is a built-in marker
                // recognised at parse time, not resolved through scope;
                // `Effect[args]` and multi-segment paths fall through
                // to the type-param arm. Bounds beyond the leading
                // `Effect` (e.g. `Effect + Foo`) are preserved on the
                // AST node for future granularity (design.md line 3150
                // reserves `with E: no writes(R)`-style constraints for
                // Phase 7); v1 ignores them at the effect-checker layer.
                let is_effect_bounded = bounds
                    .first()
                    .map(|b| b.path.len() == 1 && b.path[0] == "Effect" && b.generic_args.is_none())
                    .unwrap_or(false);
                if is_effect_bounded {
                    if variance_span.is_some() {
                        // `+E: Effect` — the bound reclassifies the param
                        // as an effect variable, which has no variance.
                        self.error(
                            "variance markers (`+`/`-`/`=`) apply only to type parameters — \
                             const, shape-variadic, and effect parameters have no variance; \
                             remove the marker",
                        );
                        return None;
                    }
                    effect_params.push(EffectParam {
                        name,
                        bounds,
                        span: self.span_from(&pstart),
                    });
                } else {
                    params.push(GenericParam {
                        name,
                        bounds,
                        is_const: false,
                        const_type: None,
                        variance,
                        variance_span,
                        is_variadic_shape: false,
                        default,
                        span: self.span_from(&pstart),
                    });
                }
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RightBracket)?;

        Some(GenericParams {
            params,
            effect_params,
            span: self.span_from(&start),
        })
    }

    pub(crate) fn parse_trait_bound(&mut self) -> Option<TraitBound> {
        let start = self.current_span();
        // `Fn(...) -> R`, `MutFn(...)`, `OnceFn(...)`: a function-trait
        // bound, parsed as the function type it names.
        if let Token::Identifier { name, .. } = self.peek_token_ref() {
            if matches!(name.as_str(), "Fn" | "MutFn" | "OnceFn")
                && *self.peek_token_ref_at(1) == Token::LeftParen
            {
                let name = name.to_string();
                let sig = self.parse_type()?;
                return Some(TraitBound {
                    path: vec![name],
                    generic_args: None,
                    assoc_bindings: Vec::new(),
                    fn_sig: Some(Box::new(sig)),
                    span: self.span_from(&start),
                });
            }
        }
        let path = self.parse_path_segments()?;
        // A trait bound's bracket list is the ONE position where `IDENT =
        // TYPE` is an associated-type binding rather than a positional type
        // argument (B-2026-08-21-9). Enable it for exactly this list and drain
        // whatever the shared arg parser collected; the saved/restored pair
        // keeps a nested bound (a supertrait list, a projection bound) from
        // inheriting or clobbering an outer one's bindings.
        let saved_allowed = self.assoc_bindings_allowed;
        let saved_pending = std::mem::take(&mut self.pending_assoc_bindings);
        let generic_args = if self.check(&Token::LeftBracket) {
            self.assoc_bindings_allowed = true;
            let args = self.parse_generic_type_args();
            self.assoc_bindings_allowed = saved_allowed;
            Some(args?)
        } else {
            None
        };
        let assoc_bindings = std::mem::replace(&mut self.pending_assoc_bindings, saved_pending);
        self.assoc_bindings_allowed = saved_allowed;
        Some(TraitBound {
            path,
            generic_args,
            assoc_bindings,
            fn_sig: None,
            span: self.span_from(&start),
        })
    }

    pub(crate) fn parse_optional_where_clause(&mut self) -> Option<WhereClause> {
        if !self.eat_kw("where") {
            return None;
        }
        let start = self.current_span();
        let mut constraints = Vec::new();

        loop {
            // Stop at body opener or end-of-item markers
            if self.check(&Token::LeftBrace) || self.check(&Token::Semicolon) || self.is_at_end() {
                break;
            }
            let cstart = self.current_span();
            let saved = self.pos;
            // `Self.Item: Ord` on a trait method (iterators.md's `min` /
            // `max`, B-2026-10-21-61) bounds a projection of `Self`.
            // `Self: Clone` on a trait's default method (iterators.md's
            // `cycle`, B-2026-11-17-97) bounds the implementing type for
            // that one method.
            let type_name = if self.check(&Token::SelfType)
                && matches!(self.peek_token_ref_at(1), Token::Dot | Token::Colon)
            {
                self.advance();
                "Self".to_string()
            } else {
                match self.expect_identifier() {
                    Some(name) => name,
                    None => break,
                }
            };

            // Check for projection-based constraints: `T.Assoc[...]` either
            // followed by `=` (associated type equality) or `:` (projection
            // bound, GAT slice 8a — `F.Mapped[i64]: FromIterator[i64]`).
            if self.eat(&Token::Dot) {
                let assoc_name = self.expect_identifier()?;
                let projection_generic_args = if self.check(&Token::LeftBracket) {
                    Some(self.parse_generic_type_args()?)
                } else {
                    None
                };
                if self.eat(&Token::Equal) {
                    if projection_generic_args.is_some() {
                        // `T.Assoc[args] = Type` is not a supported surface
                        // (associated-type-equality binds non-generic
                        // assocs); diagnose and skip.
                        self.error(
                            "associated-type equality (`T.Assoc = Type`) does not \
                             accept generic args on the LHS; use a projection bound \
                             (`T.Assoc[...]: Trait`) instead",
                        );
                        return None;
                    }
                    let ty = self.parse_type()?;
                    constraints.push(WhereConstraint::AssocTypeEq {
                        type_name,
                        assoc_name,
                        ty,
                        span: self.span_from(&cstart),
                        trait_name: None,
                    });
                } else if self.eat(&Token::Colon) {
                    // `T.Assoc[...]: Trait + ...` — projection bound.
                    let projection = TypeExpr {
                        kind: TypeKind::Path(PathExpr {
                            segments: vec![type_name, assoc_name],
                            generic_args: projection_generic_args,
                            effect_args: None,
                            span: self.span_from(&cstart),
                        }),
                        span: self.span_from(&cstart),
                    };
                    let mut bounds = Vec::new();
                    while let Some(bound) = self.parse_trait_bound() {
                        bounds.push(bound);
                        if !self.eat(&Token::Plus) {
                            break;
                        }
                    }
                    constraints.push(WhereConstraint::ProjectionBound {
                        projection,
                        bounds,
                        span: self.span_from(&cstart),
                    });
                } else {
                    self.error(
                        "expected `=` or `:` after associated-type projection \
                         in where clause",
                    );
                    return None;
                }
            } else if self.eat(&Token::Colon) {
                // Rust's `F: FnOnce(&C) -> R`, with Rust's names: parsed
                // as the function type and recorded, so the function's own
                // parse can move it onto the parameter as its type
                // (`rust_closure_bound`). Kāra's `F: OnceFn(..)` is a bound,
                // read below.
                if let Some(kind) = self.fn_type_bound_kind() {
                    let from = self.pos;
                    if self.parse_type().is_some() {
                        self.rust_fn_bounds
                            .push(super::rust_closure_bound::FnBound {
                                param: type_name.clone(),
                                kind,
                                pred_from: saved,
                                ty_from: from,
                                to: self.pos,
                            });
                        constraints.push(WhereConstraint::TypeBound {
                            type_name,
                            bounds: Vec::new(),
                            span: self.span_from(&cstart),
                        });
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                        continue;
                    }
                }
                let mut bounds = Vec::new();
                while let Some(bound) = self.parse_trait_bound() {
                    bounds.push(bound);
                    if !self.eat(&Token::Plus) {
                        break;
                    }
                }
                constraints.push(WhereConstraint::TypeBound {
                    type_name,
                    bounds,
                    span: self.span_from(&cstart),
                });
            } else {
                // Const-predicate fall-through: backtrack to the saved
                // position and parse the constraint as a const expression
                // (e.g. `where N >= 0`, `where M < 4096`). Slice 1 parses;
                // slice 2's evaluator + slice 3's discharge engine consume.
                self.pos = saved;
                let expr = self.parse_expression()?;
                constraints.push(WhereConstraint::ConstPredicate {
                    expr,
                    span: self.span_from(&cstart),
                });
            }

            if !self.eat(&Token::Comma) {
                break;
            }
        }

        Some(WhereClause {
            constraints,
            span: self.span_from(&start),
        })
    }

    // ── Contracts ─────────────────────────────────────────────────

    pub(crate) fn parse_requires_clauses(&mut self) -> Vec<Expr> {
        let mut clauses = Vec::new();
        while self.at_kw("requires") {
            self.advance();
            if let Some(expr) = self.parse_expression() {
                clauses.push(expr);
            }
        }
        clauses
    }

    pub(crate) fn parse_ensures_clauses(&mut self) -> Vec<EnsuresClause> {
        let mut clauses = Vec::new();
        while self.at_kw("ensures") {
            self.advance();
            let start = self.current_span();
            // Result-binding syntax. Two accepted forms:
            //   `ensures(result) <postcond>` — the design syntax (design.md
            //     § Contracts). Recognized by `( IDENT )` immediately after
            //     `ensures` that is NOT followed by `{` (which would mean the
            //     parens are just grouping a bare-bool predicate before the
            //     function body block).
            //   `ensures |result| <postcond>` — closure-style pipes.
            let param = if self.peek_token_ref() == &Token::LeftParen
                && matches!(self.peek_token_ref_at(1), Token::Identifier { .. })
                && self.peek_token_ref_at(2) == &Token::RightParen
                && self.peek_token_at(3) != Token::LeftBrace
            {
                self.eat(&Token::LeftParen);
                let name = self.expect_identifier();
                self.expect(&Token::RightParen);
                name
            } else if self.eat(&Token::Pipe) {
                let name = self.expect_identifier();
                self.expect(&Token::Pipe);
                name
            } else {
                None
            };
            if let Some(body) = self.parse_expression() {
                clauses.push(EnsuresClause {
                    param,
                    body,
                    span: self.span_from(&start),
                });
            }
        }
        clauses
    }

    /// Whether the current token, first on its line, begins an item (`fn`,
    /// `struct`, `enum`, `trait`, `impl`, `const`, `extern`, with or without
    /// `pub` or `shared` before it): inside a field list that is never a
    /// field, so the list's `}` is missing (B-2026-10-29-17).
    pub(crate) fn at_next_item(&self) -> bool {
        let first_on_line = self
            .pos
            .checked_sub(1)
            .is_none_or(|prev| self.tokens[prev].span.line < self.current_span().line);
        let mut at = 0;
        if matches!(self.peek_token_ref(), Token::Pub)
            || matches!(self.peek_token_ref(), Token::Identifier { name, .. } if name == "shared")
        {
            at = 1;
        }
        first_on_line
            && match self.peek_token_ref_at(at) {
                Token::Impl => !self.at_kw_at(at + 1, "invariant"),
                Token::Fn | Token::Struct | Token::Enum | Token::Trait | Token::Const => {
                    matches!(self.peek_token_ref_at(at + 1), Token::Identifier { .. })
                }
                Token::Extern => true,
                _ => false,
            }
    }

    pub(crate) fn parse_struct_body(&mut self) -> Option<(Vec<StructField>, Vec<Expr>, Vec<Expr>)> {
        let mut fields = Vec::new();
        let mut invariants = Vec::new();
        let mut impl_invariants = Vec::new();

        while !self.check(&Token::RightBrace) && !self.is_at_end() {
            self.collect_leading_doc_comments();
            // The next item, its `}` missing: the caller reports it.
            if self.at_next_item() {
                break;
            }
            // `impl invariant <expr>` — checked at *every* method exit (pub
            // and private), unlike the plain `invariant` form below
            // (design.md § Contracts — `impl invariant`).
            if self.check(&Token::Impl) && self.at_kw_at(1, "invariant") {
                self.advance(); // impl
                self.advance(); // invariant
                let _ = self.take_pending_doc();
                if let Some(expr) = self.parse_expression() {
                    impl_invariants.push(expr);
                }
                continue;
            }
            // Check for invariant
            // `invariant` is contextual: `invariant: i64` is a field.
            if self.at_kw("invariant") && self.peek_token_ref_at(1) != &Token::Colon {
                self.advance();
                // Doc comments don't attach to invariants — drop any
                // accumulated text so it doesn't bleed into the next field.
                let _ = self.take_pending_doc();
                if let Some(expr) = self.parse_expression() {
                    invariants.push(expr);
                }
                // Optional trailing comma/semicolon after invariant — not required
                continue;
            }

            // Otherwise, parse a struct field
            let start = self.current_span();
            let attributes = self.parse_attributes();
            self.recover_marker_as_field_name();
            self.mend_c_field();
            let is_pub = self.eat_pub();
            let is_private = !is_pub && self.eat(&Token::Private);
            let mut_keyword_span = if self.check(&Token::Mut) {
                let s = self.current_span();
                self.advance();
                Some(s)
            } else {
                None
            };
            let is_mut = mut_keyword_span.is_some();
            // Field-modifier `weak` per design.md § Shared Types — Weak
            // references. `mut weak field: T` and `weak field: T` are
            // both legal; the modifier wraps the parsed field type in
            // `TypeKind::Weak`. This is sugar — the type-position form
            // `field: weak T` is also accepted via `parse_type`.
            let weak_modifier_span = if self.at_kw("weak")
                && matches!(self.peek_token_ref_at(1), Token::Identifier { .. })
            {
                let span = self.current_span();
                self.advance();
                Some(span)
            } else {
                None
            };
            let name_token_span = self.current_span();
            let name = self.expect_identifier()?;
            let name_span_from_start = self.span_from(&start);
            self.check_ident_class(
                &name,
                IdentClass::Value,
                "struct field",
                name_span_from_start,
            );
            let name_end = self.tokens[self.pos.saturating_sub(1)].span;
            self.mend_go_missing_colon(name_end, "struct field");
            self.expect(&Token::Colon)?;
            let inner_ty = self.parse_type()?;
            let ty = if let Some(span) = weak_modifier_span {
                TypeExpr {
                    kind: TypeKind::Weak(Box::new(inner_ty)),
                    span,
                }
            } else {
                inner_ty
            };
            let doc_comment = self.take_pending_doc();
            fields.push(StructField {
                span: self.span_from(&start),
                attributes,
                doc_comment,
                is_pub,
                is_private,
                is_mut,
                mut_keyword_span,
                name,
                name_span: name_token_span,
                ty,
            });
            self.mend_field_semicolon();
            if !self.eat(&Token::Comma) {
                break;
            }
        }

        Some((fields, invariants, impl_invariants))
    }

    pub(crate) fn parse_generic_type_args(&mut self) -> Option<Vec<GenericArg>> {
        // Only the list a type path opens may end in an effect argument; a
        // list nested inside one (a trait bound's) clears the flag here.
        let effect_args_allowed = std::mem::replace(&mut self.effect_args_allowed, false);
        if self.drop_lifetime_entries() {
            self.effect_args_allowed = effect_args_allowed;
            return Some(Vec::new());
        }
        self.expect(&Token::LeftBracket)?;
        let mut args = Vec::new();
        loop {
            if self.check(&Token::RightBracket) {
                break;
            }
            // Inline associated-type binding — `Src[Item = i64]`. Only in a
            // trait bound (the flag), and only for `IDENT =`: a positional
            // arg may also be a bare identifier (`Vec[T]`), so the `=` two
            // tokens ahead is what disambiguates. B-2026-08-21-9.
            if self.assoc_bindings_allowed
                && matches!(self.peek_token_ref(), Token::Identifier { .. })
                && matches!(
                    self.tokens.get(self.pos + 1).map(|t| &t.token),
                    Some(Token::Equal)
                )
            {
                let bstart = self.current_span();
                let name = self.expect_identifier()?;
                self.expect(&Token::Equal)?;
                // The binding's own type is an ORDINARY type: clear the flag
                // so `Src[Item = Vec[X = Y]]` rejects the inner form. The
                // nested-`impl Trait` block goes on for the same reason it
                // does on a positional arg below — `Src[Item = impl Foo]` is
                // an `impl Trait` in a nested generic-argument position and
                // gets the same v1 rejection (B-2026-08-22-4).
                let saved = self.assoc_bindings_allowed;
                self.assoc_bindings_allowed = false;
                self.push_impl_trait_block(crate::parser::ImplTraitBlockReason::NestedGenericArg);
                let ty = self.parse_type();
                self.pop_impl_trait_block();
                self.assoc_bindings_allowed = saved;
                self.pending_assoc_bindings.push(crate::ast::AssocBinding {
                    name,
                    ty: ty?,
                    span: self.span_from(&bstart),
                });
                if !self.eat(&Token::Comma) {
                    break;
                }
                continue;
            }
            // `S[with E]`, `S[T, with writes(R) sends(N)]`: a type's effect
            // argument, last, as one clause running to the `]` (design.md
            // § Effect variables). It names no type, so it leaves the list
            // for `PathExpr::effect_args`; only a type path takes one.
            if self.at_kw("with") {
                let at = self.current_span();
                // `Pool[T, E, with ()]`: the spelled empty set, as on a
                // function type, so a pool whose factory performs nothing
                // can say so (B-2026-12-05-9).
                let list = if self.at_empty_effect_clause() {
                    self.advance(); // with
                    self.advance(); // (
                    self.advance(); // )
                    EffectList {
                        items: Vec::new(),
                        span: self.span_from(&at),
                    }
                } else {
                    let vars = self.current_effect_vars().to_vec();
                    self.parse_effect_list(&vars, false)?
                };
                if effect_args_allowed {
                    self.pending_effect_args = Some(list);
                } else {
                    self.error_at(
                        "an effect argument (`with ...`) is written on a type, such as \
                         `EventBus[with E]`, not in this bracket list",
                        at,
                    );
                }
                break;
            }
            // Rust's array type as a generic argument, `Vec[[i64; 2]]`: no
            // shape literal holds a `;`, so the bracket is read as a type,
            // whose parser reports `[T; N]` with the `Array[T, N]` fix
            // (kata 1072; before, the shape parser stopped at the `;` and
            // karac fix inserted another).
            if self.bracket_holds_semicolon() {
                args.push(GenericArg::Type(self.parse_type()?));
                if !self.eat(&Token::Comma) {
                    break;
                }
                continue;
            }
            // Shape literal args: a `[` starting a generic argument is a
            // SHAPE_LIT (`Tensor[f64, [3, 4, ?]]`) — no other generic-arg
            // form begins with `[` (syntax.md § GENERIC_ARG). Dims are
            // const expressions, `?` dynamic-dim markers, or `...IDENT`
            // variadic splices; shape literals do not nest.
            if self.check(&Token::LeftBracket) {
                let lit = self.parse_shape_literal()?;
                args.push(GenericArg::Shape(lit));
                if !self.eat(&Token::Comma) {
                    break;
                }
                continue;
            }
            // Const expression args: integer literals, negative integers, bool literals,
            // character literals, and `Identifier OP ...` shapes (e.g. `Array[T, N + 1]`)
            // where the operator following the identifier disambiguates a const-arg
            // expression from a type-arg. Plain `Identifier` (no trailing op)
            // continues to parse as a type — `Vec[Map[K, V]]` and similar
            // type-position shapes are preserved.
            let is_const_arg_expr = match self.peek_token_ref() {
                Token::Integer(_, _)
                | Token::True
                | Token::False
                | Token::Minus
                | Token::CharLiteral(_) => true,
                Token::Identifier { .. } => {
                    let next = self.tokens.get(self.pos + 1).map(|t| &t.token);
                    matches!(
                        next,
                        Some(
                            Token::Plus
                                | Token::Minus
                                | Token::Star
                                | Token::Slash
                                | Token::Percent
                                | Token::Caret
                                | Token::Amp
                                | Token::Pipe
                                | Token::LessLess
                                | Token::GreaterGreater
                                | Token::EqualEqual
                                | Token::BangEqual
                                | Token::LessThanOrEqual
                                | Token::GreaterThanOrEqual
                        )
                    )
                }
                _ => false,
            };
            if is_const_arg_expr {
                let expr = self.parse_expression()?;
                args.push(GenericArg::Const(expr));
            } else {
                // `impl Trait` slice 1: nested generic-arg positions
                // (e.g., `Vec[impl T]`) are rejected at v1 per
                // design.md § `impl Trait` — push a
                // `NestedGenericArg` block reason for the duration
                // of this argument's `parse_type` call so a top-of-
                // generic-args `impl Trait` produces
                // `E_IMPL_TRAIT_IN_NESTED_POSITION` (see the
                // matching arm in `parse_type`).
                self.push_impl_trait_block(crate::parser::ImplTraitBlockReason::NestedGenericArg);
                let ty = self.parse_type();
                self.pop_impl_trait_block();
                args.push(GenericArg::Type(ty?));
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RightBracket)?;
        Some(args)
    }

    /// Parse a shape literal in generic-argument position:
    /// `"[" SHAPE_ELEM { "," SHAPE_ELEM } "]"` where a SHAPE_ELEM is a
    /// const expression (`3`, `N`), a `?` dynamic-dim marker, or a
    /// `...IDENT` variadic splice (syntax.md § SHAPE_LIT). Caller has
    /// checked (not consumed) the leading `[`. Shape literals require at
    /// least one dim and never nest.
    pub(crate) fn parse_shape_literal(&mut self) -> Option<ShapeLit> {
        let start = self.current_span();
        self.expect(&Token::LeftBracket)?;
        let mut dims = Vec::new();
        loop {
            if self.check(&Token::RightBracket) {
                break;
            }
            match self.peek_token_ref() {
                // `?` — dynamic dim. Inside a shape literal the token is a
                // dim marker, not the expression-level try operator
                // (context disambiguates; syntax.md §5.21 is unaffected).
                Token::Question => {
                    let span = self.current_span();
                    self.advance();
                    dims.push(ShapeDim::Dynamic { span });
                }
                // `...IDENT` — variadic shape splice.
                Token::DotDotDot => {
                    let splice_start = self.current_span();
                    self.advance();
                    match self.peek_token_ref() {
                        Token::Identifier { name, .. } => {
                            let name = name.clone();
                            self.advance();
                            dims.push(ShapeDim::Splice {
                                name,
                                span: self.span_from(&splice_start),
                            });
                        }
                        _ => {
                            self.error(
                                "expected identifier after `...` in shape literal — a variadic \
                                 splice names a Shape-kinded parameter, e.g. `[...S, M]`",
                            );
                            return None;
                        }
                    }
                }
                // Nested shape literal — explicitly rejected per grammar.
                Token::LeftBracket => {
                    self.error(
                        "shape literals do not nest — a dim is a const expression, `?`, or a \
                         `...IDENT` splice, never another shape literal",
                    );
                    return None;
                }
                // Const-expression dim: integer literal, Dim-kinded param
                // name, module-level constant, or (parsed-but-deferred)
                // arithmetic like `N + 1`.
                _ => {
                    let expr = self.parse_expression()?;
                    dims.push(ShapeDim::Const(Box::new(expr)));
                }
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        if dims.is_empty() {
            self.error(
                "shape literal requires at least one dimension — `[]` is not a valid shape \
                 (a rank-0 scalar is just `T`)",
            );
            return None;
        }
        self.expect(&Token::RightBracket)?;
        Some(ShapeLit {
            dims,
            span: self.span_from(&start),
        })
    }
}
