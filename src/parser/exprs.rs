//! Pratt-parser expression parsing.
//!
//! Houses the full expression parser: the binding-power-driven loop
//! (`parse_expr_bp` / `parse_expr_bp_with_ctx`), the prefix dispatch
//! (`parse_prefix`), the control-flow expression heads (`if`, `match`,
//! `while`, `for`, `loop`), atoms (paren / tuple, array literal,
//! identifier-expr, struct-literal body), call-argument lists, break /
//! continue argument parsing, and the lookahead helpers
//! (`looks_like_struct_literal`, `lookahead_generic_args_call`,
//! `lookahead_concrete_type_ufcs`, `is_labeled_arg`, `is_loop_label`).
//!
//! Lives in a sibling `impl super::Parser` block.

use crate::ast::*;
use crate::token::{Span, Token};

/// Split an f-string interpolation hole `raw` into `(expr_src, spec)` at the
/// first *depth-0 single* `:` — the format-specifier delimiter (`{x:04}` →
/// `("x", Some("04"))`). A `:` is NOT a delimiter when it is inside `()`, `[]`,
/// or `{}`, inside a string / char literal, or part of a `::` path separator; so
/// `{Foo::bar()}`, `{m["a:b"]}`, and `{P { x: 1 }.x}` split correctly (or not at
/// all). No delimiter → `(raw, None)`, the bare `{expr}` case.
fn split_format_spec(raw: &str) -> (String, Option<String>) {
    let bytes = raw.as_bytes();
    let mut depth = 0i32;
    let mut in_str: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if let Some(q) = in_str {
            if c == b'\\' {
                i += 2; // skip the escaped char
                continue;
            }
            if c == q {
                in_str = None;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => in_str = Some(c),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b':' if depth == 0 => {
                // `::` is a path separator, not a spec delimiter — skip both.
                if bytes.get(i + 1) == Some(&b':') {
                    i += 2;
                    continue;
                }
                let expr_src = raw[..i].to_string();
                let spec = raw[i + 1..].to_string();
                return (expr_src, Some(spec));
            }
            _ => {}
        }
        i += 1;
    }
    (raw.to_string(), None)
}

use super::{starts_upper, ParseError};

/// The span of `len` bytes starting `from` bytes into an f-string hole
/// `raw`, which starts at byte `offset`, `line`, `column` of the source.
fn hole_span(
    raw: &str,
    from: usize,
    len: usize,
    offset: usize,
    line: usize,
    column: usize,
) -> Span {
    let mut l = line;
    let mut c = column;
    for ch in raw[..from].chars() {
        if ch == '\n' {
            l += 1;
            c = 1;
        } else {
            c += 1;
        }
    }
    Span {
        line: l,
        column: c,
        offset: offset + from,
        length: len,
    }
}

impl super::Parser {
    /// Record each f-string literal inside the hole `expr_src`, which starts
    /// at byte `offset` of the source, in [`Self::nested_fstrings`]. When the
    /// hole is that f-string alone (`{f"{a}{b}"}`, no format spec), the fix
    /// writes its text in the hole's place (`{a}{b}`), which formats the
    /// same; otherwise it has to be bound first, which needs a name.
    fn record_nested_fstrings(&mut self, expr_src: &str, no_spec: bool, offset: usize) {
        let toks = crate::tokenize(expr_src);
        let nested: Vec<&crate::token::SpannedToken> = toks
            .iter()
            .filter(|t| matches!(t.token, Token::InterpolatedStringLiteral(_)))
            .collect();
        let alone = toks
            .iter()
            .filter(|t| !matches!(t.token, Token::EOF))
            .count()
            == 1;
        let trimmed = expr_src.trim();
        for t in &nested {
            let at = offset + t.span.offset;
            let fix = (alone
                && no_spec
                && trimmed.len() >= 3
                && trimmed.starts_with("f\"")
                && !trimmed.starts_with("f\"\"\"")
                && trimmed.ends_with('"'))
            .then(|| crate::resolver::TextEdit {
                // The hole, braces included.
                offset: offset - 1,
                length: expr_src.len() + 2,
                replacement: trimmed[2..trimmed.len() - 1].to_string(),
            });
            self.nested_fstrings.insert(at, fix);
        }
    }

    /// A format spec ending in Python's or C's `f` after a precision
    /// (`{x:.1f}`) or in `s` (`{name:>8s}`), which Kāra spells without the
    /// letter: a float's precision alone fixes its digits, and a value's
    /// text is its `Display` form (design.md §3 Format specifiers). Reports
    /// it with the edit that deletes the letter, and returns whether it
    /// did; any other bad spec keeps the general message (B-2026-11-09-68).
    /// `raw` is the whole hole, starting at byte `offset`, `line`, `column`.
    fn foreign_spec_letter(
        &mut self,
        spec: &str,
        raw: &str,
        offset: usize,
        line: usize,
        column: usize,
    ) -> bool {
        let Some(letter) = spec.chars().last() else {
            return false;
        };
        let base = &spec[..spec.len() - letter.len_utf8()];
        let fits = match letter {
            'f' | 'F' => base.contains('.'),
            's' => true,
            _ => false,
        };
        if !fits || crate::format_spec::FormatSpec::parse(base).is_err() {
            return false;
        }
        // An empty base would leave `{x:}`: the `:` goes too.
        let cut = if base.is_empty() { 2 } else { 1 };
        let span = hole_span(raw, raw.len() - cut, cut, offset, line, column);
        let message = if base.is_empty() {
            format!(
                "format spec `{spec}`: Kāra has no `s` type, a value is formatted by its \
                 `Display` text; drop the `:{spec}`"
            )
        } else if letter == 's' {
            format!(
                "format spec `{spec}`: Kāra has no `s` type, a value is formatted by its \
                 `Display` text; write `{base}`"
            )
        } else {
            format!(
                "format spec `{spec}`: Kāra has no `{letter}` type, a float's precision \
                 alone sets its digits after the point; write `{base}`"
            )
        };
        self.errors.push(ParseError {
            kind: crate::parser::ParseErrorKind::Syntax,
            message,
            span,
        });
        self.fix_diffs.insert(
            crate::resolver::SpanKey::from_span(&span),
            vec![crate::resolver::TextEdit {
                offset: span.offset,
                length: cut,
                replacement: String::new(),
            }],
        );
        true
    }

    /// Report the format spec `spec` that failed to parse with `msg`, at
    /// the spec's own text inside the hole `raw` (which starts at byte
    /// `offset`, `line`, `column`), not at the end of the f-string, where
    /// every bad spec of one literal used to land (B-2026-11-09-91). A
    /// Debug spec (`{x:?}`) gets no edit: `{x}` needs a `Display` the parser
    /// cannot see (tests/mend_rustisms.rs keeps it descriptive).
    fn report_bad_spec(
        &mut self,
        spec: &str,
        msg: &str,
        raw: &str,
        offset: usize,
        line: usize,
        column: usize,
    ) {
        if self.foreign_spec_letter(spec, raw, offset, line, column) {
            return;
        }
        let span = hole_span(
            raw,
            raw.len() - spec.len(),
            spec.len(),
            offset,
            line,
            column,
        );
        self.errors.push(ParseError {
            kind: crate::parser::ParseErrorKind::Syntax,
            message: msg.to_string(),
            span,
        });
        // `{x:?}` / `{x:#?}` is Debug, which is reserved: the Display form
        // `{x}` is the fix the message names, and a width before the `?`
        // stays (`{x:>5?}` is `{x:>5}`) (B-2026-11-14-8).
        if let Some(kept) = spec.strip_suffix('?') {
            let kept = kept.strip_suffix('#').unwrap_or(kept);
            let edit = if kept.is_empty() {
                crate::resolver::TextEdit {
                    offset: span.offset - 1,
                    length: span.length + 1,
                    replacement: String::new(),
                }
            } else if crate::format_spec::FormatSpec::parse(kept).is_ok() {
                crate::resolver::TextEdit {
                    offset: span.offset,
                    length: span.length,
                    replacement: kept.to_string(),
                }
            } else {
                return;
            };
            self.fix_edits
                .insert(crate::resolver::SpanKey::from_span(&span), edit);
            return;
        }
        // `{n:#04x}`: Rust's alternate form, whose prefix goes in the text
        // before the hole, `0x{n:02x}`.
        if let Some((prefix, kara)) = crate::format_spec::alternate_as_prefix(spec) {
            let open = offset.checked_sub(1);
            if open.is_some_and(|o| self.source_at(o, 1) == Some("{")) {
                self.fix_diffs.insert(
                    crate::resolver::SpanKey::from_span(&span),
                    vec![
                        crate::resolver::TextEdit {
                            offset: offset - 1,
                            length: 0,
                            replacement: prefix.to_string(),
                        },
                        crate::resolver::TextEdit {
                            offset: span.offset,
                            length: span.length,
                            replacement: kara,
                        },
                    ],
                );
            }
        }
    }

    // ── Expressions (Pratt Parser) ───────────────────────────────

    pub(crate) fn parse_expression(&mut self) -> Option<Expr> {
        self.parse_expr_bp(0)
    }

    /// Parse an expression in statement context. Differs from
    /// `parse_expression` only when the prefix is a block-like expression
    /// (see `is_block_like_prefix`): in that case, postfix operators are
    /// not consumed, so the closing `}` ends the statement and the next
    /// token starts a fresh one.
    pub(crate) fn parse_expression_stmt(&mut self) -> Option<Expr> {
        self.parse_expr_bp_with_ctx(0, true)
    }

    /// Parse the `{ … }` body of a block-introducing keyword expression
    /// (`try` / `seq` / `par` / `unsafe` / `loop` / `comptime`), naming BOTH
    /// readings when the `{` is missing.
    ///
    /// These keywords are the one place where a reserved word does not reach
    /// the `E0003` path: the parser commits to the construct on seeing the
    /// keyword, so by the time it fails the keyword is consumed and the
    /// surprising token really is the `;` or `)` that followed. Reporting
    /// that literally gives `Expected LeftBrace, found Semicolon` — a bare
    /// Rust `Debug` token name, and no help to either reader
    /// (B-2026-09-02-33).
    ///
    /// Both readings are plausible from `let x = try;` alone — a malformed
    /// `try { … }`, or an identifier the writer did not know was reserved —
    /// and the parser cannot tell which, so the message states both instead
    /// of guessing. The kind stays `Syntax` rather than `ReservedKeyword`
    /// because the structural reading is primary: a keyword construct is
    /// missing its block.
    /// Whether the cursor is on `par` followed by a parenthesized argument
    /// list and then `for`: `par(limit: n) for ...`. A call `par(..)` is never
    /// followed by `for`, so this cannot misread one.
    /// After `..`: the range has no upper end. The next token cannot start
    /// an expression, or it is the `{` that opens an `if` / `while` / `for`
    /// body, which a condition never reads as an operand (B-2026-10-21-47:
    /// `for i in 1.. { … }`).
    fn range_ends_here(&self) -> bool {
        match self.peek_token_ref() {
            Token::Semicolon
            | Token::RightBrace
            | Token::Comma
            | Token::RightBracket
            | Token::RightParen => true,
            Token::LeftBrace => self.no_struct_literal,
            _ => false,
        }
    }

    fn par_limit_then_for(&self) -> bool {
        if !matches!(self.peek_token_ref_at(1), Token::LeftParen) {
            return false;
        }
        let mut depth = 0usize;
        let mut i = self.pos + 1;
        while let Some(t) = self.tokens.get(i) {
            match t.token {
                Token::LeftParen | Token::LeftBrace | Token::LeftBracket => depth += 1,
                Token::RightParen | Token::RightBrace | Token::RightBracket => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return matches!(
                            self.tokens.get(i + 1).map(|t| &t.token),
                            Some(Token::For)
                        );
                    }
                }
                Token::EOF => return false,
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// Whether the `{` at the cursor opens `par { e1, e2, ... }`, the form
    /// whose branches are comma-separated expressions: a `,` directly inside
    /// the braces, before any `;` there.
    fn par_block_lists_branches(&self) -> bool {
        if !self.check(&Token::LeftBrace) {
            return false;
        }
        let mut depth = 0usize;
        let mut i = self.pos;
        while let Some(t) = self.tokens.get(i) {
            match t.token {
                Token::LeftBrace | Token::LeftParen | Token::LeftBracket => depth += 1,
                Token::RightBrace | Token::RightParen | Token::RightBracket => {
                    depth -= 1;
                    if depth == 0 {
                        return false;
                    }
                }
                Token::Comma if depth == 1 => return true,
                Token::Semicolon if depth == 1 => return false,
                Token::EOF => return false,
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// `par { e1, e2, ... }`: each branch is one expression, and the block's
    /// value is the tuple of the branch values in source order. The branches
    /// are recorded as a block with no statements whose value is a tuple of
    /// them, so `par { a, b }` is `Par(Block { stmts: [], final_expr:
    /// Tuple([a, b]) })`. A backend that runs the block as an ordinary block
    /// computes the right value, branches in source order.
    fn parse_par_branches(&mut self) -> Option<Block> {
        let open = self.current_span();
        self.expect(&Token::LeftBrace)?;
        let first = self.current_span();
        let mut branches = Vec::new();
        while !self.check(&Token::RightBrace) && !self.is_at_end() {
            let outer = std::mem::replace(&mut self.in_par_branch, true);
            let branch = self.parse_expression();
            self.in_par_branch = outer;
            branches.push(branch?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        let last_end = branches
            .last()
            .map(|e| e.span.offset + e.span.length)
            .unwrap_or(first.offset);
        self.expect(&Token::RightBrace)?;
        let tuple = Expr {
            id: crate::ids::NodeId::DUMMY,
            span: Span {
                line: first.line,
                column: first.column,
                offset: first.offset,
                length: last_end.saturating_sub(first.offset),
            },
            kind: ExprKind::Tuple(branches),
        };
        Some(Block {
            stmts: Vec::new(),
            final_expr: Some(Box::new(tuple)),
            span: self.span_from(&open),
        })
    }

    fn expect_keyword_block(&mut self, kw: &str) -> Option<Block> {
        if !self.check(&Token::LeftBrace) {
            let mut msg = format!(
                "expected `{{` after `{kw}` — the `{kw}` expression form is `{kw} {{ ... }}`"
            );
            if crate::token::is_raw_escapable(kw) {
                msg.push_str(&format!(
                    "; if you meant an identifier named `{kw}`, write `r#{kw}`"
                ));
            }
            self.error(&msg);
            return None;
        }
        self.parse_block()
    }

    fn parse_expr_bp(&mut self, min_bp: u8) -> Option<Expr> {
        self.parse_expr_bp_with_ctx(min_bp, false)
    }

    // Depth-guarded shell: every level of expression nesting passes through
    // here, so this is where the shared recursion budget is claimed
    // (B-2026-08-16-4).
    fn parse_expr_bp_with_ctx(&mut self, min_bp: u8, stmt_ctx: bool) -> Option<Expr> {
        if !self.enter_recursion() {
            return None;
        }
        // Grow the stack when the red zone is near (same pattern as the
        // interpreter's eval site, and stacker is already a direct dep for
        // it): one nesting level costs ≤~85 KiB in a debug build, so a
        // 512 KiB red zone at every guarded entry leaves a wide margin, and
        // parsing survives small embedder threads without the caller sizing
        // its stack. MAX_RECURSION_DEPTH stays as the semantic ceiling.
        let links = self.chain_links;
        let result = crate::stack_grow::maybe_grow(512 * 1024, 16 * 1024 * 1024, || {
            self.parse_expr_bp_with_ctx_inner(min_bp, stmt_ctx)
        });
        // This climb's chain ends with it.
        self.chain_links = links;
        self.exit_recursion();
        result
    }

    /// A postfix operator after a block-like expression that ended a
    /// statement (B-2026-10-18-25): `match d { .. }.to_string()`. Reported
    /// at the operator, with a fix that wraps the expression in parentheses.
    fn block_like_postfix_error(&mut self, lhs: &Expr) {
        let (article, what) = match &lhs.kind {
            ExprKind::If { .. } | ExprKind::IfLet { .. } => ("an", "`if`"),
            ExprKind::Match { .. } => ("a", "`match`"),
            ExprKind::While { .. } | ExprKind::WhileLet { .. } => ("a", "`while`"),
            ExprKind::For { .. } => ("a", "`for`"),
            ExprKind::Loop { .. } => ("a", "`loop`"),
            ExprKind::Unsafe(_) => ("an", "`unsafe` block"),
            ExprKind::Seq(_) => ("a", "`seq` block"),
            ExprKind::Par(_) => ("a", "`par` block"),
            ExprKind::Lock { .. } => ("a", "`lock` block"),
            ExprKind::Providers { .. } => ("a", "`providers` block"),
            _ => ("a", "block"),
        };
        let op = match self.peek_token_ref() {
            Token::QuestionDot => "?.",
            Token::Question => "?",
            _ => ".",
        };
        let at = self.current_span();
        self.error_at(
            &format!(
                "{article} {what} at the start of a statement ends the statement at its \
                 `}}`, so the `{op}` after it has nothing to apply to; put the {what} in \
                 parentheses to use its value"
            ),
            at,
        );
        let end = lhs.span.offset + lhs.span.length;
        self.fix_diffs.insert(
            crate::resolver::SpanKey::from_span(&at),
            vec![
                crate::resolver::TextEdit {
                    offset: lhs.span.offset,
                    length: 0,
                    replacement: "(".to_string(),
                },
                crate::resolver::TextEdit {
                    offset: end,
                    length: 0,
                    replacement: ")".to_string(),
                },
            ],
        );
    }

    fn parse_expr_bp_with_ctx_inner(&mut self, min_bp: u8, stmt_ctx: bool) -> Option<Expr> {
        // A parenthesized prefix is not block-like, whatever it holds:
        // parentheses leave no node in the AST, so `(if c { a } else { b })`
        // comes back as a bare `If`, and checking the node alone would end
        // the statement at the `)` and refuse the `.len()` that design.md
        // § Statements gives as the way to apply postfix in statement
        // position (B-2026-10-18-25).
        let parenthesized = self.check(&Token::LeftParen);
        let mut lhs = self.parse_prefix()?;

        if stmt_ctx && !parenthesized && Self::is_block_like_prefix(&lhs) {
            // `.`, `?.` and `?` cannot start a statement, so one here means
            // the postfix was meant for the block-like expression. Say so,
            // offer the parentheses as the fix, and parse on as if they
            // were written, rather than reporting the `.` as a missing
            // expression.
            if !matches!(
                self.peek_token_ref(),
                Token::Dot | Token::QuestionDot | Token::Question
            ) {
                return Some(lhs);
            }
            self.block_like_postfix_error(&lhs);
        }

        // The span of a comparison this climb built: a comparison operator
        // right after one is a chain, which design.md § Operators and
        // precedence refuses ("no chaining", B-2026-11-16-246). A parenthesized comparison
        // comes from its own climb, so it never matches.
        let mut built_comparison: Option<Span> = None;
        // Fix edits offered for the comparison chain this climb is
        // currently building, and whether any link of it has failed to
        // qualify for the machine rewrite. The rewrite is atomic per
        // chain: if a later link's middle cannot be duplicated, the
        // edits already offered for earlier links are retracted, so
        // `karac fix` never applies a partial rewrite that still
        // leaves a chained comparison behind.
        let mut chain_fix_keys: Vec<crate::resolver::SpanKey> = Vec::new();
        let mut chain_fix_disqualified = false;
        let mut first = true;
        loop {
            // Each turn after the first has wrapped `lhs` in one more node:
            // a left-associative chain (`a + a + ...`, `.f().g()...`) is as
            // deep as it is long, which every later phase walks by
            // recursion. Its links count with the nesting, toward
            // MAX_EXPR_DEPTH (B-2026-12-03-84).
            if !std::mem::take(&mut first) {
                self.chain_links += 1;
                if self.recursion_depth + self.chain_links > crate::parser::MAX_EXPR_DEPTH {
                    self.error(&format!(
                        "expression too deep: an expression may be at most {} levels deep, \
                         and each operator or method call in a chain is one level; \
                         split it with `let` bindings",
                        crate::parser::MAX_EXPR_DEPTH
                    ));
                    return None;
                }
            }
            // Check for postfix operators first
            match self.peek_token_ref() {
                Token::Question => {
                    // The `?` token's own span, captured before `advance`.
                    let q_span = self.current_span();
                    self.advance();
                    // B-2026-08-18-9 — span the operand PLUS the `?` (lhs start
                    // -> past the `?` token) rather than copying `lhs.span`.
                    // Same defect the `?.` arm below documents: a node that
                    // reuses its LHS's span has no SpanKey of its own, so
                    // nested `?` sites (`f(g()?)?`) collapse onto one key and
                    // whatever a side-table records for one is overwritten by
                    // the other.
                    //
                    // This arm outlived B-2026-08-18-7 by one bug because the
                    // collision was load-bearing: `question_ok_payload_types`
                    // was WRITTEN at this node's span and READ at the operand's,
                    // and widening alone therefore moved the producer off the
                    // consumer's key — a multi-word `?` payload then fell
                    // through to the `w0`-truncating fallback ("cannot resolve
                    // field 'name'", codegen only, `--interp` correct). The
                    // consumer now reads this node's span
                    // (`reconstruct_question_ok_payload`), so the two ends agree
                    // by construction and the span is free to describe the
                    // source text it covers.
                    let end = q_span.offset + q_span.length;
                    lhs = Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span: Span {
                            line: lhs.span.line,
                            column: lhs.span.column,
                            offset: lhs.span.offset,
                            length: end.saturating_sub(lhs.span.offset),
                        },
                        kind: ExprKind::Question(Box::new(lhs)),
                    };
                    continue;
                }
                Token::QuestionDot => {
                    // B-2026-10-19-30 — `?` is postfix, so `f()?.0` is
                    // `(f()?).0` (design.md § Results and propagation). The
                    // lexer makes one `?.` token, and a plain name after it
                    // stays a chain step that `question_chain` splits for
                    // the v2 pipeline. Anything else (a tuple index, a
                    // keyword member such as `.await`) is split here: the
                    // `?` becomes its node and the token a `.` that the
                    // `Dot` arm then reads.
                    let named = matches!(
                        self.tokens.get(self.pos + 1).map(|t| &t.token),
                        Some(Token::Identifier { .. })
                    );
                    if !named {
                        let q_span = self.current_span();
                        let end = q_span.offset + 1;
                        lhs = Expr {
                            id: crate::ids::NodeId::DUMMY,
                            span: Span {
                                line: lhs.span.line,
                                column: lhs.span.column,
                                offset: lhs.span.offset,
                                length: end.saturating_sub(lhs.span.offset),
                            },
                            kind: ExprKind::Question(Box::new(lhs)),
                        };
                        self.tokens[self.pos].token = Token::Dot;
                        self.tokens[self.pos].span = Span {
                            column: q_span.column + 1,
                            offset: end,
                            length: 1,
                            ..q_span
                        };
                        continue;
                    }
                    self.advance();
                    let member_span = self.current_span();
                    let field_or_method = self.expect_identifier()?;
                    let mut end = member_span.offset + member_span.length;
                    let args = if self.check(&Token::LeftParen) {
                        self.advance();
                        let a = self.parse_arg_list()?;
                        self.expect(&Token::RightParen)?;
                        end = self.current_span().offset;
                        Some(a)
                    } else {
                        None
                    };
                    // B-2026-08-18-7 — span the full chain step (lhs start ->
                    // member end) instead of reusing `lhs.span`. The `Binary`
                    // arm below already records why a node must not copy its
                    // LHS's span: it then has no SpanKey of its own, and every
                    // side-table keyed on expression spans collides.
                    //
                    // For `?.` the collision was TOTAL rather than partial.
                    // Each step took `lhs.span` and `lhs` IS the previous step,
                    // so every node in `a?.b?.c` collapsed onto the innermost
                    // object's span — measured as `(267,1)` for BOTH nodes of
                    // `u.address?.city?.name`. One slot per chain, with the
                    // outer step silently overwriting the inner: that is what
                    // blocked a span-keyed `?.` lowering, since the binding type
                    // came back as the outer payload's and the inner projection
                    // could not resolve its field.
                    let span = Span {
                        line: lhs.span.line,
                        column: lhs.span.column,
                        offset: lhs.span.offset,
                        length: end.saturating_sub(lhs.span.offset),
                    };
                    lhs = Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span,
                        kind: ExprKind::OptionalChain {
                            object: Box::new(lhs),
                            field_or_method,
                            args,
                        },
                    };
                    continue;
                }
                Token::As => {
                    let (l_bp, _) = (23, 24); // Between multiplicative and unary
                    if l_bp < min_bp {
                        break;
                    }
                    // The operand's last token, a `)` its node leaves out
                    // when it is parenthesized.
                    let operand_end = self.span_from(&lhs.span);
                    let operand_end = operand_end.offset + operand_end.length;
                    let as_span = self.current_span();
                    self.advance();
                    let saved_cast = std::mem::replace(&mut self.cast_type, true);
                    let ty = self.parse_type();
                    self.cast_type = saved_cast;
                    let ty = ty?;
                    // B-2026-08-18-33 — span the whole cast (lhs start -> past
                    // the target type) rather than copying `lhs.span`, so
                    // `x as i64 as u8` gives its two nodes distinct keys.
                    let cast_span = self.span_from(&lhs.span);
                    if operand_end > lhs.span.offset + lhs.span.length {
                        self.cast_operand_ends
                            .insert(crate::resolver::SpanKey::from_span(&cast_span), operand_end);
                    }
                    self.cast_as_spans
                        .insert(crate::resolver::SpanKey::from_span(&cast_span), as_span);
                    lhs = Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span: cast_span,
                        kind: ExprKind::Cast {
                            expr: Box::new(lhs),
                            ty,
                        },
                    };
                    continue;
                }
                Token::Dot => {
                    // The `)` just before the `.` when the receiver's node
                    // ends inside it, `(0..n).collect()`: see
                    // `Program::receiver_ends`.
                    let closed_after = self.pos.checked_sub(1).and_then(|i| {
                        let t = &self.tokens[i];
                        (t.token == Token::RightParen
                            && t.span.offset >= lhs.span.offset + lhs.span.length)
                            .then_some(t.span.offset + t.span.length)
                    });
                    self.advance();
                    // Field access, tuple index, or method call
                    match self.peek_token_ref() {
                        &Token::Integer(idx, _) => {
                            let idx_span = self.current_span();
                            self.advance();
                            // B-2026-08-18-33 — span the whole projection
                            // (lhs start -> past the index) rather than copying
                            // `lhs.span`. Sibling of the `FieldAccess` arm
                            // widened in B-2026-08-18-31: both are `.`-postfix
                            // place projections, and a node without a key of
                            // its own collides with its object in every
                            // span-keyed table.
                            let end = idx_span.offset + idx_span.length;
                            lhs = Expr {
                                id: crate::ids::NodeId::DUMMY,
                                span: Span {
                                    line: lhs.span.line,
                                    column: lhs.span.column,
                                    offset: lhs.span.offset,
                                    length: end.saturating_sub(lhs.span.offset),
                                },
                                kind: ExprKind::TupleIndex {
                                    object: Box::new(lhs),
                                    index: idx as u64,
                                },
                            };
                        }
                        t if matches!(t, Token::Identifier { .. })
                            || t.keyword_spelling().is_some() =>
                        {
                            // Any keyword, hard or reserved, is a member name
                            // directly after `.` (design.md §3): `ptr.const(x)`,
                            // `ptr.mut(x)`, `opt.or(alt)` (B-2026-07-14-6),
                            // `handle.await`.
                            let mut method = self.expect_method_name()?;
                            self.reject_method_turbofish(lhs.span);
                            let rust_shutdown = method == "shutdown"
                                && self.reject_rust_shutdown_call(self.tokens[self.pos - 1].span);
                            let turbofish = None;
                            if self.check(&Token::LeftParen) {
                                // Method call
                                let name_span = self.tokens[self.pos - 1].span;
                                self.advance();
                                if method == "sort" {
                                    self.note_python_sort_keyword(false);
                                }
                                let mut args = self.parse_arg_list()?;
                                self.expect(&Token::RightParen)?;
                                let args_close_span = self.tokens[self.pos - 1].span;
                                if rust_shutdown {
                                    method = "shutdown_write".to_string();
                                    args.clear();
                                }
                                if method == "range" && args.len() == 1 {
                                    self.note_range_arg(name_span, &args[0].value, args_close_span);
                                }
                                if args.len() == 1
                                    && matches!(
                                        method.as_str(),
                                        "checked_sub"
                                            | "saturating_sub"
                                            | "wrapping_sub"
                                            | "checked_add_signed"
                                            | "saturating_add_signed"
                                    )
                                {
                                    self.unsigned_floor_names
                                        .insert(args_close_span.offset, name_span);
                                }
                                if let Some(end) = closed_after {
                                    self.receiver_ends.insert(args_close_span.offset, end);
                                }
                                // B-2026-08-18-24 — MEASUREMENT SCAFFOLD.
                                let end = args_close_span.offset + args_close_span.length;
                                let span = Span {
                                    line: lhs.span.line,
                                    column: lhs.span.column,
                                    offset: lhs.span.offset,
                                    length: end.saturating_sub(lhs.span.offset),
                                };
                                if method == "new"
                                    && matches!(&lhs.kind, ExprKind::Identifier(n) if n == "Box")
                                {
                                    self.note_rust_box_new(lhs.span.offset, &args, &span);
                                }
                                if matches!(&lhs.kind, ExprKind::Identifier(n) if n == "fmt") {
                                    self.note_foreign_call(lhs.span.offset, &method, &args, &span);
                                }
                                if matches!(&lhs.kind, ExprKind::Identifier(n) if n == "BinaryHeap")
                                {
                                    self.note_rust_heap_ctor(lhs.span.offset, &method);
                                }
                                if method == "parse" && args.is_empty() && turbofish.is_none() {
                                    self.note_untargeted_parse(&lhs, span);
                                }
                                // Arguments stay on the query, so the checker
                                // says it takes none (E_LAYOUT_QUERY_TAKES_NO_ARGS)
                                // rather than that `T.size_of` does not exist.
                                lhs = if matches!(method.as_str(), "size_of" | "align_of")
                                    && Self::is_type_receiver(&lhs)
                                {
                                    Self::layout_query(lhs, &method, span, args)
                                } else {
                                    Expr {
                                        id: crate::ids::NodeId::DUMMY,
                                        span,
                                        kind: ExprKind::MethodCall {
                                            object: Box::new(lhs),
                                            method,
                                            turbofish,
                                            args,
                                            args_close_span,
                                        },
                                    }
                                };
                            } else {
                                // Field access — B-2026-08-18-31 MEASUREMENT
                                // SCAFFOLD: span lhs start -> past the field
                                // name (the token `pos - 1` now points at,
                                // every arm above having consumed it).
                                let name_span = self.tokens[self.pos - 1].span;
                                let end = name_span.offset + name_span.length;
                                lhs = Expr {
                                    id: crate::ids::NodeId::DUMMY,
                                    span: Span {
                                        line: lhs.span.line,
                                        column: lhs.span.column,
                                        offset: lhs.span.offset,
                                        length: end.saturating_sub(lhs.span.offset),
                                    },
                                    kind: ExprKind::FieldAccess {
                                        object: Box::new(lhs),
                                        field: method,
                                    },
                                };
                            }
                        }
                        _ => {
                            self.error("Expected field name or tuple index after '.'");
                            return None;
                        }
                    }
                    continue;
                }
                Token::LeftParen => {
                    // Function call
                    self.advance();
                    if matches!(&lhs.kind, ExprKind::Identifier(n) if n == "sorted") {
                        self.note_python_sort_keyword(true);
                    }
                    let ctor = match &lhs.kind {
                        ExprKind::Identifier(n) => Self::is_ctor_name(n),
                        ExprKind::Path { segments, .. } => {
                            segments.last().is_some_and(|n| Self::is_ctor_name(n))
                        }
                        _ => false,
                    };
                    let args = if ctor {
                        self.parse_ctor_arg_list()?
                    } else {
                        self.parse_arg_list()?
                    };
                    self.expect(&Token::RightParen)?;
                    // B-2026-08-18-33 — span the whole call (callee start ->
                    // past the `)`) rather than copying `lhs.span`. A call and
                    // its callee otherwise share a key, which is the same
                    // collision the five postfix arms carried: `f(x)(y)` and
                    // `mk()(z)` collapse onto `f` / `mk`.
                    let call_span = self.span_from(&lhs.span);
                    // `T.size_of()` with `T` a primitive or Type-class name
                    // parses as the two-segment path `T.size_of`.
                    if let ExprKind::Path {
                        segments,
                        generic_args: None,
                    } = &lhs.kind
                    {
                        if segments.len() == 2
                            && matches!(segments[1].as_str(), "size_of" | "align_of")
                        {
                            let ty = Expr {
                                id: crate::ids::NodeId::DUMMY,
                                span: lhs.span,
                                kind: ExprKind::Identifier(segments[0].clone()),
                            };
                            if Self::is_type_receiver(&ty) {
                                let name = segments[1].clone();
                                lhs = Self::layout_query(ty, &name, call_span, args.clone());
                                continue;
                            }
                        }
                    }
                    if matches!(&lhs.kind, ExprKind::Path { segments, generic_args: None }
                        if segments.len() == 2 && segments[0] == "Box" && segments[1] == "new")
                    {
                        self.note_rust_box_new(lhs.span.offset, &args, &call_span);
                    }
                    match &lhs.kind {
                        ExprKind::Identifier(n) if n == "range" => {
                            self.note_foreign_call(lhs.span.offset, "range", &args, &call_span);
                        }
                        ExprKind::Path {
                            segments,
                            generic_args: None,
                        } if segments.len() == 2 && segments[0] == "fmt" => {
                            let method = segments[1].clone();
                            self.note_foreign_call(lhs.span.offset, &method, &args, &call_span);
                        }
                        _ => {}
                    }
                    if let ExprKind::Path {
                        segments,
                        generic_args: None,
                    } = &lhs.kind
                    {
                        if let [ty, method] = segments.as_slice() {
                            if ty == "BinaryHeap" {
                                let method = method.clone();
                                self.note_rust_heap_ctor(lhs.span.offset, &method);
                            }
                        }
                    }
                    lhs = Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span: call_span,
                        kind: ExprKind::Call {
                            callee: Box::new(lhs),
                            args,
                        },
                    };
                    continue;
                }
                Token::LeftBracket => {
                    // Python's and Go's `v[a:b]` slice (B-2026-11-20-75).
                    self.mend_colon_slice(&lhs);
                    // Generic-args call disambiguation (const generics
                    // slice 1b): `Identifier[T1, T2, ...](...)` shapes
                    // where the bracket contents contain a `,` separator
                    // and the matching `]` is immediately followed by
                    // `(` route through `ExprKind::Path` so the call site
                    // carries explicit type/const generic args. Single-arg
                    // brackets stay as `Index` to preserve the existing
                    // `callbacks[0]()` (indexed-function-call) shape;
                    // single-arg-with-explicit-generic-args is a future
                    // slice's territory.
                    if self.lookahead_generic_args_call(&lhs) {
                        let segments = match &lhs.kind {
                            ExprKind::Identifier(n) => vec![n.clone()],
                            ExprKind::Path {
                                segments,
                                generic_args: None,
                            } => segments.clone(),
                            _ => unreachable!(),
                        };
                        let gen_args = self.parse_generic_type_args()?;
                        // B-2026-08-18-33 — NOT a collision fix, and the
                        // difference matters. The other six arms wrap a child
                        // and share its key; `ExprKind::Path` has no child
                        // expression at all (`segments: Vec<String>`), so it
                        // REPLACES the identifier rather than wrapping it and
                        // no two live nodes ever shared this span. The row's
                        // "seven arms" was derived from a grep for
                        // `span: lhs.span` and overcounted by this one.
                        //
                        // Widened purely for DIAGNOSTIC accuracy: a span of
                        // `foo` underlines three characters of
                        // `foo[i64, u8](x)`, where the node means the whole
                        // generic-args head.
                        let path_span = self.span_from(&lhs.span);
                        lhs = Expr {
                            id: crate::ids::NodeId::DUMMY,
                            span: path_span,
                            kind: ExprKind::Path {
                                segments,
                                generic_args: Some(gen_args),
                            },
                        };
                        continue;
                    }
                    // Index. Multi-dimensional `t[i, j, k]` desugars to a
                    // single tuple index `t[(i, j, k)]` per design.md
                    // § Numerical Types > Indexing — the two forms are
                    // exactly equivalent and downstream phases only ever
                    // see the tuple shape. Single-index `v[i]` parses
                    // unchanged (no 1-tuple wrapping).
                    self.advance();
                    // `m[&k]`: Rust indexes a map by a borrowed key; a Kāra
                    // index takes the key as it is, so the edit drops the
                    // `&` (a `ref (a, b)` of a temporary is refused; kata
                    // 2013).
                    if self.check(&Token::Amp) && !matches!(self.peek_token_ref_at(1), Token::Mut) {
                        let amp = self.current_span();
                        self.error_at(
                            "`&` is Rust syntax -- an index takes its key as it is, \
                             with no borrow: drop the `&`",
                            amp,
                        );
                        self.fix_edits.insert(
                            crate::resolver::SpanKey::from_span(&amp),
                            crate::resolver::TextEdit {
                                offset: amp.offset,
                                length: amp.length,
                                replacement: String::new(),
                            },
                        );
                        self.advance();
                    }
                    let index_start = self.current_span();
                    let first = self.parse_expression()?;
                    // Nothing binds around an index either, so a fix that
                    // deletes `as T` from `v[(b - b'a') as i64]` takes the
                    // parentheses too (B-2026-11-15-50).
                    self.note_whole_value_cast(&index_start, &first);
                    if matches!(first.kind, ExprKind::Cast { .. }) {
                        self.index_casts
                            .insert(crate::resolver::SpanKey::from_span(&first.span));
                    }
                    let index = if self.check(&Token::Comma) {
                        let mut elems = vec![first];
                        while self.eat(&Token::Comma) {
                            if self.check(&Token::RightBracket) {
                                break;
                            }
                            elems.push(self.parse_expression()?);
                        }
                        Expr {
                            id: crate::ids::NodeId::DUMMY,
                            span: self.span_from(&index_start),
                            kind: ExprKind::Tuple(elems),
                        }
                    } else {
                        first
                    };
                    let close_span = self.current_span();
                    self.expect(&Token::RightBracket)?;
                    // B-2026-08-18-21 — span the whole subscript (lhs start ->
                    // past the `]`) rather than copying `lhs.span`. Third arm
                    // in the family the `?` and `?.` arms above document: a
                    // node that reuses its LHS's span has no SpanKey of its
                    // own, so `v[0..3].first_or(-1)` writes the chain's types
                    // into the SINGLE slot belonging to `v` and the last write
                    // wins.
                    let end = close_span.offset + close_span.length;
                    lhs = Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span: Span {
                            line: lhs.span.line,
                            column: lhs.span.column,
                            offset: lhs.span.offset,
                            length: end.saturating_sub(lhs.span.offset),
                        },
                        kind: ExprKind::Index {
                            object: Box::new(lhs),
                            index: Box::new(index),
                        },
                    };
                    continue;
                }
                _ => {}
            }

            // Pipe operator |> — lowest binary precedence
            if self.check(&Token::PipeArrow) {
                let pipe_bp = 2; // lowest
                if pipe_bp < min_bp {
                    break;
                }
                // design.md §3 has no `|>`: refused here, once, at the
                // operator, and the stage parsed on so the rest of the
                // program is read as written (B-2026-11-16-341). The node is
                // still built for the passes that walk a refused program.
                // One refusal per chain: `a |> f |> g` holds the first
                // pipe in its left operand (B-2026-11-17-34).
                if !matches!(lhs.kind, ExprKind::Pipe { .. }) {
                    self.error(
                        "there is no pipe operator `|>` (design.md § Function values): \
                     write `f(x)` for `x |> f`, or a method chain",
                    );
                }
                self.advance();
                let rhs = self.parse_expr_bp(pipe_bp + 1)?;
                // B-2026-08-18-33 — span the whole pipe (lhs start -> past the
                // stage) rather than copying `lhs.span`, so `a |> f |> g` gives
                // its two nodes distinct keys.
                let pipe_span = self.span_from(&lhs.span);
                lhs = Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: pipe_span,
                    kind: ExprKind::Pipe {
                        left: Box::new(lhs),
                        right: Box::new(rhs),
                    },
                };
                continue;
            }

            // Nil-coalesce ?? — between pipe and ||
            if self.check(&Token::QuestionQuestion) {
                let nil_bp = 4; // above pipe (2), below || (6)
                if nil_bp < min_bp {
                    break;
                }
                self.advance();
                let rhs = self.parse_expr_bp(nil_bp + 1)?;
                // B-2026-08-18-33 — span the whole expression (lhs start -> past
                // the fallback) rather than copying `lhs.span`. Same defect the
                // five postfix arms carried: without a key of its own, both
                // nodes of `a ?? b ?? c` land on `a`'s span, and the two
                // `method_unwrap_inner_types` entries collide. `??` lowers to
                // `unwrap_or`, whose payload type comes from that table, so the
                // outer read the INNER's payload.
                //
                // That collision is currently survivable only because
                // `desugar_nil_coalesce` passes the FALLBACK's span in the
                // args-close slot and `method_call_key` prefers it — the
                // workaround B-2026-08-18-30 tried to delete. With a real span
                // here the workaround is no longer load-bearing.
                let end = rhs.span.offset + rhs.span.length;
                lhs = Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: Span {
                        line: lhs.span.line,
                        column: lhs.span.column,
                        offset: lhs.span.offset,
                        length: end.saturating_sub(lhs.span.offset),
                    },
                    kind: ExprKind::NilCoalesce {
                        left: Box::new(lhs),
                        right: Box::new(rhs),
                    },
                };
                continue;
            }

            // Range operators — low precedence (above nil-coalesce)
            if self.check(&Token::DotDot) || self.check(&Token::DotDotEq) {
                let range_bp = 5;
                if range_bp < min_bp {
                    break;
                }
                // design.md § 6: ranges do not chain (B-2026-11-05-23). The
                // second range still parses, so recovery reads on.
                if matches!(lhs.kind, ExprKind::Range { .. }) {
                    let op = self.current_span();
                    self.error_at(
                        "ranges do not chain: `a..b..c` is an error; write one range, \
                         or parenthesize what the second operator applies to",
                        op,
                    );
                }
                let inclusive = self.check(&Token::DotDotEq);
                self.advance();
                // `expr..` with no RHS → RangeFrom; only when next token cannot
                // start an expression (semicolon, right-brace, comma, right-bracket,
                // right-paren, or end-of-input), or is the `{` of a loop or
                // branch body (`for i in 1.. { … }`, B-2026-10-21-47).
                let has_rhs = !self.is_at_end() && !self.range_ends_here();
                let end = if has_rhs {
                    Some(Box::new(self.parse_expr_bp(range_bp + 1)?))
                } else {
                    None
                };
                // B-2026-08-18-33 — span the whole range (lhs start -> past
                // the end operand, or past the operator for a half-open form)
                // rather than copying `lhs.span`.
                let range_span = self.span_from(&lhs.span);
                lhs = Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: range_span,
                    kind: ExprKind::Range {
                        start: Some(Box::new(lhs)),
                        end,
                        inclusive,
                    },
                };
                continue;
            }

            // Python's `x is None` / `x is not None` (B-2026-11-20-73).
            if 10 >= min_bp {
                if let Some((negated, n)) = self.python_is_operator() {
                    for _ in 0..n {
                        self.advance();
                    }
                    let rhs = self.parse_expr_bp(11)?;
                    let span = Span {
                        line: lhs.span.line,
                        column: lhs.span.column,
                        offset: lhs.span.offset,
                        length: (rhs.span.offset + rhs.span.length).saturating_sub(lhs.span.offset),
                    };
                    lhs = Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span,
                        kind: ExprKind::Binary {
                            op: if negated { BinOp::NotEq } else { BinOp::Eq },
                            left: Box::new(lhs),
                            right: Box::new(rhs),
                        },
                    };
                    continue;
                }
            }

            // Python's `x in v` / `x not in v` (B-2026-11-20-73): a
            // membership test, whose method (`contains` or `contains_key`)
            // the checker names once it knows the collection's type.
            if 10 >= min_bp {
                let negated = matches!(self.peek_token_ref(), Token::Not)
                    && matches!(
                        self.tokens.get(self.pos + 1).map(|t| &t.token),
                        Some(Token::In)
                    );
                if negated || matches!(self.peek_token_ref(), Token::In) {
                    self.advance();
                    if negated {
                        self.advance();
                    }
                    let rhs = self.parse_expr_bp(11)?;
                    let end = rhs.span.offset + rhs.span.length;
                    let span = Span {
                        length: end.saturating_sub(lhs.span.offset),
                        ..lhs.span
                    };
                    let item_span = lhs.span;
                    lhs = Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span,
                        kind: ExprKind::MethodCall {
                            object: Box::new(rhs),
                            method: if negated {
                                crate::typechecker::PYTHON_NOT_IN.to_string()
                            } else {
                                crate::typechecker::PYTHON_IN.to_string()
                            },
                            turbofish: None,
                            args: vec![CallArg {
                                label: None,
                                mut_marker: false,
                                mut_marker_span: None,
                                value: lhs,
                                span: item_span,
                            }],
                            args_close_span: span,
                        },
                    };
                    continue;
                }
            }

            // Python's `x ** n` lexes as `*` then a unary `*`; read as that,
            // the checker's "drop the `*`" fix mended it to `x * n`
            // (B-2026-11-20-70). Two touching stars are the power operator,
            // binding tighter than `*` and to the right, as Python's does.
            if self.power_operator_at(self.pos) && min_bp <= 24 {
                let first = self.current_span();
                self.advance();
                self.advance();
                let rhs = self.parse_expr_bp(24)?;
                self.report_power_operator(&lhs, first, &rhs);
                let span = Span {
                    line: lhs.span.line,
                    column: lhs.span.column,
                    offset: lhs.span.offset,
                    length: (rhs.span.offset + rhs.span.length).saturating_sub(lhs.span.offset),
                };
                lhs = Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span,
                    kind: ExprKind::Binary {
                        op: BinOp::Mul,
                        left: Box::new(lhs),
                        right: Box::new(rhs),
                    },
                };
                continue;
            }

            // Standalone identifier increments are handled by the statement
            // Mend above. A touching postfix pair at the end of another
            // expression (e.g. v[i]++ or f(x++)) is not an infix operator.
            // Do not rewrite a value-used increment or guess the place type:
            // splitting the assignment from the read changes evaluation order.
            let step = match self.peek_token_ref() {
                Token::Plus if matches!(self.tok_at(self.pos + 1), Some(Token::Plus)) => {
                    Some(("++", "+= 1"))
                }
                Token::Minus if matches!(self.tok_at(self.pos + 1), Some(Token::Minus)) => {
                    Some(("--", "-= 1"))
                }
                _ => None,
            };
            if let Some((sym, assignment)) = step {
                if self.touching(self.pos, self.pos + 1)
                    && matches!(
                        self.tok_at(self.pos + 2),
                        Some(
                            Token::Semicolon
                                | Token::RightParen
                                | Token::RightBracket
                                | Token::RightBrace
                                | Token::Comma
                        )
                    )
                {
                    let at = self.current_span();
                    self.habit(
                        &format!("`{sym}` is not a Kāra expression: step the place with `x {assignment}` in a separate statement; if its value is used, choose whether to read it before or after the step"),
                        at,
                        Vec::new(),
                    );
                    self.advance();
                    self.advance();
                    break;
                }
            }

            // Check for infix (binary) operators
            let (op, l_bp, r_bp) = match self.peek_token_ref() {
                Token::Or => (BinOp::Or, 6, 7),
                Token::And => (BinOp::And, 8, 9),
                // `||` / `&&` diagnose at the CONSUME site below, not here: this
                // match runs on a PEEK, so a peek-site emission re-fired once
                // per precedence level the Pratt climb unwound through — a
                // 4-operand `||` chain reported each operator 3x
                // (B-2026-08-01-25).
                Token::PipePipe => (BinOp::Or, 6, 7),
                Token::AmpAmp => (BinOp::And, 8, 9),
                Token::EqualEqual => (BinOp::Eq, 10, 11),
                Token::BangEqual => (BinOp::NotEq, 10, 11),
                Token::LessThan => (BinOp::Lt, 10, 11),
                Token::LessThanOrEqual => (BinOp::LtEq, 10, 11),
                Token::GreaterThan => (BinOp::Gt, 10, 11),
                Token::GreaterThanOrEqual => (BinOp::GtEq, 10, 11),
                Token::Pipe => (BinOp::BitOr, 12, 13),
                Token::Caret => (BinOp::BitXor, 14, 15),
                Token::Amp => (BinOp::BitAnd, 16, 17),
                Token::LessLess => (BinOp::Shl, 18, 19),
                Token::GreaterGreater => (BinOp::Shr, 18, 19),
                Token::Plus => (BinOp::Add, 20, 21),
                Token::Minus => (BinOp::Sub, 20, 21),
                Token::Star => (BinOp::Mul, 22, 23),
                Token::Slash => (BinOp::Div, 22, 23),
                Token::Percent => (BinOp::Mod, 22, 23),
                _ => break,
            };

            if l_bp < min_bp {
                break;
            }

            let is_comparison = matches!(
                op,
                BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq
            );
            if is_comparison && built_comparison != Some(lhs.span) {
                // A fresh comparison starts a new potential chain; the
                // previous chain's edits (if any) are final, so forget
                // their keys rather than retracting them for this one.
                chain_fix_keys.clear();
                chain_fix_disqualified = false;
            }
            if is_comparison && built_comparison == Some(lhs.span) {
                self.error(
                    "comparisons do not chain: `a < b < c` and `a == b == c` are errors \
                     (design.md § Operators and precedence); write `a < b and b < c`, \
                     or parenthesize the comparison the second operator applies to",
                );
                // B-2026-12-31-2: the prescribed rewrite is exact when the
                // middle operand can be read twice with no effect — a name
                // (comparisons borrow their operands) or a plain literal.
                // Replacing the second operator with `and <middle> <op>`
                // keeps Python's short-circuit: the right operand is only
                // reached when the first comparison holds. A middle that
                // could run code (a call, an index, a field) stays
                // help-only, since duplicating it would evaluate it twice.
                // The duplicated text must be the author's exact spelling:
                // a raw identifier keeps its `r#` (dropping it can name a
                // keyword or a different binding), and a literal whose
                // source spelling is not the plain decimal/char form
                // (hex, underscores, suffix, escapes) stays help-only
                // rather than being resynthesized from its value.
                // A leading unparenthesized `not` is ambiguous: Kāra
                // binds it tighter than comparison (`(not a) == b`),
                // Python looser (`not (a == b)`), so rewriting
                // `not true == true == false` would silently pick
                // Kāra's reading of a Python-shaped chain. Stay
                // help-only; a parenthesized `(not a) == b == c` is
                // unambiguous and still repairs (`paren_starts`
                // records the grouping, since the parenthesized
                // node keeps its own span). On a longer chain the
                // first link disqualifies and the atomic rule below
                // refuses the rest.
                let leading_not = match &lhs.kind {
                    ExprKind::Binary { left, .. } => {
                        matches!(
                            &left.kind,
                            ExprKind::Unary {
                                op: UnaryOp::Not,
                                ..
                            }
                        ) && !self
                            .paren_starts
                            .contains_key(&crate::resolver::SpanKey::from_span(&left.span))
                    }
                    _ => false,
                };
                let middle = match &lhs.kind {
                    ExprKind::Binary { right, .. } if !leading_not => match &right.kind {
                        ExprKind::Identifier(name) => {
                            // The span length is the spelling: a raw
                            // identifier's span covers `r#` plus the
                            // name, a plain one's just the name. (This
                            // replaces a scan of every token in the
                            // file per chain link.) Any other length
                            // is not a spelling we can reproduce, so
                            // stay help-only.
                            if right.span.length == name.len() {
                                Some(name.clone())
                            } else if right.span.length == name.len() + 2 {
                                Some(format!("r#{name}"))
                            } else {
                                None
                            }
                        }
                        ExprKind::Integer(value, None)
                            if right.span.length == value.to_string().len() =>
                        {
                            Some(value.to_string())
                        }
                        ExprKind::Bool(value) => Some(value.to_string()),
                        ExprKind::CharLit(value) if right.span.length == 3 => {
                            Some(format!("'{}'", value.escape_debug()))
                        }
                        _ => None,
                    },
                    _ => None,
                };
                // Atomic per chain: a link that cannot be rewritten
                // (or any link after one) retracts the edits offered
                // for earlier links, so a mixed pure/effectful chain
                // is refused whole instead of partially edited.
                if middle.is_none() || chain_fix_disqualified {
                    for key in chain_fix_keys.drain(..) {
                        self.fix_edits.remove(&key);
                    }
                    chain_fix_disqualified = true;
                }
                if let Some(middle) = middle.filter(|_| !chain_fix_disqualified) {
                    let op_text = match op {
                        BinOp::Eq => "==",
                        BinOp::NotEq => "!=",
                        BinOp::Lt => "<",
                        BinOp::LtEq => "<=",
                        BinOp::Gt => ">",
                        BinOp::GtEq => ">=",
                        _ => unreachable!("comparison operators only"),
                    };
                    let op_span = self.current_span();
                    let lead = self
                        .pos
                        .checked_sub(1)
                        .and_then(|i| self.tokens.get(i))
                        .is_some_and(|prev| prev.span.offset + prev.span.length == op_span.offset);
                    let trail = self
                        .tokens
                        .get(self.pos + 1)
                        .is_some_and(|next| op_span.offset + op_span.length == next.span.offset);
                    let mut replacement = String::new();
                    if lead {
                        replacement.push(' ');
                    }
                    replacement.push_str(&format!("and {middle} {op_text}"));
                    if trail {
                        replacement.push(' ');
                    }
                    let key = crate::resolver::SpanKey::from_span(&op_span);
                    chain_fix_keys.push(key);
                    self.fix_edits.insert(
                        key,
                        crate::resolver::TextEdit {
                            offset: op_span.offset,
                            length: op_span.length,
                            replacement,
                        },
                    );
                }
            }

            // B-2026-08-01-25 — `&&`/`||` are not Kāra. The operator token is
            // about to be consumed (exactly once per source position, unlike
            // the peek above), so this is the spot that emits the diagnostic
            // once AND registers the machine-applicable one-token fix
            // (`&&` → `and`, `||` → `or`) for `karac fix`, mirroring the
            // `!` → `not` prefix sibling below. A word operator needs spaces
            // the symbol did not: `a&&b` must become `a and b`, so each side
            // that abuts a neighboring token gains one.
            let rust_habit_op = match self.peek_token_ref() {
                Token::PipePipe => Some(("||", "or")),
                Token::AmpAmp => Some(("&&", "and")),
                _ => None,
            };
            if let Some((sym, word)) = rust_habit_op {
                self.error(&format!(
                    "the `{sym}` operator is not used in Kāra; use `{word}` instead"
                ));
                let op_span = self.current_span();
                let lead = self
                    .pos
                    .checked_sub(1)
                    .and_then(|i| self.tokens.get(i))
                    .is_some_and(|prev| prev.span.offset + prev.span.length == op_span.offset);
                let trail = self
                    .tokens
                    .get(self.pos + 1)
                    .is_some_and(|next| op_span.offset + op_span.length == next.span.offset);
                let mut replacement = String::new();
                if lead {
                    replacement.push(' ');
                }
                replacement.push_str(word);
                if trail {
                    replacement.push(' ');
                }
                self.fix_edits.insert(
                    crate::resolver::SpanKey::from_span(&op_span),
                    crate::resolver::TextEdit {
                        offset: op_span.offset,
                        length: op_span.length,
                        replacement,
                    },
                );
            }

            self.advance();
            let rhs = self.parse_expr_bp(r_bp)?;

            // Span the full operator expression (lhs start → rhs end) so the
            // Binary node has a unique SpanKey distinct from its LHS. This
            // matters for the lowering pass and any side-table that keys on
            // expression spans. A parenthesized rhs keeps no node of its own,
            // so its span stops inside the `)`; the expression's runs to the
            // last token the rhs consumed, the `)` included, or an edit of
            // the whole expression leaves the `)` behind (`m[k] = m.get(k)
            // .unwrap_or(0) + (t - at)` hoisted, kata 1396, B-2026-11-21-69).
            let rhs_end = rhs.span.offset + rhs.span.length;
            let consumed = self.span_from(&lhs.span);
            let consumed_end = consumed.offset + consumed.length;
            let span = Span {
                line: lhs.span.line,
                column: lhs.span.column,
                offset: lhs.span.offset,
                length: rhs_end.max(consumed_end).saturating_sub(lhs.span.offset),
            };
            lhs = Expr {
                id: crate::ids::NodeId::DUMMY,
                span,
                kind: ExprKind::Binary {
                    op,
                    left: Box::new(lhs),
                    right: Box::new(rhs),
                },
            };
            built_comparison = is_comparison.then_some(span);
            if !is_comparison {
                // Any other operator ends the chain; its edits stand.
                chain_fix_keys.clear();
                chain_fix_disqualified = false;
            }
        }

        Some(lhs)
    }

    /// Two `*` tokens with nothing between them: Python's power operator.
    fn power_operator_at(&self, at: usize) -> bool {
        match (self.tokens.get(at), self.tokens.get(at + 1)) {
            (Some(a), Some(b)) => {
                matches!(a.token, Token::Star)
                    && matches!(b.token, Token::Star)
                    && a.span.offset + a.span.length == b.span.offset
            }
            _ => false,
        }
    }

    /// B-2026-11-20-70: `x ** n` is refused with Kāra's `x.pow(n)`. The edit
    /// is offered only where it is exact: an integer-literal or named exponent
    /// (the `pow` an integer takes is a `u32`, a float's an `f64`) and a base that
    /// is a name, a field, an index or a call, or a number literal, which is
    /// parenthesized.
    fn report_power_operator(&mut self, base: &Expr, stars: Span, exponent: &Expr) {
        let pair = Span { length: 2, ..stars };
        self.error_at(
            "`**` is Python's power operator: Kāra has none, and raises a number to a \
             power with `x.pow(n)` (an integer's exponent is a `u32`, a float's an `f64`)",
            pair,
        );
        let float_base = matches!(base.kind, ExprKind::Float(..));
        let literal_exponent = matches!(exponent.kind, ExprKind::Integer(_, None));
        // A named exponent keeps its own type, which `pow` then checks.
        let named_exponent = !float_base && matches!(exponent.kind, ExprKind::Identifier(_));
        if !literal_exponent && !named_exponent {
            return;
        }
        let literal_base = float_base || matches!(base.kind, ExprKind::Integer(..));
        let plain_base = matches!(
            base.kind,
            ExprKind::Identifier(_)
                | ExprKind::FieldAccess { .. }
                | ExprKind::Index { .. }
                | ExprKind::Call { .. }
        );
        if !literal_base && !plain_base {
            return;
        }
        // The base's own text must end at the stars (a `MethodCall`'s span
        // is its receiver's, so a call chain is left without an edit).
        if base.span.offset + base.span.length > pair.offset {
            return;
        }
        // Error recovery can hand back an exponent whose span starts before
        // the stars (fuzz_parser crash 2026-12-14); no exact edit then.
        if exponent.span.offset < pair.offset + pair.length {
            return;
        }
        let mut edits = Vec::new();
        if literal_base {
            edits.push(crate::resolver::TextEdit {
                offset: base.span.offset,
                length: 0,
                replacement: "(".to_string(),
            });
        }
        edits.push(crate::resolver::TextEdit {
            offset: base.span.offset + base.span.length,
            length: pair.offset + pair.length - (base.span.offset + base.span.length),
            replacement: if literal_base { ").pow(" } else { ".pow(" }.to_string(),
        });
        let end = exponent.span.offset + exponent.span.length;
        let exp_start = exponent.span.offset;
        // A space after the stars goes too: `x ** 4` -> `x.pow(4)`.
        edits.push(crate::resolver::TextEdit {
            offset: pair.offset + pair.length,
            length: exp_start - (pair.offset + pair.length),
            replacement: String::new(),
        });
        edits.push(crate::resolver::TextEdit {
            offset: end,
            length: 0,
            replacement: if float_base && literal_exponent {
                ".0)"
            } else {
                ")"
            }
            .to_string(),
        });
        self.fix_diffs
            .insert(crate::resolver::SpanKey::from_span(&pair), edits);
    }

    fn parse_prefix(&mut self) -> Option<Expr> {
        self.mend_arrow_fn();
        self.mend_conditional_operator();
        self.mend_kotlin_when();
        self.mend_kotlin_lambda_value();
        self.mend_object_literal();
        // Java's `switch (x) { case 1 -> "one"; .. }` as a value.
        if self.ident_at(self.pos) == Some("switch")
            && matches!(self.peek_token_ref_at(1), Token::LeftParen)
            && self.at_switch_statement()
        {
            self.mend_go_switch();
        }
        self.mend_python_lambda();
        self.mend_python_comprehension();
        self.mend_python_ternary();
        self.mend_python_dict();
        self.mend_go_value_forms();
        if self.recover_keyword_binding_use() {
            return self.parse_identifier_expr();
        }
        let start = self.current_span();

        match self.peek_token_ref() {
            // Unary operators
            Token::Minus => {
                self.advance();
                // `-9223372036854775808` is the ONE literal whose positive
                // half does not fit i64, so `Neg(Integer(n))` — the shape
                // every other negative literal takes — cannot represent it.
                // Fold it here, where the minus is known to be unary, into a
                // single already-negative `Integer` node. Downstream
                // (typechecker range-validation, codegen's constant fold, the
                // interpreter's Neg arm) sees a plain literal and needs no
                // special case. B-2026-08-06-13.
                if let &Token::IntegerOutOfRange(m, sfx) = self.peek_token_ref() {
                    if m == ((i64::MAX as u64) + 1).into() {
                        self.advance();
                        return Some(Expr {
                            id: crate::ids::NodeId::DUMMY,
                            span: self.span_from(&start),
                            kind: ExprKind::Integer(i64::MIN.into(), sfx),
                        });
                    }
                    // `i128::MIN` is the same shape one width up: its magnitude
                    // `2^127` is one past `i128::MAX`, so `Neg(Integer(n))`
                    // cannot represent it either and the positive half is
                    // rejected before the minus is ever seen. Gated on the
                    // `i128` suffix so the identical magnitude under `u128` —
                    // where it is an ordinary positive value — is left to the
                    // literal arm (B-2026-08-19-23). An UNSUFFIXED `2^127`
                    // folds too: it takes its type from inference like any
                    // literal past i64 (B-2026-10-15-54), and the typechecker
                    // refuses it in any type narrower than i128
                    // (B-2026-10-15-73).
                    if m == (1u128 << 127)
                        && matches!(sfx, Some(crate::token::IntSuffix::I128) | None)
                    {
                        self.advance();
                        return Some(Expr {
                            id: crate::ids::NodeId::DUMMY,
                            span: self.span_from(&start),
                            kind: ExprKind::Integer(i128::MIN, sfx),
                        });
                    }
                }
                let operand = self.parse_expr_bp(24)?; // Unary has high precedence
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Unary {
                        op: UnaryOp::Neg,
                        operand: Box::new(operand),
                    },
                })
            }
            Token::Not => {
                self.advance();
                let operand = self.parse_expr_bp(24)?;
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Unary {
                        op: UnaryOp::Not,
                        operand: Box::new(operand),
                    },
                })
            }
            Token::Bang => {
                // B-2026-07-31-31 — machine-applicable `!` → `not`. This is the
                // single most likely mistake a model writing Kāra makes (every
                // C-family language spells negation `!`), and it is a pure
                // token swap at a known span, so it should cost `karac fix` one
                // edit rather than a human round-trip.
                //
                // `!=` never reaches here: the lexer emits `BangEqual` for it
                // (lexer.rs), so `Token::Bang` is always a standalone prefix
                // `!`. `vec![…]` is consumed on the postfix identifier path
                // before prefix parsing, so it never reaches this arm either.
                let bang_span = self.current_span();
                // RUST MACRO SYNTAX FIRST — B-2026-08-18-46. `println!("hi")` is
                // an `ident` `!` `(` with no gap between the name and the `!`,
                // and the `not` swap is flatly wrong for it: the replacement
                // needs a separator on the RIGHT (`not first`, never
                // `notfirst`) but there is none on the LEFT, so `karac fix`
                // silently rewrote `println!("hi");` to `printlnnot ("hi");` --
                // neither valid nor closer to valid. Kāra has no macros, so the
                // repair is to DELETE the `!` and leave an ordinary call.
                //
                // The abutment test is what separates the two: a real prefix
                // negation is preceded by an operator or keyword (`if !b`,
                // `= !b`), never by an identifier touching the `!`. `vec![…]`
                // never reaches here at all -- the postfix identifier path
                // consumes it before prefix parsing.
                if let Some(name) = self.macro_call_name_before_bang(&bang_span) {
                    self.report_macro_call(&name, bang_span);
                    self.advance();
                    // The arguments are a macro's, not an expression's
                    // (`matches!(x, P if g)` holds a pattern and a guard), so
                    // parsing them only cascades. Skip the bracketed group.
                    self.skip_bracketed_group();
                    return Some(Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span: self.span_from(&start),
                        kind: ExprKind::Error,
                    });
                }
                self.error(
                    "the `!` operator is not used in Kāra; use `not` for a bool, `~` for an \
                     integer's bitwise complement",
                );
                self.advance();
                // `not` is a word operator, so it needs a separator that `!`
                // did not: `!first` must become `not first`, never `notfirst`.
                // The operand's own start offset tells us whether the source
                // already has whitespace to reuse — no source text needed here.
                let spaced_already =
                    self.current_span().offset > bang_span.offset + bang_span.length;
                self.fix_edits.insert(
                    crate::resolver::SpanKey::from_span(&bang_span),
                    crate::resolver::TextEdit {
                        offset: bang_span.offset,
                        length: bang_span.length,
                        replacement: if spaced_already {
                            "not".to_string()
                        } else {
                            "not ".to_string()
                        },
                    },
                );
                let operand = self.parse_expr_bp(24)?;
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Unary {
                        op: UnaryOp::Not,
                        operand: Box::new(operand),
                    },
                })
            }
            Token::Tilde => {
                self.advance();
                let operand = self.parse_expr_bp(24)?;
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Unary {
                        op: UnaryOp::BitNot,
                        operand: Box::new(operand),
                    },
                })
            }
            Token::Star => {
                self.advance();
                let operand = self.parse_expr_bp(24)?; // same precedence as other unary ops
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Unary {
                        op: UnaryOp::Deref,
                        operand: Box::new(operand),
                    },
                })
            }
            // `&expr` / `&mut expr`: Rust's borrow operators. Kāra spells
            // them `ref expr` and `mut ref expr`; the edit rewrites the sigil
            // and the borrow parses as that, so one diagnostic stands for it
            // (B-2026-11-03-27). An argument's `&` is caught before this, in
            // the argument list, since an argument takes no borrow sigil.
            Token::Amp => {
                // Go's `p := &T{..}` / `let p = &T{..}`: the `=` of a `let`.
                let let_init = self.pos > 0
                    && matches!(self.tokens[self.pos - 1].token, Token::Equal)
                    && (0..self.pos - 1)
                        .rev()
                        .map(|i| &self.tokens[i].token)
                        .find(|t| {
                            matches!(
                                t,
                                Token::Let
                                    | Token::Semicolon
                                    | Token::LeftBrace
                                    | Token::RightBrace
                            )
                        })
                        .is_some_and(|t| matches!(t, Token::Let));
                self.advance();
                let is_mut = self.eat(&Token::Mut);
                let sigil = Span {
                    length: self.current_span().offset.saturating_sub(start.offset),
                    ..start
                };
                // `&format!(..)`: the macro reads as an error operand, so
                // whether it is one is decided before it is parsed.
                let format_macro = !is_mut
                    && matches!(self.peek_token_ref(), Token::Identifier { name, .. } if name == "format")
                    && matches!(self.peek_token_ref_at(1), Token::Bang);
                let operand = self.parse_expr_bp(24)?;
                // `&v[a..b]`: a range index is already a view, a `Slice[T]`
                // (design.md § Slices), so the edit drops the `&` rather than
                // borrowing the view (kata 1053).
                let view = !is_mut
                    && matches!(&operand.kind, ExprKind::Index { index, .. }
                        if matches!(index.kind, ExprKind::Range { .. }));
                // `Some(&1)`: a scalar literal is a value, and Kāra has no
                // borrow of one (`ref 1` is refused), so the edit drops the
                // `&` (kata 2085).
                let literal = !is_mut
                    && matches!(
                        &operand.kind,
                        ExprKind::Integer(..)
                            | ExprKind::Float(..)
                            | ExprKind::CharLit(_)
                            | ExprKind::ByteLit(_)
                            | ExprKind::Bool(_)
                    );
                // `for &(p, q) in &[(1, 1), (1, -1)]`: a list literal is a
                // new value, not a place, and `ref [..]` is refused, so the
                // edit drops the `&` (kata 1131, B-2026-11-12-3).
                let list = !is_mut
                    && matches!(
                        &operand.kind,
                        ExprKind::ArrayLiteral(_)
                            | ExprKind::PrefixCollectionLiteral { .. }
                            | ExprKind::RepeatLiteral { .. }
                    );
                // `t += &format!("..")`, `&s.to_string()`, `&"x"`: a call's
                // result or a string is a new value, and Kāra has no borrow
                // of a temporary (`ref f()` is refused, design.md §
                // Temporaries), so the edit drops the `&` and the value is
                // used as it is (B-2026-11-15-70).
                let temporary = format_macro
                    || (!is_mut
                        && matches!(
                            &operand.kind,
                            ExprKind::Call { .. }
                                | ExprKind::MethodCall { .. }
                                | ExprKind::StringLit(_)
                                | ExprKind::InterpolatedStringLit(_)
                        ));
                // B-2026-11-22-5: Go's `&T{..}` bound by a `let` is the
                // struct value itself, which the binding owns.
                let struct_value =
                    !is_mut && let_init && matches!(&operand.kind, ExprKind::StructLiteral { .. });
                let (message, kara) = if struct_value {
                    (
                        "`&T { .. }` is Go's pointer to a new struct: a Kāra `let` binds the \
                         struct value itself, `let p = T { .. }`, and passes it by borrow",
                        "",
                    )
                } else if is_mut {
                    (
                        "`&mut` is Rust syntax -- a borrow that writes is `mut ref place`",
                        "mut ref ",
                    )
                } else if temporary {
                    (
                        "`&` is Rust syntax -- a call's result or a string is a new value, not a \
                         place, and Kāra has no borrow of a temporary: use the value as it is",
                        "",
                    )
                } else if literal {
                    (
                        "`&` is Rust syntax -- a literal is a value and takes no borrow: \
                         Kāra compares and passes it as it is",
                        "",
                    )
                } else if list {
                    (
                        "`&` is Rust syntax -- a list literal is a new value, not a place, so it \
                         takes no borrow: Kāra iterates and passes it as it is",
                        "",
                    )
                } else if view {
                    (
                        "`&` is Rust syntax -- `v[a..b]` is already a view of `v`, a `Slice[T]`, \
                         so it takes no borrow",
                        "",
                    )
                } else {
                    ("`&` is Rust syntax -- a borrow is `ref place`", "ref ")
                };
                // `for x in &mut v`: a loop iterates for writing with
                // `v.iter_mut()`, which binds each item as a `mut ref`; the
                // item of `for x in mut ref v` is a shared `ref` (§4.6), so
                // the `mut ref` edit led to a loop that cannot write
                // (B-2026-11-20-14).
                if is_mut
                    && self.for_iterable_at == Some(start.offset)
                    && matches!(
                        &operand.kind,
                        ExprKind::Identifier(_)
                            | ExprKind::FieldAccess { .. }
                            | ExprKind::Index { .. }
                    )
                {
                    self.error_at(
                        "`&mut` is Rust syntax -- a `for` loop iterates for writing with \
                         `.iter_mut()`, which binds each item as a `mut ref`",
                        sigil,
                    );
                    let end = operand.span.offset + operand.span.length;
                    self.fix_diffs.insert(
                        crate::resolver::SpanKey::from_span(&sigil),
                        vec![
                            crate::resolver::TextEdit {
                                offset: sigil.offset,
                                length: sigil.length,
                                replacement: String::new(),
                            },
                            crate::resolver::TextEdit {
                                offset: end,
                                length: 0,
                                replacement: ".iter_mut()".to_string(),
                            },
                        ],
                    );
                    return Some(Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span: self.span_from(&start),
                        kind: ExprKind::Unary {
                            op: UnaryOp::MutRef,
                            operand: Box::new(operand),
                        },
                    });
                }
                self.error_at(message, sigil);
                self.fix_edits.insert(
                    crate::resolver::SpanKey::from_span(&sigil),
                    crate::resolver::TextEdit {
                        offset: sigil.offset,
                        length: sigil.length,
                        replacement: kara.to_string(),
                    },
                );
                if view || literal || list || temporary || struct_value {
                    return Some(operand);
                }
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Unary {
                        op: if is_mut {
                            UnaryOp::MutRef
                        } else {
                            UnaryOp::Ref
                        },
                        operand: Box::new(operand),
                    },
                })
            }
            // `ref expr` — shared borrow in expression position (design.md
            // § "Binding-extension exception"). Same binding power as the
            // other prefix operators, so `ref v[i]` borrows the ELEMENT
            // (postfix `[]` binds tighter) rather than borrowing `v` and
            // then indexing the reference.
            // NOT `ref |...|` / `ref ||...` — that spelling is the closure
            // capture-mode prefix (Rule 2½) and is handled by its own arm
            // further down. This arm sits EARLIER in `parse_prefix`, so
            // without the negative lookahead it would shadow that one and
            // parse the capture-mode prefix as a borrow of a closure value.
            Token::Ref if !matches!(self.peek_token_ref_at(1), Token::Pipe | Token::PipePipe) => {
                self.advance();
                let operand = self.parse_expr_bp(24)?;
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Unary {
                        op: UnaryOp::Ref,
                        operand: Box::new(operand),
                    },
                })
            }
            // `mut ref place` — the unique twin of `ref place` (core-semantics
            // §5.1). `mut ref |...|` is the closure capture prefix, handled
            // by its own arm below.
            Token::Mut
                if matches!(self.peek_token_ref_at(1), Token::Ref)
                    && !matches!(self.peek_token_ref_at(2), Token::Pipe | Token::PipePipe) =>
            {
                self.advance(); // mut
                self.advance(); // ref
                let operand = self.parse_expr_bp(24)?;
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Unary {
                        op: UnaryOp::MutRef,
                        operand: Box::new(operand),
                    },
                })
            }
            // `let s = mut place;` writes a call argument's marker where a
            // borrow is wanted; a call argument's `mut` is taken before its
            // expression is parsed, so one reaching here is never a marker.
            // The fix inserts the `ref` of `mut ref place` (core-semantics
            // §5.1, B-2026-11-04-1); the rest parses as that borrow.
            Token::Mut
                if !matches!(
                    self.peek_token_ref_at(1),
                    Token::Ref | Token::Pipe | Token::PipePipe
                ) =>
            {
                let at = self.current_span();
                self.error(
                    "`mut place` is the marker a call argument takes; a borrow for writing \
                     is `mut ref place` (core-semantics §5.1)",
                );
                self.fix_edits.insert(
                    crate::resolver::SpanKey::from_span(&at),
                    crate::resolver::TextEdit {
                        offset: at.offset + at.length,
                        length: 0,
                        replacement: " ref".to_string(),
                    },
                );
                self.advance(); // mut
                let operand = self.parse_expr_bp(24)?;
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Unary {
                        op: UnaryOp::MutRef,
                        operand: Box::new(operand),
                    },
                })
            }
            // Half-open ranges in prefix (start-less) position:
            //   `..expr`  → RangeTo[T]
            //   `..=expr` → RangeToInclusive[T]
            //   `..`      → RangeFull (when nothing follows)
            Token::DotDotEq => {
                self.advance();
                let end = self.parse_expr_bp(6)?; // range_bp + 1
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Range {
                        start: None,
                        end: Some(Box::new(end)),
                        inclusive: true,
                    },
                })
            }
            Token::DotDot => {
                self.advance();
                let has_rhs = !self.is_at_end() && !self.range_ends_here();
                let end = if has_rhs {
                    Some(Box::new(self.parse_expr_bp(6)?))
                } else {
                    None
                };
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Range {
                        start: None,
                        end,
                        inclusive: false,
                    },
                })
            }

            // A number literal the lexer refused with a fix (`0f64`, `1__0`):
            // its error and fix are reported once, and the parse goes on as
            // the fixed literal, so that what follows it (`vec![0f64; n]`)
            // is read as written rather than recovered, whose `;`
            // suggestions `karac fix` would apply (B-2026-11-19-27).
            Token::ErrorWithFix { fixed, .. } if fixed_number(fixed).is_some() => {
                let kind = fixed_number(fixed).expect("guarded");
                self.error("");
                self.advance();
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind,
                })
            }
            // Literals
            &Token::Integer(n, sfx) => {
                self.advance();
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Integer(n, sfx),
                })
            }
            // A magnitude past i64::MAX that reached here WITHOUT a unary
            // minus in front of it (the `Token::Minus` prefix arm folds that
            // case). B-2026-08-06-13.
            //
            // An UNSIGNED-SUFFIXED literal is legal here — the whole upper half
            // of u64 lives past i64::MAX (B-2026-08-06-16). It rides the same
            // i64 carrier every other integer uses, as the WRAPPED BIT PATTERN,
            // which is already how `u64.MAX` is represented at runtime; the
            // typechecker reads that payload back as a u64 when the suffix is
            // unsigned, and range-checks it against the unsigned bound.
            //
            // Every unsigned suffix is admitted, not just `u64`, so that
            // `18446744073709551615u8` gets the typechecker's precise
            // "out of range for 'u8' (expected 0..=255)" instead of a blanket
            // parse error. Only an unsigned suffix reaches this arm's fast
            // path — an i64-suffixed or unsuffixed magnitude still errors,
            // because nothing can represent it.
            &Token::IntegerOutOfRange(m, sfx) => {
                self.advance();
                // A 128-BIT suffix takes the magnitude POSITIVELY — no wrap
                // (B-2026-08-19-8 stage 3). The wrap below exists only because
                // a 64-bit-or-narrower unsigned value has to ride a signed
                // 64-bit carrier; `i128`/`u128` have room for the whole
                // `(i64::MAX, u64::MAX]` band as a plain positive number, and
                // wrapping it there would hand the typechecker a NEGATIVE
                // payload for a value that is not negative in its own width.
                //
                // Found by the stage-3 slice: `9223372036854775808i128` is in
                // that band, so it reached this arm, failed the unsigned test
                // (`i128` is signed) and was rejected outright — a literal the
                // declared type can represent perfectly well.
                if matches!(
                    sfx,
                    Some(crate::token::IntSuffix::I128) | Some(crate::token::IntSuffix::U128)
                ) {
                    if let Ok(v) = i128::try_from(m) {
                        return Some(Expr {
                            id: crate::ids::NodeId::DUMMY,
                            span: self.span_from(&start),
                            kind: ExprKind::Integer(v, sfx),
                        });
                    }
                    // Past `i128::MAX` but inside `u128` — the top half of the
                    // range, `(i128::MAX, u128::MAX]`. The positive form above
                    // has run out of room, so this band takes the SAME wrapped
                    // bit pattern the 64-bit unsigned band takes below, for the
                    // same reason: the carrier is signed and the value is not.
                    // `u128::MAX` becomes `-1`, which is exactly how it is
                    // represented at runtime, and the unsigned consumers read
                    // the bits back at width 128 (B-2026-08-19-23).
                    if matches!(sfx, Some(crate::token::IntSuffix::U128)) {
                        return Some(Expr {
                            id: crate::ids::NodeId::DUMMY,
                            span: self.span_from(&start),
                            kind: ExprKind::Integer(m as i128, sfx),
                        });
                    }
                }
                if matches!(
                    sfx,
                    Some(crate::token::IntSuffix::U8)
                        | Some(crate::token::IntSuffix::U16)
                        | Some(crate::token::IntSuffix::U32)
                        | Some(crate::token::IntSuffix::U64)
                        // B-2026-08-19-29 — `usize` is pointer-width, i.e. 64-bit
                        // here, so the whole `(i64::MAX, u64::MAX]` band is
                        // representable and rides the same signed carrier as
                        // `u64`. Without this the author who wrote a correct
                        // unsigned suffix was told to "add an unsigned suffix".
                        | Some(crate::token::IntSuffix::Usize)
                ) {
                    return Some(Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span: self.span_from(&start),
                        kind: ExprKind::Integer((m as i64).into(), sfx),
                    });
                }
                // An UNSUFFIXED magnitude takes its type from inference, and
                // the typechecker checks it against that type (design.md §3):
                // `let a: u64 = 0xFFFF_FFFF_FFFF_FFFF` is a `u64`, and the
                // same literal where nothing says otherwise is an `i64` it
                // does not fit. It rides positively, as a 128-bit-suffixed
                // one does, while it fits the `i128` carrier
                // (B-2026-10-15-54).
                if sfx.is_none() {
                    if let Ok(v) = i128::try_from(m) {
                        return Some(Expr {
                            id: crate::ids::NodeId::DUMMY,
                            span: self.span_from(&start),
                            kind: ExprKind::Integer(v, None),
                        });
                    }
                    // Past `i128::MAX`, only `u128` holds it, so it takes the
                    // `u128` suffix's wrapped carrier: no reader can take it
                    // for the negative number its bits spell. Whether its
                    // context allows a `u128` is the typechecker's call, by
                    // the mark (B-2026-11-13-28): `let h: u128 = 2^127` is
                    // accepted and `let x: i128 = 2^127` is out of range.
                    let span = self.span_from(&start);
                    self.unsuffixed_u128_literals
                        .insert(crate::resolver::SpanKey::from_span(&span));
                    return Some(Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span,
                        kind: ExprKind::Integer(m as i128, Some(crate::token::IntSuffix::U128)),
                    });
                }
                let span = self.span_from(&start);
                // A 128-bit-suffixed magnitude that reached here is out of
                // range for `i128`, not for `i64` — the generic message's
                // "add a u64 suffix" advice is flatly wrong for it, and the
                // only value in this band is `i128::MIN`'s magnitude, whose
                // repair is the unary minus the `Token::Minus` arm folds.
                let msg = if matches!(sfx, Some(crate::token::IntSuffix::I128)) {
                    format!(
                        "integer literal `{m}` is out of range for i128 \
                         (max 170141183460469231731687303715884105727); write \
                         `-170141183460469231731687303715884105728i128` for the \
                         negative bound, or use the `u128` suffix for a value in \
                         the upper half of u128"
                    )
                } else {
                    let unsigned = if m > u128::from(u64::MAX) {
                        "u128"
                    } else {
                        "u64"
                    };
                    format!(
                        "integer literal `{m}` is out of range for i64 \
                         (max 9223372036854775807); write `-9223372036854775808` \
                         for the negative bound, or use an unsigned suffix \
                         (`{m}{unsigned}`) for a value in the upper half of {unsigned}"
                    )
                };
                self.error_at(&msg, span);
                None
            }
            &Token::Float(n, sfx) => {
                self.advance();
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Float(n, sfx),
                })
            }
            &Token::CharLiteral(c) => {
                self.advance();
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::CharLit(c),
                })
            }
            &Token::ByteLiteral(b) => {
                self.advance();
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::ByteLit(b),
                })
            }
            // `b"..."` — its own node, because the `Array[u8, N]` type is
            // intrinsic to the literal; see `ExprKind::ByteStringLit`
            // (B-2026-08-20-37).
            Token::ByteStringLiteral(bytes) => {
                let bytes = bytes.clone();
                self.advance();
                let span = self.span_from(&start);
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span,
                    kind: ExprKind::ByteStringLit(bytes),
                })
            }
            Token::StringLiteral(s) => {
                let s = s.clone();
                self.advance();
                let span = self.span_from(&start);
                if s.contains('$') {
                    self.note_dollar_literal(span);
                }
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span,
                    kind: ExprKind::StringLit(s),
                })
            }
            &Token::CStringLiteral {
                ref bytes,
                source_len,
            } => {
                // `c"..."` C-string literal — bytes come from the lexer
                // without the trailing NUL; codegen appends it at the
                // global-constant emission site. Spec: design.md §
                // C-String Literals (v60 item 18); tracker:
                // phase-5-diagnostics line 587.
                let bytes = bytes.clone();
                self.advance();
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::CStringLit { bytes, source_len },
                })
            }
            Token::InterpolatedStringLiteral(raw_parts) => {
                let raw_parts = raw_parts.clone();
                self.advance();
                let mut parsed_parts = Vec::with_capacity(raw_parts.len());
                for part in raw_parts {
                    match part {
                        crate::token::InterpolationPart::Text(t) => {
                            parsed_parts.push(crate::ast::ParsedInterpolationPart::Text(t));
                        }
                        crate::token::InterpolationPart::Expr {
                            raw,
                            offset,
                            line,
                            column,
                        } => {
                            // Split a trailing format specifier `{expr:spec}` off
                            // the hole at the first depth-0 single `:` (Phase 8
                            // format specifiers). `expr` stays the PREFIX of
                            // `raw`, so its bytes still start at `offset` and the
                            // span rebasing below is unaffected; `spec` is carried
                            // on the parsed part and applied at format time.
                            let (expr_src, spec) = split_format_spec(&raw);
                            // Validate the specifier now so a malformed spec is a
                            // COMPILE error, not a silently-dropped surprise.
                            if let Some(s) = &spec {
                                if let Err(msg) = crate::format_spec::FormatSpec::parse(s) {
                                    self.report_bad_spec(s, &msg, &raw, offset, line, column);
                                }
                            }
                            // Re-parse the interpolation hole as a standalone
                            // expression by wrapping it in a synthetic fn. The
                            // re-parse produces spans relative to that wrapper;
                            // the lexer recorded the hole's absolute source
                            // `(offset, line, column)`, so `shift_expr_spans`
                            // rebases every sub-span back to absolute
                            // coordinates — making the `(offset, length)`
                            // SpanKey unique across f-strings (B-2026-06-09-1)
                            // and the line/column correct for diagnostics that
                            // point into the hole (B-2026-06-09-1a).
                            // design.md §3 "No nesting": an f-string inside a
                            // hole. 0.8.x reports it as `deprecated` (the type
                            // checker, from `Program::nested_fstrings`), since
                            // programs written against 0.8.0 use it
                            // (B-2026-11-06-18).
                            self.record_nested_fstrings(&expr_src, spec.is_none(), offset);
                            let wrapper = format!("fn __interp__() {{ {}; }}", expr_src);
                            let result = crate::parse(&wrapper);
                            // B-2026-08-11-5: a `ParseResult` has THREE fields
                            // and this arm used to read only `program`, so every
                            // diagnostic and fix-edit the nested parse produced
                            // was destroyed here. Two things went wrong with
                            // that. A hard syntax error fell to the `Text`
                            // fallback below and re-emitted the malformed source
                            // as literal characters — `f"typo={n.}"` printed
                            // `typo={n.}` on all three backends with
                            // `All checks passed`, which the 3-backend
                            // differential oracle cannot catch because all three
                            // agree. And a RECOVERABLE error vanished, so rules
                            // enforced in statement position went unenforced one
                            // character inside a hole (`f"{takes(ref xs)}"`
                            // compiled, while the same call outside did not).
                            //
                            // Rebase both onto the enclosing source with the
                            // same deltas the expression itself gets. `SpanKey`
                            // and `TextEdit` are offset-keyed, so they need only
                            // the offset half — but it must be the SAME offset
                            // arithmetic, hence the shared helper.
                            let nested_errors = result.errors.len();
                            for mut err in result.errors {
                                crate::span_visitor::shift_interp_span(
                                    &mut err.span,
                                    offset,
                                    line,
                                    column,
                                );
                                self.errors.push(err);
                            }
                            for (key, mut edit) in result.fix_edits {
                                // The map is keyed by the DIAGNOSTIC's span
                                // (`SpanKey::from_span(diag_span)`), which is not
                                // the edit's own range — `record_call_site_mode_
                                // deletion` deletes the token while keying on the
                                // error. So both need rebasing, separately;
                                // deriving the key from the edit instead loses
                                // the association and `karac fix` silently finds
                                // no replacement for the diagnostic.
                                let mut key_span = crate::token::Span {
                                    offset: key.0,
                                    length: key.1,
                                    line,
                                    column,
                                };
                                let mut edit_span = crate::token::Span {
                                    offset: edit.offset,
                                    length: edit.length,
                                    line,
                                    column,
                                };
                                crate::span_visitor::shift_interp_span(
                                    &mut key_span,
                                    offset,
                                    line,
                                    column,
                                );
                                crate::span_visitor::shift_interp_span(
                                    &mut edit_span,
                                    offset,
                                    line,
                                    column,
                                );
                                edit.offset = edit_span.offset;
                                self.fix_edits.insert(
                                    crate::resolver::SpanKey(key_span.offset, key_span.length),
                                    edit,
                                );
                            }
                            // Same rebase for the multi-edit channel. It has
                            // no producer reachable from inside a hole today,
                            // but dropping it here is exactly the B-2026-08-11-5
                            // failure — a side-channel silently emptied by the
                            // sub-parse — and a half-rebased WRAP would be worse
                            // than a lost one, so both halves move together.
                            for (key, mut edits) in result.fix_diffs {
                                let mut key_span = crate::token::Span {
                                    offset: key.0,
                                    length: key.1,
                                    line,
                                    column,
                                };
                                crate::span_visitor::shift_interp_span(
                                    &mut key_span,
                                    offset,
                                    line,
                                    column,
                                );
                                for edit in &mut edits {
                                    let mut edit_span = crate::token::Span {
                                        offset: edit.offset,
                                        length: edit.length,
                                        line,
                                        column,
                                    };
                                    crate::span_visitor::shift_interp_span(
                                        &mut edit_span,
                                        offset,
                                        line,
                                        column,
                                    );
                                    edit.offset = edit_span.offset;
                                }
                                self.fix_diffs.insert(
                                    crate::resolver::SpanKey(key_span.offset, key_span.length),
                                    edits,
                                );
                            }
                            // The `ref name` marks (§4.6) are offset-keyed
                            // too; without them a `ref` binding inside a hole
                            // reads as a move, and `karac fix` writes the
                            // `ref` again on every pass.
                            let shift_key = |k: crate::resolver::SpanKey| {
                                let mut sp = crate::token::Span {
                                    offset: k.0,
                                    length: k.1,
                                    line,
                                    column,
                                };
                                crate::span_visitor::shift_interp_span(
                                    &mut sp, offset, line, column,
                                );
                                crate::resolver::SpanKey(sp.offset, sp.length)
                            };
                            for k in &result.program.ref_binding_spans {
                                self.ref_binding_spans.insert(shift_key(*k));
                            }
                            for k in &result.program.mut_ref_binding_spans {
                                self.mut_ref_binding_spans.insert(shift_key(*k));
                            }
                            for k in &result.program.unsuffixed_u128_literals {
                                self.unsuffixed_u128_literals.insert(shift_key(*k));
                            }
                            // An index cast in a hole, `f"{v[k as usize]}"`, is
                            // linted and fixed as one outside it
                            // (B-2026-12-02-215).
                            for k in &result.program.index_casts {
                                self.index_casts.insert(shift_key(*k));
                            }
                            // A `vec![..]` in a hole warns and is fixed as
                            // one outside it, and `karac fmt` prints it back
                            // as written, not as `Vec[..]`.
                            for (k, edit) in &result.program.vec_macro_literals {
                                let moved = edit.as_ref().map(|e| {
                                    let m = shift_key(crate::resolver::SpanKey(e.offset, e.length));
                                    crate::resolver::TextEdit {
                                        offset: m.0,
                                        length: m.1,
                                        replacement: e.replacement.clone(),
                                    }
                                });
                                self.vec_macro_literals.insert(shift_key(*k), moved);
                            }
                            // A prefix collection literal in a hole warns
                            // and is fixed as one outside it (B-2026-11-16-255).
                            for (k, fix) in &result.program.prefix_collection_literals {
                                let shift_edit = |e: &crate::resolver::TextEdit| {
                                    let moved =
                                        shift_key(crate::resolver::SpanKey(e.offset, e.length));
                                    crate::resolver::TextEdit {
                                        offset: moved.0,
                                        length: moved.1,
                                        replacement: e.replacement.clone(),
                                    }
                                };
                                self.prefix_collection_literals.insert(
                                    shift_key(*k),
                                    crate::ast::PrefixLiteralFix {
                                        type_name: fix.type_name.clone(),
                                        fix: fix.fix.as_ref().map(shift_edit),
                                        typed_fix: fix.typed_fix.as_ref().map(shift_edit),
                                    },
                                );
                            }
                            // `Box.new(e)` in a hole is fixed to `e` as it is
                            // outside one (B-2026-11-14-8).
                            for (at, edit) in &result.program.rust_box_new {
                                let at = shift_key(crate::resolver::SpanKey(*at, 0)).0;
                                let moved =
                                    shift_key(crate::resolver::SpanKey(edit.offset, edit.length));
                                self.rust_box_new.insert(
                                    at,
                                    crate::resolver::TextEdit {
                                        offset: moved.0,
                                        length: moved.1,
                                        replacement: edit.replacement.clone(),
                                    },
                                );
                            }
                            // `std.random.next_u64()` in a hole is reported
                            // and fixed as one outside it (B-2026-11-20-108).
                            for (at, (message, edit, import)) in &result.program.rust_std_paths {
                                let at = shift_key(crate::resolver::SpanKey(*at, 0)).0;
                                let moved =
                                    shift_key(crate::resolver::SpanKey(edit.offset, edit.length));
                                self.hole_rust_std_paths.insert(
                                    at,
                                    (
                                        message.clone(),
                                        crate::resolver::TextEdit {
                                            offset: moved.0,
                                            length: moved.1,
                                            replacement: edit.replacement.clone(),
                                        },
                                        import.clone(),
                                    ),
                                );
                            }
                            for (k, at) in &result.program.ref_binding_keywords {
                                let key = shift_key(*k);
                                let kw = shift_key(crate::resolver::SpanKey(*at, 0)).0;
                                self.ref_binding_keywords.insert(key, kw);
                            }
                            let expr = result.program.items.into_iter().find_map(|item| {
                                if let crate::ast::Item::Function(f) = item {
                                    f.body.stmts.into_iter().find_map(|s| {
                                        if let crate::ast::StmtKind::Expr(e) = s.kind {
                                            Some(e)
                                        } else {
                                            None
                                        }
                                    })
                                } else {
                                    None
                                }
                            });
                            if let Some(mut e) = expr {
                                crate::span_visitor::shift_expr_spans(&mut e, offset, line, column);
                                parsed_parts.push(crate::ast::ParsedInterpolationPart::Expr(
                                    Box::new(e),
                                    spec,
                                ));
                            } else {
                                // The hole did not parse. Do NOT fall back to
                                // emitting the malformed source as literal text
                                // — that fallback is what turned a syntax error
                                // into silently-wrong output. With the rebase
                                // above, the nested parse has normally already
                                // produced the precise diagnostic, so the hole
                                // is simply dropped from the parts list and the
                                // program fails to compile, as it should.
                                //
                                // If the nested parse somehow produced NO
                                // diagnostic, say so here rather than let the
                                // hole disappear without a word: silence is the
                                // exact failure this row is about, and a
                                // hole that neither parses nor explains itself
                                // would reintroduce it in a new shape.
                                if nested_errors == 0 {
                                    self.error(&format!(
                                        "could not parse interpolation `{{{}}}`",
                                        raw
                                    ));
                                }
                            }
                        }
                    }
                }
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::InterpolatedStringLit(parsed_parts),
                })
            }
            Token::True => {
                self.advance();
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Bool(true),
                })
            }
            Token::False => {
                self.advance();
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Bool(false),
                })
            }

            // self / Self
            Token::SelfValue => {
                self.advance();
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::SelfValue,
                })
            }
            Token::SelfType => {
                self.rewrite_rust_self_path();
                self.advance();
                // Rust's `Self { x }` constructor. Kāra writes a struct
                // literal with the type's name; in an `impl` the name is
                // known, so say so and offer it as the fix, then parse the
                // literal as the fixed text would (B-2026-11-07-42).
                let impl_name = self
                    .impl_self_name
                    .clone()
                    .filter(|_| self.looks_like_struct_literal_at(self.pos));
                if let Some(name) = impl_name {
                    self.error_at(
                        &format!(
                            "`Self {{ .. }}` is Rust's struct literal: Kāra writes the type's \
                             name, `{name} {{ .. }}`"
                        ),
                        start,
                    );
                    self.fix_edits.insert(
                        crate::resolver::SpanKey::from_span(&start),
                        crate::resolver::TextEdit {
                            offset: start.offset,
                            length: start.length,
                            replacement: name.clone(),
                        },
                    );
                    return self.parse_struct_literal_body(vec![name], &start);
                }
                // `Self.Rect { w: 1, h: 2 }`: a struct-like variant of the
                // type the `impl` is for, which the desugar names
                // (B-2026-11-18-40).
                if self.check(&Token::Dot)
                    && matches!(self.peek_token_ref_at(1), Token::Identifier { .. })
                    && self.looks_like_struct_literal_at(self.pos + 2)
                {
                    self.advance();
                    let variant = self.expect_identifier()?;
                    return self
                        .parse_struct_literal_body(vec!["Self".to_string(), variant], &start);
                }
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::SelfType,
                })
            }

            // Block expression. Its braces delimit it, so a struct literal
            // inside one parses normally even in a condition head
            // (`for v in { CountUp { current: 0 } } { .. }`).
            Token::LeftBrace => {
                let block = self.with_struct_literals(Self::parse_block)?;
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: block.span,
                    kind: ExprKind::Block(block),
                })
            }

            // `comptime { ... }` block expression (deferred.md § Comptime,
            // form 2). The block runs at compile time and its value is
            // spliced in. Only the block form is an expression — `comptime`
            // not followed by `{` is a parse error here.
            Token::Comptime => {
                let start = self.current_span();
                self.advance(); // consume `comptime`
                let block = self.expect_keyword_block("comptime")?;
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Comptime(block),
                })
            }

            // Attribute-prefixed loop expression — `#[par_order_free] while
            // ... { }` / `#[par_order_free] for ... { }` / `#[par_order_free]
            // loop { }`. At Phase 1 the only recognised attribute name is
            // `par_order_free` (opt-in for the upcoming collect-style
            // reduction lowering, per docs/implementation_checklist/
            // phase-7-codegen.md "collect-style if-cond push reduction"
            // follow-on), with `par_unordered` accepted as its deprecated
            // pre-rename spelling (B-2026-07-29-30; see
            // `Attribute::is_par_order_free`). Other attribute names and
            // non-loop expressions following the attribute block are
            // rejected with a focused diagnostic. Labeled loops with
            // attributes (`#[par_order_free] my_label: while ...`) are
            // deferred to a follow-up slice — the unlabeled case is the
            // only one the analyzer / codegen will recognise in Phase 2.
            Token::Pound => {
                let attr_start = self.current_span();
                let attributes = self.parse_attributes();
                // A codegen-hint attribute (`#[inline]` / `#[inline(always)]`
                // / `#[inline(never)]` / `#[cold]`) is only valid on a named
                // function; a closure is not one (closures are inlined by the
                // dispatch lowering). Detect the closure that follows and
                // reject with the focused diagnostic, then recover by parsing
                // the closure so the rest of the expression still parses.
                let next_is_closure = self.peeks_closure_start();
                let mut recover_closure = false;
                for attr in &attributes {
                    if next_is_closure {
                        if let Some(name) = attr.codegen_hint_name() {
                            recover_closure = true;
                            self.errors.push(ParseError {
                                kind: crate::parser::ParseErrorKind::Syntax,
                                message: format!(
                                    "error[E_CODEGEN_HINT_ON_CLOSURE]: `#[{name}]` cannot \
                                     apply to a closure; codegen hints attach to named \
                                     functions. Closures are inlined by the dispatch \
                                     lowering when they cross a closure-typed parameter — \
                                     move the hint onto a named `fn` if you need it."
                                ),
                                span: attr.span,
                            });
                            continue;
                        }
                    }
                    if !attr.is_par_order_free() {
                        let name = attr.path.join("::");
                        self.errors.push(ParseError {
                            kind: crate::parser::ParseErrorKind::Syntax,
                            message: format!(
                                "attribute `#[{name}]` is not valid on a loop expression; \
                                 only `#[par_order_free]` is recognised here"
                            ),
                            span: attr.span,
                        });
                    }
                }
                if recover_closure {
                    // Attributes are consumed; re-enter the prefix parser to
                    // parse the closure expression that follows.
                    return self.parse_prefix();
                }
                match self.peek_token_ref() {
                    Token::While => self.parse_while_expr_with_label_and_attrs(None, attributes),
                    Token::For => self.parse_for_expr_with_label_and_attrs(None, attributes),
                    Token::Loop => {
                        self.advance(); // consume `loop`
                        let body = self.parse_block()?;
                        Some(Expr {
                            id: crate::ids::NodeId::DUMMY,
                            span: self.span_from(&attr_start),
                            kind: ExprKind::Loop {
                                label: None,
                                body,
                                attributes,
                            },
                        })
                    }
                    _ => {
                        self.errors.push(ParseError {
                            kind: crate::parser::ParseErrorKind::Syntax,
                            message: "expected `while`, `for`, or `loop` after attribute \
                                      block; loop attributes do not apply to other \
                                      expression kinds, and a labeled loop \
                                      (`#[par_order_free] label: while ...`) does not take \
                                      them in 0.8"
                                .to_string(),
                            span: self.span_from(&attr_start),
                        });
                        None
                    }
                }
            }

            // If expression
            Token::If => self.parse_if_expr(),

            // Match expression
            Token::Match => self.parse_match_expr(),

            // While expression
            Token::While => self.parse_while_expr(),

            // For expression
            Token::For => self.parse_for_expr(),

            // Loop expression
            Token::Loop => {
                self.advance();
                let body = self.expect_keyword_block("loop")?;
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Loop {
                        label: None,
                        body,
                        attributes: Vec::new(),
                    },
                })
            }

            // Return
            Token::Return => {
                self.advance();
                let value = if !self.check(&Token::Semicolon)
                    && !self.check(&Token::RightBrace)
                    && !self.check(&Token::Comma)
                {
                    let first = self.parse_expression()?;
                    Some(Box::new(self.mend_go_multi_return(first)?))
                } else {
                    None
                };
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Return(value),
                })
            }

            // `'outer: loop { .. }` / `'outer: { .. }` — a labeled loop or block.
            Token::Label(name) => {
                let name = name.clone();
                self.advance();
                if self.check(&Token::Colon) && self.is_loop_label() {
                    self.advance(); // consume ':'
                    return self.parse_labeled_after_colon(name, start);
                }
                self.error_at(
                    &format!(
                        "a label is followed by `:` and a loop or block: \
                         `'{name}: loop {{ .. }}`"
                    ),
                    start,
                );
                None
            }

            // Break
            Token::Break => {
                self.advance();
                // break label [expr] | break [expr]
                let (label, value) = self.parse_break_args();
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Break { label, value },
                })
            }

            // Continue
            Token::Continue => {
                self.advance();
                // continue label | continue
                let (label, label_span) = self.parse_continue_label();
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Continue { label, label_span },
                })
            }

            // Unsafe block
            Token::Unsafe => {
                self.advance();
                let block = self.expect_keyword_block("unsafe")?;
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Unsafe(block),
                })
            }

            // Try block (`try { ... }`) — v60 item 42 / design.md § Error
            // Handling > Try Blocks. v1 parses the form; the typechecker
            // pipeline (`?`-retargeting against the block, error-type
            // unification, From-chain coercion) lands in P1.
            Token::Try => {
                self.advance();
                let block = self.expect_keyword_block("try")?;
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Try(block),
                })
            }

            // `select { pat = op => body, .., default => body }`
            // (core-semantics §11.11): parsed as a `match` on the marker
            // `__select`, whose arms hold each op as their guard, so every
            // phase before the desugar sees a node it already knows
            // (`crate::select_desugar`).
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "select"
                && !self.keyword_block_is_name
                && matches!(self.peek_token_ref_at(1), Token::LeftBrace) =>
            {
                self.parse_select_expr()
            }

            // Seq block
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "seq"
                && !self.keyword_block_is_name
                && matches!(self.peek_token_ref_at(1), Token::LeftBrace) =>
            {
                self.advance();
                let block = self.expect_keyword_block("seq")?;
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Seq(block),
                })
            }

            // Par block
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "par"
                && ((matches!(self.peek_token_ref_at(1), Token::LeftBrace)
                    && !self.keyword_block_is_name)
                    || matches!(self.peek_token_ref_at(1), Token::For)
                    || self.par_limit_then_for()) =>
            {
                self.advance();
                if !self.check(&Token::LeftBrace) {
                    return self.parse_par_for(start);
                }
                let block = if self.par_block_lists_branches() {
                    self.parse_par_branches()?
                } else {
                    self.expect_keyword_block("par")?
                };
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Par(block),
                })
            }

            // Lock block — `lock <place> [alias] { body }`. The place is a
            // `Mutex[T]`-typed location: a binding name (`m`) or a field path
            // (`self.state`, `node.lock`). Parse the base (`self` or an
            // identifier) followed by a `.field` chain; a trailing identifier
            // with NO leading `.` is the optional alias. The `.` vs bare-IDENT
            // distinction disambiguates `lock a.b c { }` (alias `c`) from
            // `lock a.b.c { }` (the path continues).
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "lock"
                && matches!(
                    self.peek_token_ref_at(1),
                    Token::Identifier { .. } | Token::SelfValue
                ) =>
            {
                self.advance();
                let place_start = self.current_span();
                let mut place = if self.check(&Token::SelfValue) {
                    self.advance();
                    Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span: self.span_from(&place_start),
                        kind: ExprKind::SelfValue,
                    }
                } else {
                    let name = self.expect_identifier()?;
                    Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span: self.span_from(&place_start),
                        kind: ExprKind::Identifier(name),
                    }
                };
                while self.check(&Token::Dot) {
                    self.advance();
                    let field = self.expect_identifier()?;
                    place = Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span: self.span_from(&place_start),
                        kind: ExprKind::FieldAccess {
                            object: Box::new(place),
                            field,
                        },
                    };
                }
                let alias = if !self.check(&Token::LeftBrace) {
                    Some(self.expect_identifier()?)
                } else {
                    None
                };
                let body = self.parse_block()?;
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Lock {
                        mutex: Box::new(place),
                        alias,
                        body,
                    },
                })
            }

            // `providers { R => e, ... } in { body }` is parsed as a
            // contextual keyword: see `parse_identifier_expr`'s
            // name == "providers" dispatch. The lexer no longer reserves
            // `providers` as a token, so module names / function names /
            // variable bindings can use the bareword freely.
            //
            // Pipe placeholder: _ in expression position (for use in pipe argument lists)
            Token::Underscore => {
                self.advance();
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::PipePlaceholder,
                })
            }

            // Closure: |params| expr — bare form runs per-capture-path
            // inference (Rule 2½). The three explicit prefixes (`own` / `ref`
            // / `mut ref`) pin every captured path to the declared mode.
            Token::Pipe | Token::PipePipe => self.parse_closure(None, None),

            // `own |...|` — explicit capture-by-value prefix (Rule 2½). Same
            // lookahead rule as the borrow prefixes: only consume `own` when a
            // closure follows, since `own` may appear elsewhere in v2+.
            Token::Identifier { name, raw: false }
                if name == "own"
                    && matches!(self.peek_token_ref_at(1), Token::Pipe | Token::PipePipe) =>
            {
                let prefix_start = self.current_span();
                self.advance();
                let prefix_span = self.span_from(&prefix_start);
                self.parse_closure(Some(CaptureMode::Own), Some(prefix_span))
            }

            // `ref |...|` — explicit borrow-mode prefix (Rule 2½). The prefix
            // is closure-only; in any non-closure position the `ref` keyword
            // retains its existing meaning and is not consumed here. We peek
            // for a following `|` / `||` before committing.
            Token::Ref if matches!(self.peek_token_ref_at(1), Token::Pipe | Token::PipePipe) => {
                let prefix_start = self.current_span();
                self.advance();
                let prefix_span = self.span_from(&prefix_start);
                self.parse_closure(Some(CaptureMode::Ref), Some(prefix_span))
            }

            // `mut ref |...|` — explicit mutable-borrow prefix (Rule 2½).
            // Same lookahead rule as `ref`: only consume the `mut` token when
            // the full `mut ref |` / `mut ref ||` shape is visible.
            Token::Mut
                if matches!(self.peek_token_ref_at(1), Token::Ref)
                    && matches!(self.peek_token_ref_at(2), Token::Pipe | Token::PipePipe) =>
            {
                let prefix_start = self.current_span();
                self.advance(); // mut
                self.advance(); // ref
                let prefix_span = self.span_from(&prefix_start);
                self.parse_closure(Some(CaptureMode::MutRef), Some(prefix_span))
            }

            // `move |...|` is Rust's idiom, not Kāra's. Kāra has no capture
            // prefix at all (core semantics §9.6, which removed `own |...|`
            // too): captures are inferred from the body. The fix deletes
            // `move`, and the rest parses as a bare closure (B-2026-11-03-4).
            Token::Move if matches!(self.peek_token_ref_at(1), Token::Pipe | Token::PipePipe) => {
                let at = self.current_span();
                self.error(
                    "error[E_MOVE_NOT_USED]: the `move` keyword is not used in Kāra: delete it. A closure's captures \
                     are inferred from its body (core semantics §9.6); clone a value before \
                     the closure to give the closure its own copy",
                );
                let idx = self.pos;
                self.record_token_range_deletion(idx, idx + 1, &at);
                self.advance();
                self.parse_closure(None, None)
            }

            // Parenthesized expression or tuple. A struct literal nested in a
            // restricted (condition) position parses normally inside the parens.
            Token::LeftParen => self.with_struct_literals(Self::parse_paren_or_tuple),

            // Array literal: [expr, expr, ...] (struct literals unrestricted).
            Token::LeftBracket => self.with_struct_literals(Self::parse_array_literal),

            // Identifier (possibly path, struct literal, or function call)
            Token::Identifier { .. } => self.parse_identifier_expr(),

            _ => {
                if self.recover_keyword_as_ident("expression") {
                    return self.parse_identifier_expr();
                }
                self.error_unexpected_ident("expression");
                None
            }
        }
    }

    /// `if let P = v and c { .. }` is Rust's let-chain, which Kāra does not
    /// have: the scrutinee parses as `v and c`, and the checker then reported
    /// a `bool` operand error and a pattern-against-`bool` mismatch with no
    /// word about the shape (B-2026-11-06-39). Say what it is, and with no
    /// `else` (where nesting keeps the meaning) offer the nested `if`.
    ///
    /// `while let P = v and c { .. }` (`is_while`) is the same shape and was
    /// not refused at all (B-2026-11-21-71). Its nesting is a guard that leaves the
    /// loop: `while let P = v { if not (c) { break; } .. }`, which stops
    /// where the chain stops, on the first pass `c` is false.
    fn refuse_let_chain(
        &mut self,
        value: &Expr,
        then_block: &Block,
        fixable: bool,
        is_while: bool,
    ) {
        let mut e = value;
        let (scrutinee, rest_start) = loop {
            match &e.kind {
                ExprKind::Binary {
                    op: BinOp::And,
                    left,
                    right,
                } => match &left.kind {
                    ExprKind::Binary { op: BinOp::And, .. } => e = left,
                    _ => break (left.as_ref(), right.span.offset),
                },
                _ => return,
            }
        };
        let at = value.span;
        if is_while {
            self.error_at(
                "`while let` cannot be joined with `and`: Kāra has no let-chains, so the \
                 pattern is matched against the whole `.. and ..` condition; test the rest \
                 first thing in the body instead: \
                 `while let P = v { if not (cond) { break; } .. }`. Let-chains are \
                 deferred (docs/deferred.md § `if let` Chains)",
                at,
            );
            let end = scrutinee.span.offset + scrutinee.span.length;
            let value_end = value.span.offset + value.span.length;
            self.fix_diffs.insert(
                crate::resolver::SpanKey::from_span(&at),
                vec![
                    crate::resolver::TextEdit {
                        offset: value_end,
                        length: then_block.span.offset + 1 - value_end,
                        replacement: ") { break; }".to_string(),
                    },
                    crate::resolver::TextEdit {
                        offset: end,
                        length: rest_start - end,
                        replacement: " { if not (".to_string(),
                    },
                ],
            );
            return;
        }
        self.error_at(
            "`if let` cannot be joined with `and`: Kāra has no let-chains, so the \
             pattern is matched against the whole `.. and ..` condition; nest the \
             test instead: `if let P = v { if cond { .. } }`. Let-chains are deferred \
             (docs/deferred.md § `if let` Chains)",
            at,
        );
        if !fixable {
            return;
        }
        let end = scrutinee.span.offset + scrutinee.span.length;
        let block_end = then_block.span.offset + then_block.span.length;
        self.fix_diffs.insert(
            crate::resolver::SpanKey::from_span(&at),
            vec![
                crate::resolver::TextEdit {
                    offset: end,
                    length: rest_start - end,
                    replacement: " { if ".to_string(),
                },
                crate::resolver::TextEdit {
                    offset: block_end,
                    length: 0,
                    replacement: " }".to_string(),
                },
            ],
        );
    }

    fn parse_if_expr(&mut self) -> Option<Expr> {
        let start = self.current_span();
        self.expect(&Token::If)?;
        self.mend_swift_if_let();

        // if let pattern = value { ... }
        if self.check(&Token::Let) {
            self.advance();
            let m0 = self.pattern_muts.len();
            let a0 = self.amp_sigils.len();
            let pattern = self.parse_pattern()?;
            let muts = self.take_pattern_muts(m0);
            self.expect(&Token::Equal)?;
            let value = self.parse_condition_expr()?;
            self.clone_through_some_amp(a0, &pattern, &value);
            let then_block = self.parse_block()?;
            self.fix_pattern_muts(muts, then_block.span, true);
            // A literal or binding pattern can match a `bool` (`if let true
            // = a and b`), so only the other shapes are a let-chain.
            if !matches!(
                pattern.kind,
                PatternKind::Literal(_) | PatternKind::Binding(_) | PatternKind::Wildcard
            ) {
                let has_else = self.check(&Token::Else);
                self.refuse_let_chain(&value, &then_block, !has_else, false);
            }
            let else_branch = if self.eat_else_or_elif() {
                if self.check(&Token::If) {
                    Some(Box::new(self.parse_if_expr()?))
                } else {
                    let block = self.parse_block()?;
                    Some(Box::new(Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span: block.span,
                        kind: ExprKind::Block(block),
                    }))
                }
            } else {
                None
            };
            return Some(Expr {
                id: crate::ids::NodeId::DUMMY,
                span: self.span_from(&start),
                kind: ExprKind::IfLet {
                    pattern,
                    value: Box::new(value),
                    then_block,
                    else_branch,
                },
            });
        }

        let condition = self.parse_condition_expr()?;
        let then_block = self.parse_block()?;
        let else_branch = if self.eat_else_or_elif() {
            if self.check(&Token::If) {
                Some(Box::new(self.parse_if_expr()?))
            } else {
                let block = self.parse_block()?;
                Some(Box::new(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: block.span,
                    kind: ExprKind::Block(block),
                }))
            }
        } else {
            None
        };
        Some(Expr {
            id: crate::ids::NodeId::DUMMY,
            span: self.span_from(&start),
            kind: ExprKind::If {
                condition: Box::new(condition),
                then_block,
                else_branch,
            },
        })
    }

    fn parse_match_expr(&mut self) -> Option<Expr> {
        let start = self.current_span();
        self.expect(&Token::Match)?;
        let saved = self.keyword_block_is_name;
        self.keyword_block_is_name = true;
        let scrutinee = self.parse_expression();
        self.keyword_block_is_name = saved;
        let scrutinee = scrutinee?;
        self.expect(&Token::LeftBrace)?;

        let mut arms = Vec::new();
        while !self.check(&Token::RightBrace)
            && !self.is_at_end()
            && self.unclosed_item_at != Some(self.pos)
        {
            let arm_start = self.current_span();
            let m0 = self.pattern_muts.len();
            let pattern = self.parse_pattern()?;
            let muts = self.take_pattern_muts(m0);

            let guard = if self.eat(&Token::If) {
                Some(self.parse_expression()?)
            } else {
                None
            };

            // A missing `=>` (or `=` / `->` written for it) is reported once
            // and the arm's body read on as if it were there, rather than the
            // arm failing and its body cascading into a second error.
            if !self.check(&Token::FatArrow)
                && !matches!(
                    self.peek_token_ref(),
                    Token::Comma | Token::RightBrace | Token::Semicolon | Token::EOF
                )
            {
                let _ = self.expect(&Token::FatArrow);
                if matches!(self.peek_token_ref(), Token::Equal | Token::Arrow) {
                    self.advance();
                }
            } else {
                self.expect(&Token::FatArrow)?;
            }

            let body_is_block = self.check(&Token::LeftBrace);
            let body = if body_is_block {
                let block = self.parse_block()?;
                Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: block.span,
                    kind: ExprKind::Block(block),
                }
            } else {
                let expr = self.parse_expression()?;
                self.recover_assignment_arm_body(expr)
            };
            self.fix_pattern_muts(muts, body.span, body_is_block);

            arms.push(MatchArm {
                pattern,
                guard,
                body,
                span: self.span_from(&arm_start),
            });

            // Comma is required after non-block arm bodies, optional after
            // block-bodied arms (mirrors Rust's match arm grammar).
            if !self.eat(&Token::Comma) && !body_is_block {
                break;
            }
        }
        // An arm body whose `}` was missing closes at the item that follows
        // (`unclosed_item_at`), and so does the match.
        if self.unclosed_item_at != Some(self.pos) {
            self.expect(&Token::RightBrace)?;
        }

        Some(Expr {
            id: crate::ids::NodeId::DUMMY,
            span: self.span_from(&start),
            kind: ExprKind::Match {
                scrutinee: Box::new(scrutinee),
                arms,
            },
        })
    }

    /// `select { arms }` (core-semantics §11.11, docs/design.md
    /// § `select`). Each arm is `pat = <rx>.recv() =>
    /// body`, `pat = <tx>.send(v) => body`, `pat = after(d) => body`, or
    /// `default => body`, the last at most once. The result is
    /// `match __select { pat if op => body, .., _ => default }`: the op is
    /// the arm's guard, and the default arm alone has none.
    fn parse_select_expr(&mut self) -> Option<Expr> {
        let start = self.current_span();
        self.advance();
        self.expect(&Token::LeftBrace)?;
        let mut arms: Vec<MatchArm> = Vec::new();
        let mut defaulted = false;
        while !self.check(&Token::RightBrace) && !self.is_at_end() {
            let arm_start = self.current_span();
            let is_default = matches!(
                self.peek_token_ref_at(0),
                Token::Identifier { name, raw: false } if name == "default"
            ) && matches!(self.peek_token_ref_at(1), Token::FatArrow);
            let (pattern, op) = if is_default {
                self.advance();
                if defaulted {
                    self.error_at("a `select` has at most one `default` arm", arm_start);
                }
                defaulted = true;
                let pattern = Pattern {
                    id: crate::ids::NodeId::DUMMY,
                    span: arm_start,
                    kind: PatternKind::Wildcard,
                };
                (pattern, None)
            } else {
                let pattern = self.parse_pattern()?;
                if !binds_whole(&pattern) {
                    self.error_at(
                        "a `select` arm's pattern binds the whole result of its operation \
                         (`Option` for `recv`, `Result` for `send`), as in `let`: write a \
                         name and `match` on it in the arm's body",
                        pattern.span,
                    );
                }
                self.expect(&Token::Equal)?;
                let saved = self.keyword_block_is_name;
                self.keyword_block_is_name = true;
                let op = self.parse_expression();
                self.keyword_block_is_name = saved;
                let op = op?;
                if !is_select_op(&op) {
                    self.error_at(
                        "a `select` arm waits on `<receiver>.recv()`, `<sender>.send(value)` \
                         or `after(duration)`",
                        op.span,
                    );
                }
                (pattern, Some(op))
            };
            self.expect(&Token::FatArrow)?;
            let body_is_block = self.check(&Token::LeftBrace);
            let body = if body_is_block {
                let block = self.parse_block()?;
                Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: block.span,
                    kind: ExprKind::Block(block),
                }
            } else {
                let expr = self.parse_expression()?;
                self.recover_assignment_arm_body(expr)
            };
            arms.push(MatchArm {
                pattern,
                guard: op,
                body,
                span: self.span_from(&arm_start),
            });
            if !self.eat(&Token::Comma) && !body_is_block {
                break;
            }
        }
        self.expect(&Token::RightBrace)?;
        if arms.iter().all(|a| a.guard.is_none()) {
            self.error_at(
                "a `select` needs an arm that waits: `recv`, `send` or `after`",
                self.span_from(&start),
            );
        }
        let span = self.span_from(&start);
        Some(Expr {
            id: crate::ids::NodeId::DUMMY,
            span,
            kind: ExprKind::Match {
                scrutinee: Box::new(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: start,
                    kind: ExprKind::Identifier(crate::select_desugar::MARKER.to_string()),
                }),
                arms,
            },
        })
    }

    fn parse_while_expr(&mut self) -> Option<Expr> {
        self.parse_while_expr_with_label_and_attrs(None, Vec::new())
    }

    fn parse_while_expr_with_label(&mut self, label: Option<String>) -> Option<Expr> {
        self.parse_while_expr_with_label_and_attrs(label, Vec::new())
    }

    fn parse_while_expr_with_label_and_attrs(
        &mut self,
        label: Option<String>,
        attributes: Vec<Attribute>,
    ) -> Option<Expr> {
        let start = self.current_span();
        self.expect(&Token::While)?;

        if let Some(ref l) = label {
            self.loop_labels.push((l.clone(), LabelKind::Loop));
        }

        // while let pattern = expr { ... }
        if self.check(&Token::Let) {
            self.advance();
            let m0 = self.pattern_muts.len();
            let a0 = self.amp_sigils.len();
            let pattern = self.parse_pattern()?;
            let muts = self.take_pattern_muts(m0);
            self.expect(&Token::Equal)?;
            let value = self.parse_condition_expr()?;
            self.clone_through_some_amp(a0, &pattern, &value);
            let body = self.parse_block()?;
            self.fix_pattern_muts(muts, body.span, true);
            // As for `if let`: a literal or binding pattern can match a `bool`.
            if !matches!(
                pattern.kind,
                PatternKind::Literal(_) | PatternKind::Binding(_) | PatternKind::Wildcard
            ) {
                self.refuse_let_chain(&value, &body, true, true);
            }
            if label.is_some() {
                self.loop_labels.pop();
            }
            return Some(Expr {
                id: crate::ids::NodeId::DUMMY,
                span: self.span_from(&start),
                kind: ExprKind::WhileLet {
                    label,
                    pattern,
                    value: Box::new(value),
                    body,
                    attributes,
                },
            });
        }

        let condition = self.parse_condition_expr()?;
        let body = self.parse_block()?;
        if label.is_some() {
            self.loop_labels.pop();
        }
        Some(Expr {
            id: crate::ids::NodeId::DUMMY,
            span: self.span_from(&start),
            kind: ExprKind::While {
                label,
                condition: Box::new(condition),
                body,
                attributes,
            },
        })
    }

    /// `par for x in it { body }` or `par(limit: n) for ...`, with the
    /// cursor just past `par`. The loop is an ordinary `For` whose `par`
    /// field is set; its value is the `Vec` of the bodies' values.
    fn parse_par_for(&mut self, start: Span) -> Option<Expr> {
        let mut limit = None;
        if self.eat(&Token::LeftParen) {
            match self.peek_token_ref().clone() {
                Token::Identifier { name, .. } if name == "limit" => {
                    self.advance();
                }
                _ => {
                    self.error("expected `limit: n` in `par(limit: n) for`");
                    return None;
                }
            }
            self.expect(&Token::Colon)?;
            limit = Some(Box::new(self.parse_expression()?));
            self.eat(&Token::Comma);
            self.expect(&Token::RightParen)?;
        }
        if !self.check(&Token::For) {
            self.error("expected `for` after `par(limit: n)`");
            return None;
        }
        let mut e = self.parse_for_expr()?;
        if let ExprKind::For { par, .. } = &mut e.kind {
            *par = Some(ParLoop { limit });
        }
        e.span = self.span_from(&start);
        Some(e)
    }

    fn parse_for_expr(&mut self) -> Option<Expr> {
        self.parse_for_expr_with_label_and_attrs(None, Vec::new())
    }

    fn parse_for_expr_with_label(&mut self, label: Option<String>) -> Option<Expr> {
        self.parse_for_expr_with_label_and_attrs(label, Vec::new())
    }

    fn parse_for_expr_with_label_and_attrs(
        &mut self,
        label: Option<String>,
        attributes: Vec<Attribute>,
    ) -> Option<Expr> {
        let start = self.current_span();
        match self.mend_go_for() {
            Some(Token::While) => {
                return self.parse_while_expr_with_label_and_attrs(label, attributes)
            }
            Some(_) => {
                self.advance();
                if let Some(ref l) = label {
                    self.loop_labels.push((l.clone(), LabelKind::Loop));
                }
                let body = self.parse_block();
                if label.is_some() {
                    self.loop_labels.pop();
                }
                return Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Loop {
                        label,
                        body: body?,
                        attributes,
                    },
                });
            }
            None => {}
        }
        self.expect(&Token::For)?;
        if let Some(ref l) = label {
            self.loop_labels.push((l.clone(), LabelKind::Loop));
        }
        let m0 = self.pattern_muts.len();
        let pattern = self.parse_pattern()?;
        let muts = self.take_pattern_muts(m0);
        self.expect(&Token::In)?;
        // `for x in mut v` (Rust's `&mut v`): a loop iterates for writing
        // with `v.iter_mut()`. Say so, offer the rewrite where the iterable
        // takes a method call as written, and parse on past the `mut`
        // (B-2026-10-29-16).
        let mut_span = (self.check(&Token::Mut)
            && !matches!(self.peek_token_ref_at(1), Token::Ref | Token::LeftBrace))
        .then(|| self.current_span());
        if mut_span.is_some() {
            let v = match self.peek_token_ref_at(1) {
                Token::Identifier { name, .. } => name.clone(),
                _ => "v".to_string(),
            };
            self.error(&format!(
                "`mut {v}` after `in` is not Kāra: a `for` loop iterates for writing with \
                 `{v}.iter_mut()`, which binds each item as a `mut ref`"
            ));
            self.advance();
        }
        let saved_for_iterable = self.for_iterable_at.replace(self.current_span().offset);
        let iterable = self.parse_condition_expr();
        self.for_iterable_at = saved_for_iterable;
        let iterable = iterable?;
        if let Some(span) = mut_span {
            if matches!(
                iterable.kind,
                ExprKind::Identifier(_)
                    | ExprKind::Path { .. }
                    | ExprKind::FieldAccess { .. }
                    | ExprKind::MethodCall { .. }
                    | ExprKind::Call { .. }
                    | ExprKind::Index { .. }
            ) {
                let end = iterable.span.offset + iterable.span.length;
                self.fix_diffs.insert(
                    crate::resolver::SpanKey::from_span(&span),
                    vec![
                        crate::resolver::TextEdit {
                            offset: span.offset,
                            length: iterable.span.offset - span.offset,
                            replacement: String::new(),
                        },
                        crate::resolver::TextEdit {
                            offset: end,
                            length: 0,
                            replacement: ".iter_mut()".to_string(),
                        },
                    ],
                );
            }
        }
        let body = self.parse_block()?;
        self.fix_pattern_muts(muts, body.span, true);
        if label.is_some() {
            self.loop_labels.pop();
        }
        Some(Expr {
            id: crate::ids::NodeId::DUMMY,
            span: self.span_from(&start),
            kind: ExprKind::For {
                label,
                pattern,
                iterable: Box::new(iterable),
                body,
                attributes,
                par: None,
            },
        })
    }

    /// True iff the token stream at the cursor begins a closure
    /// expression — a bare `|` / `||`, or one of the capture-mode
    /// prefixes (`own` / `ref` / `mut ref` / `move`) immediately
    /// followed by `|` / `||`. Mirrors the closure-dispatch arms in
    /// [`Self::parse_prefix`]; used to give a codegen hint placed in
    /// front of a closure the focused `E_CODEGEN_HINT_ON_CLOSURE`
    /// diagnostic instead of the generic loop-attribute error.
    fn peeks_closure_start(&self) -> bool {
        match self.peek_token_ref() {
            Token::Pipe | Token::PipePipe => true,
            Token::Ref | Token::Move => {
                matches!(self.peek_token_ref_at(1), Token::Pipe | Token::PipePipe)
            }
            Token::Identifier { name, raw: false } if name == "own" => {
                matches!(self.peek_token_ref_at(1), Token::Pipe | Token::PipePipe)
            }
            Token::Mut => {
                matches!(self.peek_token_ref_at(1), Token::Ref)
                    && matches!(self.peek_token_ref_at(2), Token::Pipe | Token::PipePipe)
            }
            _ => false,
        }
    }

    fn parse_closure(
        &mut self,
        capture_mode: Option<CaptureMode>,
        prefix_span: Option<Span>,
    ) -> Option<Expr> {
        let start = self.current_span();
        let mut params = Vec::new();
        let m0 = self.pattern_muts.len();

        if self.eat(&Token::PipePipe) {
            // || — no params
        } else {
            self.expect(&Token::Pipe)?;
            while !self.check(&Token::Pipe) && !self.is_at_end() {
                let pstart = self.current_span();
                // `|mut acc, x|` is Rust's spelling (design.md § Patterns:
                // there is no `mut name` pattern). A closure parameter
                // takes its mode from the slot it fills, so the fix drops
                // the `mut` and opens the body with `let mut acc = acc;`
                // (B-2026-11-04-76).
                if self.check(&Token::Mut)
                    && matches!(self.peek_token_ref_at(1), Token::Identifier { .. })
                {
                    self.report_param_pattern_mut(true);
                }
                let pattern = self.parse_param_pattern()?;
                // `|x: own T|` sets the parameter's mode, as `x: own T` does
                // on a `fn` (B-2026-10-15-25). A type named `own` still
                // parses: the keyword reading needs a type after it.
                let mut is_own = false;
                let ty = if self.eat(&Token::Colon) {
                    is_own = self.at_kw("own")
                        && !matches!(
                            self.peek_token_ref_at(1),
                            Token::Comma | Token::Pipe | Token::Equal
                        )
                        && self.eat_kw("own");
                    Some(self.parse_type()?)
                } else {
                    None
                };
                params.push(ClosureParam {
                    pattern,
                    ty,
                    span: self.span_from(&pstart),
                    is_own,
                });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::Pipe)?;
        }

        // `|x: i64| -> f64 { .. }` is Rust's spelling. A Kāra closure has no
        // return-type annotation (the type comes from the body), so the arrow
        // used to fall through to the body parser and surface as "Expected
        // expression, found Arrow" plus a cascade of follow-on errors
        // (B-2026-10-05-78). Name it, consume the type so the body
        // still parses, and offer the deletion as a fix: from the arrow up to
        // the first token of the body, so `karac fix` leaves `|x: i64| {`.
        if self.check(&Token::Arrow) {
            let arrow_span = self.current_span();
            self.advance();
            let ty = self.parse_type()?;
            let body_start = self.current_span().offset;
            let ty_text = crate::formatter::render_type_expr(&ty);
            self.error_at(
                &format!(
                    "a closure does not declare its return type; `|..| -> {ty_text}` is Rust \
                     syntax -- remove `-> {ty_text}`, the type is inferred from the body"
                ),
                arrow_span,
            );
            self.closure_returns
                .push((start.offset, arrow_span, ty_text.clone()));
            self.fix_edits.insert(
                crate::resolver::SpanKey::from_span(&arrow_span),
                crate::resolver::TextEdit {
                    offset: arrow_span.offset,
                    length: body_start - arrow_span.offset,
                    replacement: String::new(),
                },
            );
        }

        let muts = self.take_pattern_muts(m0);
        let body_is_block = self.check(&Token::LeftBrace);
        let body_start = self.current_span();
        let body = if body_is_block {
            let block = self.parse_block()?;
            Expr {
                id: crate::ids::NodeId::DUMMY,
                span: block.span,
                kind: ExprKind::Block(block),
            }
        } else {
            let body = self.parse_expression()?;
            self.closure_assignment_body(body, &body_start)
        };
        // The tokens the body took: a method call's own span is its
        // receiver's, too short to wrap.
        let body_extent = self.span_from(&body_start);
        self.fix_pattern_muts(muts, body_extent, body_is_block);

        Some(Expr {
            id: crate::ids::NodeId::DUMMY,
            span: self.span_from(&start),
            kind: ExprKind::Closure {
                params,
                capture_mode,
                prefix_span,
                body: Box::new(body),
            },
        })
    }

    /// `|v| *v += 1` is Rust's spelling. Assignment is a statement
    /// (design.md § Assignment), a `match` arm's body the one place it
    /// stands alone, and a closure's body is an expression, so a closure
    /// that assigns takes a block. The parser used to stop at the operator
    /// with "Expected `)`, found `+=`". Name it, read the assignment as the
    /// block's one statement so the rest of the file still parses, and
    /// offer the braces as the fix (B-2026-11-08-68).
    fn closure_assignment_body(&mut self, body: Expr, body_start: &Span) -> Expr {
        let op = match self.peek_token_ref() {
            Token::Equal => "=",
            Token::PlusEqual => "+=",
            Token::MinusEqual => "-=",
            Token::StarEqual => "*=",
            Token::SlashEqual => "/=",
            Token::PercentEqual => "%=",
            Token::AmpEqual => "&=",
            Token::PipeEqual => "|=",
            Token::CaretEqual => "^=",
            Token::LessLessEqual => "<<=",
            Token::GreaterGreaterEqual => ">>=",
            _ => return body,
        };
        let op_span = self.current_span();
        self.error(&format!(
            "a closure's body is an expression, and `{op}` is an assignment, a statement \
             (design.md § Assignment): an assignment as the whole body is Rust syntax -- \
             write the body as a block, `|..| {{ .. {op} ..; }}`"
        ));
        let compound = if self.eat(&Token::Equal) {
            None
        } else {
            self.try_compound_op()
        };
        let Some(value) = self.parse_expression() else {
            return Expr {
                id: crate::ids::NodeId::DUMMY,
                span: body.span,
                kind: ExprKind::Error,
            };
        };
        let extent = self.span_from(body_start);
        self.fix_diffs.insert(
            crate::resolver::SpanKey::from_span(&op_span),
            vec![
                crate::resolver::TextEdit {
                    offset: extent.offset,
                    length: 0,
                    replacement: "{ ".to_string(),
                },
                crate::resolver::TextEdit {
                    offset: extent.offset + extent.length,
                    length: 0,
                    replacement: "; }".to_string(),
                },
            ],
        );
        let kind = match compound {
            None => StmtKind::Assign {
                target: body,
                value,
            },
            Some(op) => StmtKind::CompoundAssign {
                target: body,
                op,
                value,
            },
        };
        Expr {
            id: crate::ids::NodeId::DUMMY,
            span: extent,
            kind: ExprKind::Block(Block {
                stmts: vec![Stmt {
                    id: crate::ids::NodeId::DUMMY,
                    span: extent,
                    kind,
                }],
                final_expr: None,
                span: extent,
            }),
        }
    }

    fn parse_paren_or_tuple(&mut self) -> Option<Expr> {
        let start = self.current_span();
        self.advance(); // consume (

        // () — unit value (empty tuple)
        if self.check(&Token::RightParen) {
            self.advance();
            return Some(Expr {
                id: crate::ids::NodeId::DUMMY,
                span: self.span_from(&start),
                kind: ExprKind::Tuple(Vec::new()),
            });
        }

        let first = self.parse_expression()?;

        if self.eat(&Token::Comma) {
            // Tuple
            let mut elements = vec![first];
            while !self.check(&Token::RightParen) && !self.is_at_end() {
                elements.push(self.parse_expression()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RightParen)?;
            Some(Expr {
                id: crate::ids::NodeId::DUMMY,
                span: self.span_from(&start),
                kind: ExprKind::Tuple(elements),
            })
        } else {
            // Parenthesized expression
            self.expect(&Token::RightParen)?;
            // The outermost parentheses win: they close last.
            self.paren_starts.insert(
                crate::resolver::SpanKey::from_span(&first.span),
                start.offset,
            );
            // `(k as i64)`: see `Program::paren_casts`.
            if let ExprKind::Cast { expr: operand, .. } = &first.kind {
                let whole = self.span_from(&start);
                let key = crate::resolver::SpanKey::from_span(&first.span);
                // `((need - i) as i64)`: the operand keeps its own
                // parentheses, from just inside the outer `(` to its `)`,
                // which group it wherever it stands.
                let text = match self.cast_operand_ends.get(&key).copied() {
                    Some(closed) if closed > start.offset + 1 => self
                        .source_at(start.offset + 1, closed - (start.offset + 1))
                        .map(str::trim)
                        .filter(|t| t.starts_with('(') && t.ends_with(')')),
                    Some(_) => None,
                    None => self.source_at(operand.span.offset, operand.span.length),
                };
                if let Some(text) = text {
                    let text = text.to_string();
                    self.paren_casts.insert(key, (whole, text));
                }
            }
            Some(first)
        }
    }

    fn parse_array_literal(&mut self) -> Option<Expr> {
        let start = self.current_span();
        self.advance(); // consume [

        // [] — empty array
        if self.check(&Token::RightBracket) {
            self.advance();
            return Some(Expr {
                id: crate::ids::NodeId::DUMMY,
                span: self.span_from(&start),
                kind: ExprKind::ArrayLiteral(Vec::new()),
            });
        }

        // [:] — the empty map (design.md § Collection literals,
        // B-2026-10-19-60).
        if self.check(&Token::Colon)
            && matches!(
                self.tokens.get(self.pos + 1).map(|t| &t.token),
                Some(Token::RightBracket)
            )
        {
            self.advance();
            self.advance();
            return Some(Expr {
                id: crate::ids::NodeId::DUMMY,
                span: self.span_from(&start),
                kind: ExprKind::MapLiteral {
                    type_name: None,
                    entries: Vec::new(),
                },
            });
        }

        let first = self.parse_expression()?;

        // [key: val, ...] — map literal (disambiguate from array by colon after first expr)
        if self.eat(&Token::Colon) {
            let first_val = self.parse_expression()?;
            let mut entries = vec![(first, first_val)];
            while self.eat(&Token::Comma) {
                if self.check(&Token::RightBracket) {
                    break; // trailing comma
                }
                let key = self.parse_expression()?;
                self.expect(&Token::Colon)?;
                let val = self.parse_expression()?;
                entries.push((key, val));
            }
            self.expect(&Token::RightBracket)?;
            return Some(Expr {
                id: crate::ids::NodeId::DUMMY,
                span: self.span_from(&start),
                kind: ExprKind::MapLiteral {
                    type_name: None,
                    entries,
                },
            });
        }

        // [value; count] — repeat literal.
        if self.eat(&Token::Semicolon) {
            let count = self.parse_expression()?;
            self.expect(&Token::RightBracket)?;
            return Some(Expr {
                id: crate::ids::NodeId::DUMMY,
                span: self.span_from(&start),
                kind: ExprKind::RepeatLiteral {
                    type_name: None,
                    value: Box::new(first),
                    count: Box::new(count),
                },
            });
        }

        // [expr, ...] — array literal
        let mut elements = vec![first];
        while self.eat(&Token::Comma) {
            if self.check(&Token::RightBracket) {
                break; // trailing comma
            }
            elements.push(self.parse_expression()?);
        }
        self.expect(&Token::RightBracket)?;
        Some(Expr {
            id: crate::ids::NodeId::DUMMY,
            span: self.span_from(&start),
            kind: ExprKind::ArrayLiteral(elements),
        })
    }

    fn parse_identifier_expr(&mut self) -> Option<Expr> {
        self.rewrite_rust_path();
        let start = self.current_span();
        let name = self.expect_identifier()?;
        self.reject_function_turbofish(&name);

        // Contextual keyword: `providers { R => e, ... } in { body }`.
        // The lexer emits `providers` as a regular identifier (so module
        // names / functions / variable bindings can use the bareword);
        // the parser dispatches on the `Identifier("providers")` + `{`
        // shape. Unambiguous against other identifier-then-`{` forms in
        // expression position because struct literals require uppercase
        // leading and there's no other identifier-followed-by-block
        // shape today. See design.md § `providers { } in { }` Block.
        if name == "providers" && self.check(&Token::LeftBrace) {
            return self.parse_providers_block(start);
        }

        // Contextual keyword: `offset_of[T](field.path)` — compile-time
        // byte offset of a field from a value of type `T`. The bracket
        // contents are a `TypeExpr` (not an `Expr`), and the paren
        // contents are an identifier-only field path (not value
        // arguments) per design.md § Field Offsets. Recognised here at
        // the bareword + `[` shape so the call site lowers as a single
        // `ExprKind::OffsetOf` AST node, bypassing the regular call
        // routing entirely.
        if name == "offset_of" && self.check(&Token::LeftBracket) {
            return self.parse_offset_of_special_form(start);
        }

        // `vec![...]` / `vec![v; n]` list-macro sugar (design.md:543). Desugars
        // to the same `PrefixCollectionLiteral` / `RepeatLiteral` nodes as the
        // `Vec[...]` / `Vec[v; n]` prefix forms, so every downstream phase sees
        // an ordinary `Vec` literal — no new AST node, no `!`-macro machinery.
        // `vec!` is the only blessed list macro; any other `ident!` still falls
        // through to the bare-identifier path and the `!` errors as before.
        if name == "vec"
            && self.check(&Token::Bang)
            && matches!(self.peek_token_ref_at(1), Token::LeftBracket)
        {
            let bang = self.current_span();
            self.advance(); // consume !
            let lit = self.parse_prefix_collection_literal("Vec".to_string(), &start)?;
            let fix = self.vec_macro_fix(&start, &bang, &lit);
            self.vec_macro_literals
                .insert(crate::resolver::SpanKey::from_span(&lit.span), fix);
            return Some(lit);
        }

        // Any other Rust macro call, `name!(..)` with the `!` abutting the
        // name: reported here, where the name is an operand, and read past
        // as one, so an operator after it goes on parsing. Left to `expect`,
        // `if format!(..) != format!(..) {` stopped at the first call: the
        // second was never reported, and the `!=` desynchronised the rest,
        // whose cascade fix put a `;` after the function's tail (kata 1071).
        if self.check(&Token::Bang) {
            let bang = self.current_span();
            if let Some(macro_name) = self.macro_call_name_before_bang(&bang) {
                self.report_macro_call(&macro_name, bang);
                self.advance();
                self.skip_bracketed_group();
                return Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Error,
                });
            }
        }

        // The pre-sigil label spelling `outer: loop { .. }`. Labels are now
        // written `'outer` (design review 2026-10-07 § 5); diagnose with the
        // rewrite and parse the construct the author meant.
        if self.check(&Token::Colon) && self.is_loop_label() {
            self.error_bare_label(&name, &start);
            self.bare_label_names.insert(name.clone());
            self.advance(); // consume ':'
            return self.parse_labeled_after_colon(name, start);
        }

        // Check for path: Name.Name2.... Type/Const-class idents (uppercase leading)
        // root a path here; Value-class idents fall through to the postfix loop,
        // which handles `.` as field/method access. A *module-qualified struct
        // literal* (`module.Type { .. }` -- lowercase module segment, uppercase
        // type segment, immediately followed by `{`) also roots here, so it
        // parses consistently with the already-supported `module.Type` type-
        // annotation and `module.fn()` call forms. The trailing-`{` guard is
        // load-bearing: WITHOUT it, primitive associated-constant access
        // (`i64.MAX`, `f64.NAN` -- lowercase primitive, uppercase const, no
        // brace) would be misparsed as a path instead of a field access. Other
        // lowercase-rooted `.` forms (`v.field`, `m.func()`, `m.Type(..)`) stay
        // in the postfix loop. The brace must also open a struct literal's
        // body, and the root must not be a primitive type: before a block,
        // `if n == i64.MAX { .. }` is the constant and then the `if` body
        // (B-2026-10-13-8). The type segment may continue to a struct
        // variant: `module.Enum.Variant { .. }` (B-2026-10-27-24).
        let module_qualified_struct_lit = !starts_upper(&name)
            && !is_primitive_type_name(&name)
            && matches!(self.peek_token_ref_at(1), Token::Identifier { name: ref seg, .. } if starts_upper(seg))
            && {
                let mut brace = self.pos + 2;
                while matches!(self.tokens.get(brace).map(|t| &t.token), Some(Token::Dot))
                    && matches!(
                        self.tokens.get(brace + 1).map(|t| &t.token),
                        Some(Token::Identifier { name: seg, .. }) if starts_upper(seg)
                    )
                {
                    brace += 2;
                }
                self.looks_like_struct_literal_at(brace)
            };
        // `None.unwrap_or(4)`: `None` is a value, so a lowercase name after
        // it is a method of that value, as after `Some(1)`, not a path
        // (B-2026-11-19-59).
        let none_method = name == "None"
            && (matches!(self.peek_token_ref_at(1), Token::Identifier { name: ref seg, .. } if !starts_upper(seg))
                || self.peek_token_ref_at(1).keyword_spelling().is_some());
        if self.check(&Token::Dot)
            && (starts_upper(&name) || module_qualified_struct_lit)
            && !none_method
        {
            let mut path = vec![name];
            // A dot before anything but a name is left to the postfix loop:
            // `T_THREE.1` indexes the constant's tuple (B-2026-11-06-21).
            while self.check(&Token::Dot)
                && matches!(self.peek_token_ref_at(1), Token::Identifier { .. })
            {
                self.advance();
                path.push(self.expect_identifier()?);
            }
            // A keyword names an associated function directly after `.`,
            // as it names a method (design.md §3): `Handle.type()` is the
            // path call `Handle.r#type()` spells (B-2026-11-25-9). Only
            // before `(`, so `FUT.await` stays the postfix form.
            if self.check(&Token::Dot) && matches!(self.peek_token_ref_at(2), Token::LeftParen) {
                if let Some(kw) = self.peek_token_ref_at(1).keyword_spelling() {
                    self.advance();
                    self.advance();
                    path.push(kw.to_string());
                }
            }

            // Check for struct literal: Path { field: value }
            if self.check(&Token::LeftBrace) && self.looks_like_struct_literal() {
                return self.parse_struct_literal_body(path, &start);
            }

            // Check for function call: Path(args)
            if self.check(&Token::LeftParen) {
                self.advance();
                if path.len() == 1 && path[0] == "sorted" {
                    self.note_python_sort_keyword(true);
                }
                let args = if path.last().is_some_and(|n| Self::is_ctor_name(n)) {
                    self.parse_ctor_arg_list()?
                } else {
                    self.parse_arg_list()?
                };
                self.expect(&Token::RightParen)?;
                // `P.size_of()`: see the postfix-call arm.
                if path.len() == 2 && matches!(path[1].as_str(), "size_of" | "align_of") {
                    let ty = Expr {
                        id: crate::ids::NodeId::DUMMY,
                        span: start,
                        kind: ExprKind::Identifier(path[0].clone()),
                    };
                    if Self::is_type_receiver(&ty) {
                        return Some(Self::layout_query(
                            ty,
                            &path[1],
                            self.span_from(&start),
                            args,
                        ));
                    }
                }
                if path.len() == 2 && path[0] == "Box" && path[1] == "new" {
                    let call = self.span_from(&start);
                    self.note_rust_box_new(start.offset, &args, &call);
                }
                if path.len() == 2 && path[0] == "BinaryHeap" {
                    self.note_rust_heap_ctor(start.offset, &path[1]);
                }
                return Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Call {
                        callee: Box::new(Expr {
                            id: crate::ids::NodeId::DUMMY,
                            span: self.span_from(&start),
                            kind: ExprKind::Path {
                                segments: path,
                                generic_args: None,
                            },
                        }),
                        args,
                    },
                });
            }

            // `BinaryHeap.new` named as a value, Rust's
            // `entry(k).or_insert_with(BinaryHeap::new)`: a constructor as
            // much as the call is (kata 1086).
            if path.len() == 2 && path[0] == "BinaryHeap" {
                self.note_rust_heap_ctor(start.offset, &path[1]);
            }
            return Some(Expr {
                id: crate::ids::NodeId::DUMMY,
                span: self.span_from(&start),
                kind: ExprKind::Path {
                    segments: path,
                    generic_args: None,
                },
            });
        }

        // Check for struct literal: `Name { field: value }`. Only valid
        // when the leading identifier is Type-class — `n { ..0 => x }` in
        // a `match n { ... }` arm-list start would otherwise misparse as
        // a struct update of a struct named `n` (looks_like_struct_literal
        // matches `{ .. }` for the struct-update form). Value-class names
        // never form struct literals, so the `{` here belongs to whatever
        // wraps this expression (a match scrutinee's arm list, a loop's
        // body, etc.).
        if starts_upper(&name) && self.check(&Token::LeftBrace) && self.looks_like_struct_literal()
        {
            return self.parse_struct_literal_body(vec![name], &start);
        }

        // The four `Name[...]` forms below take a TYPE head. A Const-class
        // name (`NAMES`, all capitals) is never a type, so `NAMES[i].len()`
        // and `NAMES[i as i64].to_string()` index the constant
        // (B-2026-10-06-107).
        let type_head = starts_upper(&name)
            && crate::lexer::classify_ident(&name) != crate::lexer::IdentClass::Const;

        // Concrete-type UFCS: `TypeName[Type, ...].method(...)`. When an
        // uppercase identifier is followed by `[…]` and immediately by
        // `.identifier(`, the `[…]` carries generic type arguments rather
        // than a collection literal. Emit `Path { segments, generic_args }`
        // so the postfix `.method(...)` chain produces a `MethodCall` whose
        // object resolves through `find_method_with_args`.
        if type_head && self.check(&Token::LeftBracket) && self.lookahead_concrete_type_ufcs() {
            // Reuse the same routing as `parse_generic_type_args` so the
            // UFCS path accepts mixed type / const args (const generics
            // slice 1b — call-site const-arg binding).
            let args = self.parse_generic_type_args()?;
            let span = self.span_from(&start);
            // `Map[K, V, H].new()` names its hasher as the type `Map[K, V, H]`
            // does (B-2026-10-25-31).
            let segments = vec![name];
            let mut args = Some(args);
            self.take_container_hasher_arg(&segments, &mut args, span);
            return Some(Expr {
                id: crate::ids::NodeId::DUMMY,
                span,
                kind: ExprKind::Path {
                    segments,
                    generic_args: args,
                },
            });
        }

        // Qualified field-less enum-variant constant: `TypeName[Args].Variant`
        // (B-2026-09-13-25). Emits the SAME two-segment `Path` the unqualified
        // `Enum.Variant` form produces a few lines below, with the explicit
        // args attached, so every downstream phase that matches
        // `Path { segments, .. }` keeps working unchanged and only the
        // typechecker has to read the args.
        if type_head && self.check(&Token::LeftBracket) && self.lookahead_generic_variant_const() {
            let args = self.parse_generic_type_args()?;
            self.expect(&Token::Dot)?;
            let variant = self.expect_identifier()?;
            return Some(Expr {
                id: crate::ids::NodeId::DUMMY,
                span: self.span_from(&start),
                kind: ExprKind::Path {
                    segments: vec![name, variant],
                    generic_args: Some(args),
                },
            });
        }

        // Qualified STRUCT-SHAPED enum-variant literal:
        // `TypeName[Args].Variant { field: value }` (B-2026-09-14-4). Emits the
        // same two-segment `StructLiteral` path the unqualified `Enum.Variant
        // { … }` form produces, with the args attached — so the typechecker's
        // existing `path[len - 2]` enum-variant dispatch serves it unchanged.
        if type_head
            && self.check(&Token::LeftBracket)
            && self.lookahead_generic_variant_struct_literal()
        {
            let args = self.parse_generic_type_args()?;
            self.expect(&Token::Dot)?;
            let variant = self.expect_identifier()?;
            return self.parse_struct_literal_body_generic(vec![name, variant], Some(args), &start);
        }

        // Generic struct literal: `Name[Args] { field: value }`. Must be
        // intercepted BEFORE the postfix `[` index loop, exactly like the UFCS
        // form above — otherwise the bracket is consumed as a subscript and the
        // brace opens a block. B-2026-08-24-3.
        if type_head && self.check(&Token::LeftBracket) && self.lookahead_generic_struct_literal() {
            let args = self.parse_generic_type_args()?;
            return self.parse_struct_literal_body_generic(vec![name], Some(args), &start);
        }

        // Prefix collection literal: `Vec[e1, e2, ...]` / `Array[e1, e2, ...]`
        // / `Vec[v; n]` / `Array[v; n]`. Intercept before the postfix `[` index
        // loop so the bracket is consumed as part of the literal, not as a
        // subscript.
        //
        // The name list is design.md § Collection Literals' list —
        // "supported by `Vec`, `Set`, `Map`, `VecDeque`, and `SortedMap`",
        // plus `Array`, which that section introduces the form with.
        // `VecDeque` and `SortedMap` were missing until B-2026-09-15-25, so
        // the two spec-sanctioned spellings failed as an unrelated typecheck
        // error (`'VecDeque' is a type, not a function`) and a raw parse error
        // on the map body's `:`.
        //
        // design.md § Collection literals has no prefix form ("There is no
        // `Vec[...]` or `Set[...]` prefix literal"), so each is recorded with
        // its rewrite and the type checker warns `deprecated` on it
        // (B-2026-11-16-255); it still builds what it always did.
        // `Vec[dyn Shape].new()` names the type: a `dyn` type is no element.
        if self.check(&Token::LeftBracket)
            && matches!(
                name.as_str(),
                "Vec" | "Array" | "Set" | "Map" | "VecDeque" | "SortedMap"
            )
            && !matches!(self.peek_token_ref_at(1), Token::Dyn)
        {
            let lit = self.parse_prefix_collection_literal(name.clone(), &start)?;
            let fix = self.prefix_literal_fix(name, &start, &lit);
            self.prefix_collection_literals
                .insert(crate::resolver::SpanKey::from_span(&lit.span), fix);
            return Some(lit);
        }

        Some(Expr {
            id: crate::ids::NodeId::DUMMY,
            span: self.span_from(&start),
            kind: ExprKind::Identifier(name),
        })
    }

    /// Parse the `[...]` body of a prefix collection literal. `self.pos` must
    /// point at the opening `[`; `name` is the collection type-name (`Vec`,
    /// `Array`, `Set`, `Map`, `VecDeque`, `SortedMap`) and `start` the span of
    /// the head token. Produces
    /// `PrefixCollectionLiteral` / `RepeatLiteral` / `MapLiteral` as the body
    /// shape dictates. Shared between the `TypeName[...]` form and the
    /// `vec![...]` list-macro sugar.
    /// The edit that rewrites a `vec![..]` literal (`vec` at `start`, its
    /// `!` at `bang`) in the spelling design.md keeps: `[a, b]`,
    /// `Vec.filled(n, v)` (`[v; n]` is a fixed `Array`), `Vec.new()`.
    /// Rust's `Box.new(e)`, whose `Box` starts at `box_at`: record the edit
    /// that writes `e` in the call's place, for the resolver to attach if
    /// `Box` turns out undeclared ([`crate::ast::Program::rust_box_new`]).
    /// Python's `range(a)` / `range(a, b)` and Go's `fmt.Println(x)` /
    /// `fmt.Print(x)`, whose name starts at `at`: record the edit that writes
    /// Kāra's spelling, for the resolver to attach if the name turns out
    /// undeclared ([`crate::ast::Program::foreign_calls`]; B-2026-11-07-40).
    fn note_foreign_call(&mut self, at: usize, what: &str, args: &[CallArg], call: &Span) {
        if args.iter().any(|a| a.label.is_some() || a.mut_marker) {
            return;
        }
        let Some((source, base)) = self.source.as_ref() else {
            return;
        };
        let text = |e: &Expr| {
            e.span
                .offset
                .checked_sub(*base)
                .and_then(|s| source.get(s..s + e.span.length))
                .map(str::to_string)
        };
        let replacement = match (what, args) {
            ("range", [n]) => text(&n.value).map(|n| format!("0..{n}")),
            ("range", [a, b]) => text(&a.value)
                .zip(text(&b.value))
                .map(|(a, b)| format!("{a}..{b}")),
            ("Println", [x]) => text(&x.value).map(|x| format!("println({x})")),
            ("Print", [x]) => text(&x.value).map(|x| format!("print({x})")),
            _ => None,
        };
        if let Some(replacement) = replacement {
            self.foreign_calls.insert(
                at,
                crate::resolver::TextEdit {
                    offset: call.offset,
                    length: call.length,
                    replacement,
                },
            );
        }
    }

    fn note_rust_box_new(&mut self, box_at: usize, args: &[CallArg], call: &Span) {
        let [arg] = args else { return };
        if arg.label.is_some() || arg.mut_marker {
            return;
        }
        let Some((source, base)) = self.source.as_ref() else {
            return;
        };
        let at = arg.value.span.offset;
        let Some(text) = at
            .checked_sub(*base)
            .and_then(|s| source.get(s..s + arg.value.span.length))
        else {
            return;
        };
        let edit = crate::resolver::TextEdit {
            offset: call.offset,
            length: call.length,
            replacement: text.to_string(),
        };
        self.rust_box_new.insert(box_at, edit);
    }

    /// `let h: BinaryHeap<T> = it.collect();`, the value ending at `end`: record
    /// the edit that writes `PriorityQueue.max_first_from(it.collect())`, for
    /// the resolver to attach beside the annotation's rename
    /// ([`crate::ast::Program::rust_heap_collect`]). A heap of `Reverse` items
    /// is noted too, flagged: its `Reverse` stays unless the program drops
    /// it, and a smallest-first queue would pop its largest item first
    /// (B-2026-11-15-86).
    pub(super) fn note_rust_heap_collect(
        &mut self,
        ty: Option<&crate::ast::TypeExpr>,
        value: &Expr,
        end: usize,
    ) {
        let Some((at, reversed)) = ty.and_then(rust_heap_type) else {
            return;
        };
        if let Some(edit) = self.rust_heap_collect_edit(value, end) {
            self.rust_heap_collect
                .entry(at)
                .or_default()
                .push((edit, reversed));
        }
    }

    /// `field: it.collect()` in a `Name { .. }` literal, the value ending at
    /// `end`: noted for [`Self::rust_heap_collects`], which keeps it when
    /// `Name`'s `field` is a Rust `BinaryHeap` (B-2026-11-27-3).
    fn note_rust_heap_literal_collect(
        &mut self,
        path: &[String],
        field: &str,
        value: &Expr,
        end: usize,
    ) {
        let Some(name) = path.last() else {
            return;
        };
        if let Some(edit) = self.rust_heap_collect_edit(value, end) {
            self.rust_heap_literal_collects
                .push((name.clone(), field.to_string(), edit));
        }
    }

    /// The edit that writes `value`, a bare `it.collect()` ending at `end`,
    /// as `PriorityQueue.max_first_from(it.collect())`.
    fn rust_heap_collect_edit(
        &self,
        value: &Expr,
        end: usize,
    ) -> Option<crate::resolver::TextEdit> {
        let ExprKind::MethodCall { method, args, .. } = &value.kind else {
            return None;
        };
        if method != "collect" || !args.is_empty() {
            return None;
        }
        let (source, base) = self.source.as_ref()?;
        let mut start = value.span.offset;
        let mut text = start
            .checked_sub(*base)
            .zip(end.checked_sub(*base))
            .and_then(|(s, e)| source.get(s..e))?;
        // A chain on a parenthesized receiver, `(0..n).map(..).collect()`,
        // starts its span inside the `(`: take the opening parens back in,
        // or the wrap would open inside them (kata 2402, B-2026-11-21-40).
        let unclosed = |t: &str| {
            t.chars().filter(|&c| c == ')').count() > t.chars().filter(|&c| c == '(').count()
        };
        while unclosed(text) {
            let before = start.checked_sub(*base).and_then(|s| source.get(..s))?;
            let trimmed = before.trim_end();
            if !trimmed.ends_with('(') {
                return None;
            }
            start = *base + trimmed.len() - 1;
            text = source.get(start - *base..end - *base)?;
        }
        let text = text.trim_end();
        Some(crate::resolver::TextEdit {
            offset: start,
            length: text.len(),
            replacement: format!("PriorityQueue.max_first_from({text})"),
        })
    }

    /// Rust's `BinaryHeap.new()` / `BinaryHeap.from(v)`, whose `BinaryHeap`
    /// starts at `at`: record the edit that writes Kāra's largest-first
    /// constructor, for the resolver to attach if `BinaryHeap` turns out
    /// undeclared ([`crate::ast::Program::rust_heap_ctor`]).
    fn note_rust_heap_ctor(&mut self, at: usize, method: &str) {
        let kara = match method {
            "new" => "max_first",
            "from" => "max_first_from",
            _ => return,
        };
        let Some((source, base)) = self.source.as_ref() else {
            return;
        };
        let Some(text) = at.checked_sub(*base).and_then(|s| source.get(s..)) else {
            return;
        };
        let Some(rest) = text.strip_prefix("BinaryHeap") else {
            return;
        };
        let gap = rest.len() - rest.trim_start().len();
        let Some(after_dot) = rest[gap..].strip_prefix('.') else {
            return;
        };
        let gap2 = after_dot.len() - after_dot.trim_start().len();
        if !after_dot[gap2..].starts_with(method) {
            return;
        }
        let mid = &rest[..gap + 1 + gap2];
        let edit = crate::resolver::TextEdit {
            offset: at,
            length: "BinaryHeap".len() + mid.len() + method.len(),
            replacement: format!("PriorityQueue{mid}{kara}"),
        };
        self.rust_heap_ctor.insert(at, edit);
    }

    fn vec_macro_fix(
        &self,
        start: &Span,
        bang: &Span,
        lit: &Expr,
    ) -> Option<crate::resolver::TextEdit> {
        let whole = |replacement: String| crate::resolver::TextEdit {
            offset: lit.span.offset,
            length: lit.span.length,
            replacement,
        };
        match &lit.kind {
            ExprKind::PrefixCollectionLiteral { items, .. } if items.is_empty() => {
                Some(whole("Vec.new()".to_string()))
            }
            ExprKind::PrefixCollectionLiteral { .. } => Some(crate::resolver::TextEdit {
                offset: start.offset,
                length: (bang.offset + bang.length).checked_sub(start.offset)?,
                replacement: String::new(),
            }),
            ExprKind::RepeatLiteral {
                count: count_expr, ..
            } => Some(whole(self.vec_filled_rewrite(
                bang.offset + bang.length,
                lit,
                count_expr,
            )?)),
            _ => None,
        }
    }

    /// The text between the brackets of the literal `lit`, whose `[` is
    /// the first non-blank character at or after `open`.
    fn bracket_inner(&self, open: usize, lit: &Expr) -> Option<&str> {
        let (source, base) = self.source.as_ref()?;
        let at = |offset: usize| offset.checked_sub(*base);
        let inner = source
            .get(at(open)?..at(lit.span.offset + lit.span.length)?)?
            .trim();
        inner.strip_prefix('[')?.strip_suffix(']')
    }

    /// `Vec.filled(n, v)` for the repeat literal `lit` (`vec![v; n]`,
    /// `Vec[v; n]`), whose `[` follows `open`.
    fn vec_filled_rewrite(&self, open: usize, lit: &Expr, count_expr: &Expr) -> Option<String> {
        // The two operands are cut from the text between the
        // brackets, at its `;`, and not from their own spans: an
        // operand that ends or starts with a parenthesized operand
        // (`1 << (m * n)`, `(n)`) has a span that stops short of
        // its parentheses (kata 2174).
        let inner = self.bracket_inner(open, lit)?;
        let semi = top_level_semicolon(inner)?;
        let (value, count) = (inner[..semi].trim(), inner[semi + 1..].trim());
        // A count cast to `usize` (Rust's spelling, carried in by
        // LeetCode's templates) is cast to `i64` as it moves:
        // `Vec.filled` takes an `i64` length, and a `usize` one is
        // refused, so the rewrite of a checking program would not
        // check (B-2026-11-14-13). The cast's type is the count's
        // last word.
        let count = match &count_expr.kind {
            ExprKind::Cast { ty, .. } if ty.is_pointer_int() => {
                let head = count
                    .strip_suffix("usize")
                    .or_else(|| count.strip_suffix("isize"))?;
                format!("{head}i64")
            }
            _ => count.to_string(),
        };
        Some(format!("Vec.filled({count}, {value})"))
    }

    /// The rewrite of the prefix collection literal `lit` (`name` at
    /// `start`) in the spelling design.md § Collection literals keeps
    /// ([`crate::ast::PrefixLiteralFix`]).
    fn prefix_literal_fix(
        &self,
        name: String,
        start: &Span,
        lit: &Expr,
    ) -> crate::ast::PrefixLiteralFix {
        let open = start.offset + start.length;
        let whole = |replacement: String| crate::resolver::TextEdit {
            offset: lit.span.offset,
            length: lit.span.length,
            replacement,
        };
        // Deleting the name leaves the bare literal.
        let bare = crate::resolver::TextEdit {
            offset: start.offset,
            length: start.length,
            replacement: String::new(),
        };
        let (fix, typed_fix) = match (&lit.kind, name.as_str()) {
            (ExprKind::PrefixCollectionLiteral { items, .. }, "Array") if items.is_empty() => {
                (None, Some(bare))
            }
            (ExprKind::PrefixCollectionLiteral { items, .. }, _) if items.is_empty() => {
                (Some(whole(format!("{name}.new()"))), None)
            }
            (ExprKind::PrefixCollectionLiteral { .. }, "Vec") => (Some(bare), None),
            (ExprKind::PrefixCollectionLiteral { .. }, "Set") => (
                self.bracket_inner(open, lit)
                    .map(|inner| whole(format!("Set.from([{inner}])"))),
                Some(bare),
            ),
            (ExprKind::PrefixCollectionLiteral { .. }, "Array" | "VecDeque") => (None, Some(bare)),
            (ExprKind::RepeatLiteral { count, .. }, "Vec") => {
                (self.vec_filled_rewrite(open, lit, count).map(whole), None)
            }
            (ExprKind::RepeatLiteral { .. }, "Array") => (Some(bare), None),
            (ExprKind::MapLiteral { .. }, "Map") => (Some(bare), None),
            (ExprKind::MapLiteral { .. }, "SortedMap") => (
                self.bracket_inner(open, lit)
                    .and_then(map_entries_as_pairs)
                    .map(|pairs| whole(format!("SortedMap.from([{pairs}])"))),
                Some(bare),
            ),
            _ => (None, None),
        };
        crate::ast::PrefixLiteralFix {
            type_name: name,
            fix,
            typed_fix,
        }
    }

    fn parse_prefix_collection_literal(&mut self, name: String, start: &Span) -> Option<Expr> {
        self.advance(); // consume [
        let mut items = Vec::new();
        // Empty literal: `Vec[]` etc.
        if self.check(&Token::RightBracket) {
            self.advance();
            return Some(Expr {
                id: crate::ids::NodeId::DUMMY,
                span: self.span_from(start),
                kind: ExprKind::PrefixCollectionLiteral {
                    type_name: name,
                    items,
                },
            });
        }
        let first = self.parse_expression()?;
        // `Vec[v; n]` / `Array[v; n]` — repeat form. Only meaningful for
        // sequence types; the typechecker rejects `Set[v; n]` / `Map[v; n]`.
        if self.eat(&Token::Semicolon) {
            let count = self.parse_expression()?;
            self.expect(&Token::RightBracket)?;
            return Some(Expr {
                id: crate::ids::NodeId::DUMMY,
                span: self.span_from(start),
                kind: ExprKind::RepeatLiteral {
                    type_name: Some(name),
                    value: Box::new(first),
                    count: Box::new(count),
                },
            });
        }
        // `Map[k: v, k2: v2, ...]` / `SortedMap[k: v, ...]` — prefix-literal
        // map form. The first expression is a key, followed by `:`, then the
        // value. Switch to key-value parsing and emit `MapLiteral` (the same
        // AST shape the bare `["k": v]` form produces) carrying the prefix
        // name, which is the only thing that distinguishes the ordered
        // literal from the hashed one downstream.
        if matches!(name.as_str(), "Map" | "SortedMap") && self.eat(&Token::Colon) {
            let first_val = self.parse_expression()?;
            let mut entries = vec![(first, first_val)];
            while self.eat(&Token::Comma) {
                if self.check(&Token::RightBracket) {
                    break;
                }
                let k = self.parse_expression()?;
                self.expect(&Token::Colon)?;
                let v = self.parse_expression()?;
                entries.push((k, v));
            }
            self.expect(&Token::RightBracket)?;
            return Some(Expr {
                id: crate::ids::NodeId::DUMMY,
                span: self.span_from(start),
                kind: ExprKind::MapLiteral {
                    type_name: Some(name),
                    entries,
                },
            });
        }
        items.push(first);
        while self.eat(&Token::Comma) {
            if self.check(&Token::RightBracket) {
                break;
            }
            items.push(self.parse_expression()?);
        }
        self.expect(&Token::RightBracket)?;
        Some(Expr {
            id: crate::ids::NodeId::DUMMY,
            span: self.span_from(start),
            kind: ExprKind::PrefixCollectionLiteral {
                type_name: name,
                items,
            },
        })
    }

    /// Concrete-type UFCS lookahead — `self.pos` must point at the `[`
    /// following an uppercase identifier. Returns `true` when the bracket
    /// pair encloses a type-shaped expression (first inner token starts a
    /// type, per [`Self::starts_type`]) AND is immediately followed by
    /// `.identifier(` — i.e., the whole prefix forms `TypeName[…].method(`.
    /// Balanced-bracket scan handles nested generics like `Vec[Map[K, V]]`.
    /// On any other shape (collection literal, value-shaped subscript,
    /// trailing `.field` field-access without parens) returns `false` so
    /// the caller falls through to the existing parse paths.
    /// Generic-args-call lookahead (const generics slice 1b). Triggers
    /// at a postfix `[` when `lhs` is a bare identifier or path-without-
    /// generic-args, the bracket contents contain a `,` separator
    /// (disambiguating from `arr[i]` indexing), and the matching `]` is
    /// immediately followed by `(`. The bracket contents then parse as
    /// `Vec<GenericArg>` via the shared `parse_generic_type_args` so the
    /// call site carries mixed type / const args.
    fn lookahead_generic_args_call(&self, lhs: &Expr) -> bool {
        if !matches!(
            &lhs.kind,
            ExprKind::Identifier(_)
                | ExprKind::Path {
                    generic_args: None,
                    ..
                }
        ) {
            return false;
        }
        // `Option[dyn Shape].size_of()`: a `dyn` type cannot be an index, so
        // the brackets are type arguments whatever follows them (design.md
        // § Generics, a qualified receiver).
        if matches!(
            self.tokens.get(self.pos + 1).map(|t| &t.token),
            Some(Token::Dyn)
        ) {
            return true;
        }
        // Balanced bracket scan from the opening `[` at self.pos.
        let mut depth: usize = 0;
        let mut saw_top_comma = false;
        let mut i = self.pos;
        while i < self.tokens.len() {
            match &self.tokens[i].token {
                Token::LeftBracket => depth += 1,
                Token::Comma if depth == 1 => saw_top_comma = true,
                Token::RightBracket => {
                    depth -= 1;
                    if depth == 0 {
                        let next = self.tokens.get(i + 1).map(|t| &t.token);
                        return saw_top_comma && matches!(next, Some(Token::LeftParen));
                    }
                }
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// Whether `e`, in receiver position, names a type: a primitive type
    /// name, a Type-class identifier, or a type path with arguments
    /// (`Vec[i64]`). design.md §3: such a name is never a value.
    fn is_type_receiver(e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Identifier(n) => {
                crate::effectchecker::LOWERED_OP_HEADS.contains(&n.as_str()) || starts_upper(n)
            }
            ExprKind::Path {
                segments,
                generic_args: Some(_),
            } => segments.len() == 1,
            _ => false,
        }
    }

    /// `T.size_of()` / `T.align_of()` (design.md § Unsafe, the layout
    /// queries): the size or alignment of `T` as an `i64`. Built as the
    /// intrinsic call with `T` as its generic argument, cast to `i64`, so
    /// every phase after the parser handles it as before. `ty` is a
    /// receiver [`Self::is_type_receiver`] accepted.
    fn layout_query(ty: Expr, name: &str, span: Span, args: Vec<CallArg>) -> Expr {
        let dummy = crate::ids::NodeId::DUMMY;
        let path = |segments: Vec<String>, generic_args: Option<Vec<GenericArg>>| TypeExpr {
            kind: TypeKind::Path(PathExpr {
                segments,
                generic_args,
                effect_args: None,
                span: ty.span,
            }),
            span: ty.span,
        };
        let arg = match &ty.kind {
            ExprKind::Path {
                segments,
                generic_args,
            } => path(segments.clone(), generic_args.clone()),
            ExprKind::Identifier(n) => path(vec![n.clone()], None),
            _ => unreachable!("not a type receiver"),
        };
        let call = Expr {
            id: dummy,
            span,
            kind: ExprKind::Call {
                callee: Box::new(Expr {
                    id: dummy,
                    span,
                    kind: ExprKind::Path {
                        segments: vec![name.to_string()],
                        generic_args: Some(vec![GenericArg::Type(arg)]),
                    },
                }),
                args,
            },
        };
        Expr {
            id: dummy,
            span,
            kind: ExprKind::Cast {
                expr: Box::new(call),
                ty: path(vec!["i64".to_string()], None),
            },
        }
    }

    fn lookahead_concrete_type_ufcs(&self) -> bool {
        // Require at least one token inside `[…]` and check it is a
        // type-start; rejects `Vec[1, 2].push(3)` (integer literal start)
        // before any bracket scan.
        let inner_start = self.pos + 1;
        if inner_start >= self.tokens.len() {
            return false;
        }
        if !Self::starts_type(&self.tokens[inner_start].token) {
            return false;
        }
        // Balanced-bracket scan from the opening `[`.
        let mut depth: usize = 0;
        let mut i = self.pos;
        while i < self.tokens.len() {
            match &self.tokens[i].token {
                Token::LeftBracket => depth += 1,
                Token::RightBracket => {
                    depth -= 1;
                    if depth == 0 {
                        // After matching `]`, expect `.IDENT (` for UFCS
                        // dispatch.
                        let a = i + 1;
                        let b = i + 2;
                        let c = i + 3;
                        if c >= self.tokens.len() {
                            return false;
                        }
                        return self.tokens[a].token == Token::Dot
                            && matches!(self.tokens[b].token, Token::Identifier { .. })
                            && self.tokens[c].token == Token::LeftParen;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// `TypeName[Type, ...].Variant` — a qualified FIELD-LESS enum-variant
    /// constant carrying explicit generic arguments, e.g. `Ho[i64].Empty`.
    ///
    /// Sibling of [`Self::lookahead_concrete_type_ufcs`], and the reason it is
    /// a separate predicate rather than a relaxation of it: that one requires
    /// `.IDENT (`, because a UFCS dispatch is a CALL. A field-less variant has
    /// no argument list at all, so it never matched, and `Ho[i64].Empty` fell
    /// to the postfix loop as `Index(Ho, i64)` followed by a field access —
    /// which then reported TWO "is a type, not a function" errors, one for
    /// `Ho` and one for `i64` (B-2026-09-13-25). design.md § 588 lists the
    /// qualified field-less variant as a valid argument form, and it is the
    /// one case where the pin is load-bearing: a payload-free variant gives
    /// inference nothing to read `T` from, so `Ho.Empty` alone cannot say
    /// which `Ho[T]` it is.
    ///
    /// Requires the name after the `.` to be Type-class and NOT followed by
    /// `(` or `{`: the call form is the UFCS predicate's, and the brace form
    /// is a generic struct-variant literal, which is not this shape.
    fn lookahead_generic_variant_const(&self) -> bool {
        let inner_start = self.pos + 1;
        if inner_start >= self.tokens.len() {
            return false;
        }
        if !Self::starts_type(&self.tokens[inner_start].token) {
            return false;
        }
        let mut depth: usize = 0;
        let mut i = self.pos;
        while i < self.tokens.len() {
            match &self.tokens[i].token {
                Token::LeftBracket => depth += 1,
                Token::RightBracket => {
                    depth -= 1;
                    if depth == 0 {
                        let a = i + 1;
                        let b = i + 2;
                        if b >= self.tokens.len() {
                            return false;
                        }
                        if self.tokens[a].token != Token::Dot {
                            return false;
                        }
                        let Token::Identifier { name, .. } = &self.tokens[b].token else {
                            return false;
                        };
                        if !starts_upper(name) {
                            return false;
                        }
                        return !matches!(
                            self.tokens.get(i + 3).map(|t| &t.token),
                            Some(Token::LeftParen) | Some(Token::LeftBrace)
                        );
                    }
                }
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// `TypeName[Type, ...].Variant { field: value }` — a qualified
    /// STRUCT-SHAPED enum variant carrying explicit generic arguments,
    /// e.g. `Sh[i64].S { v: 3 }` (B-2026-09-14-4).
    ///
    /// The third corner of the `Name[Args].Variant` grid, and the last one to
    /// work. [`Self::lookahead_concrete_type_ufcs`] takes the CALL form
    /// (`.IDENT (`), [`Self::lookahead_generic_variant_const`] the field-less
    /// one (`.IDENT` with no `(` or `{`), and
    /// [`Self::lookahead_generic_struct_literal`] a generic STRUCT literal —
    /// which wants `{` IMMEDIATELY after the matching `]` and so has no notion
    /// of an intervening `.Variant` segment. `Sh[i64].S {` matched none of
    /// them, the `[` was read as a subscript, and the brace opened a block:
    /// `Expected Semicolon, found LeftBrace` in statement position and
    /// `Expected RightParen, found LeftBrace` as an argument.
    fn lookahead_generic_variant_struct_literal(&self) -> bool {
        let inner_start = self.pos + 1;
        if inner_start >= self.tokens.len() {
            return false;
        }
        if !Self::starts_type(&self.tokens[inner_start].token) {
            return false;
        }
        let mut depth: usize = 0;
        let mut i = self.pos;
        while i < self.tokens.len() {
            match &self.tokens[i].token {
                Token::LeftBracket => depth += 1,
                Token::RightBracket => {
                    depth -= 1;
                    if depth == 0 {
                        let a = i + 1;
                        let b = i + 2;
                        if b >= self.tokens.len() {
                            return false;
                        }
                        if self.tokens[a].token != Token::Dot {
                            return false;
                        }
                        let Token::Identifier { name, .. } = &self.tokens[b].token else {
                            return false;
                        };
                        if !starts_upper(name) {
                            return false;
                        }
                        // Same brace judgement the plain generic-struct-literal
                        // sibling makes, one segment further along.
                        return self.looks_like_struct_literal_at(i + 3);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// B-2026-10-06-126 — `.collect::<Vec<i64>>()` / `.sum::[i64]()` is
    /// Rust's turbofish. Kāra has no call-site type arguments (design.md
    /// § Generics: annotate the binding, or qualify the receiver), and the
    /// `::` used to surface as "Expected Semicolon, found ColonColon" -- or
    /// whatever the enclosing construct expected next -- at the `::`. Name
    /// it, skip the type list so the call still parses, and offer its
    /// deletion as a fix. Called with the method name consumed.
    fn reject_method_turbofish(&mut self, receiver: Span) {
        let method = match self.pos.checked_sub(1).map(|i| &self.tokens[i].token) {
            Some(Token::Identifier { name, .. }) => name.clone(),
            _ => String::new(),
        };
        // `s.parse[i32]()`: the type in brackets, as Kāra spells a type
        // list, where Rust writes `::<i32>`. It read as an index of `parse`
        // by `i32`, and the error said `i32` is not a function and to cast,
        // which does not parse a string. Only a primitive's name is taken,
        // so an index by a variable is never read this way.
        // B-2026-11-18-7.
        let bracketed = method == "parse"
            && self.check(&Token::LeftBracket)
            && matches!(
                self.peek_token_ref_at(1),
                Token::Identifier { name, .. } if matches!(
                    name.as_str(),
                    "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8" | "u16" | "u32"
                        | "u64" | "u128" | "usize" | "f32" | "f64" | "bool" | "char"
                )
            )
            && matches!(self.peek_token_ref_at(2), Token::RightBracket)
            && matches!(self.peek_token_ref_at(3), Token::LeftParen)
            && matches!(self.peek_token_ref_at(4), Token::RightParen);
        // `it.collect[Vec[String]]()`, and `sum` / `product` the same way:
        // a type in brackets, which read as the field `collect` indexed by
        // `Vec[String]`, and `karac fix` then took the deprecated `Vec[..]`
        // literal's fix-it and wrote `.collect[[String]]()`. Taken only when
        // the bracket holds a type's name (a capital or a primitive) and the
        // empty call follows its `]` (kata 2288, B-2026-11-18-86).
        let bracketed = bracketed
            || (matches!(method.as_str(), "collect" | "sum" | "product")
                && self.check(&Token::LeftBracket)
                && self.bracketed_type_then_empty_call());
        if !bracketed
            && (!self.check(&Token::ColonColon)
                || !matches!(
                    self.peek_token_ref_at(1),
                    Token::LessThan | Token::LeftBracket
                ))
        {
            return;
        }
        let start = self.current_span();
        let dot = self
            .pos
            .checked_sub(2)
            .map(|i| &self.tokens[i])
            .filter(|t| t.token == Token::Dot)
            .map(|t| t.span.offset);
        // Where the receiver's last token ends: a `from_iter` rewrite closes
        // its call there, so the line break of a chain written
        // `it\n    .collect::<T>()` is not left inside the parentheses
        // (kata 2138).
        let receiver_end = self
            .pos
            .checked_sub(3)
            .map(|i| self.tokens[i].span)
            .map(|s| s.offset + s.length)
            .filter(|&e| dot.is_some_and(|d| e <= d));
        // Where the receiver's first token is: a parenthesized receiver
        // keeps its inner span, so `(0..n).flat_map(..)` would start at `0`
        // and a `from_iter(` written there lands inside the parentheses
        // (kata 1181).
        let receiver_start = dot.map_or(receiver.offset, |d| {
            self.receiver_start_past_parens(receiver.offset, receiver_end.unwrap_or(d))
        });
        if !bracketed {
            self.advance();
        }
        let open = self.pos;
        // One depth counter for both bracket kinds: the list is a type, so
        // `<` and `[` only ever nest properly, and `>>` closes two.
        let mut depth: i64 = 0;
        loop {
            match self.peek_token_ref() {
                Token::LessThan | Token::LeftBracket => depth += 1,
                Token::GreaterThan | Token::RightBracket => depth -= 1,
                Token::GreaterGreater => depth -= 2,
                Token::EOF | Token::Semicolon | Token::LeftBrace | Token::RightBrace => break,
                _ => {}
            }
            self.advance();
            if depth <= 0 {
                break;
            }
        }
        let last = self.tokens[self.pos - 1].span;
        let end = last.offset + last.length;
        let ty = self.turbofish_binding_type(open, self.pos);
        let what = if bracketed {
            "a type in brackets after a method name is a call-site type argument"
        } else {
            "`::<..>` after a method name is Rust's turbofish"
        };
        // A `collect` / `sum` / `product` whose result is the receiver of a
        // further call (`it.collect::<Vec<String>>().join(", ")`): its type
        // cannot come from where it is used, so deleting the list leaves an
        // error far from here. Name the typed `let` instead, with no fix
        // (B-2026-10-29-8).
        if matches!(method.as_str(), "collect" | "sum" | "product") && self.call_is_a_receiver() {
            // `it.collect::<Vec<&str>>().join(..)`: the collection's own
            // `from_iter` names the type at the call and keeps the order of
            // evaluation, so the fix writes `Vec[Str].from_iter(it).join(..)`
            // (B-2026-11-10-42).
            // `it.collect::<Vec<_>>().join(..)`: the holes leave the element
            // to `from_iter`, which infers it from the iterator, so the fix
            // names the bare collection (B-2026-11-15-151).
            let target = ty
                .as_deref()
                .and_then(collect_target_type)
                .or_else(|| self.turbofish_hole_collection(open, self.pos));
            if let (true, Some(t), Some(dot)) = (method == "collect", target, dot) {
                if matches!(self.peek_token_ref_at(1), Token::RightParen) {
                    let close = self.tokens[self.pos + 1].span;
                    self.error_at(
                        &format!(
                            "{what}; Kāra has no \
                             call-site type arguments, and this `collect`'s result is the \
                             receiver of a further call -- the collection is named before \
                             the call: `{t}.from_iter(it)`"
                        ),
                        start,
                    );
                    self.fix_diffs.insert(
                        crate::resolver::SpanKey::from_span(&start),
                        vec![
                            crate::resolver::TextEdit {
                                offset: receiver_start,
                                length: 0,
                                replacement: format!("{t}.from_iter("),
                            },
                            crate::resolver::TextEdit {
                                offset: receiver_end.unwrap_or(dot),
                                length: close.offset + close.length - receiver_end.unwrap_or(dot),
                                replacement: ")".to_string(),
                            },
                        ],
                    );
                    self.from_iter_ends.push(close.offset + close.length);
                    self.turbofishes.push((start, method, self.pos, None));
                    return;
                }
            }
            let shown = ty.clone().unwrap_or_else(|| "T".to_string());
            self.error_at(
                &format!(
                    "{what}; Kāra has no call-site \
                     type arguments, and this `{method}`'s result is the receiver of a \
                     further call, so its type cannot be inferred from its use: bind it \
                     first with a typed `let` (`let v: {shown} = it.{method}();`) and call \
                     on `v`"
                ),
                start,
            );
            self.turbofishes.push((start, method, self.pos, ty));
            return;
        }
        // `it.collect::<String>() == w`: `==` takes its own right-hand type
        // (`PartialEq[Rhs]`), so a comparison fixes nothing about what
        // `collect` builds and deleting the list leaves it unsolved
        // (B-2026-10-29-36). The type the list names is the receiver of the
        // collection's own `from_iter`, which `collect` calls: the fix
        // writes `String.from_iter(it) == w` (kata 2108).
        if let (true, Some(t), Some(dot)) = (method == "collect", &ty, dot) {
            if self.check(&Token::LeftParen)
                && matches!(self.peek_token_ref_at(1), Token::RightParen)
                && self.call_is_an_equality_operand(receiver)
            {
                let close = self.tokens[self.pos + 1].span;
                self.error_at(
                    &format!(
                        "{what}; Kāra has no \
                         call-site type arguments, and a comparison does not fix what \
                         `collect` builds -- name the collection before the call, as the \
                         receiver of its `from_iter`: `{t}.from_iter(it)`"
                    ),
                    start,
                );
                self.fix_diffs.insert(
                    crate::resolver::SpanKey::from_span(&start),
                    vec![
                        crate::resolver::TextEdit {
                            offset: receiver_start,
                            length: 0,
                            replacement: format!("{t}.from_iter("),
                        },
                        crate::resolver::TextEdit {
                            offset: receiver_end.unwrap_or(dot),
                            length: close.offset + close.length - receiver_end.unwrap_or(dot),
                            replacement: ")".to_string(),
                        },
                    ],
                );
                self.turbofishes.push((start, method, self.pos, None));
                return;
            }
        }
        // `s.parse::<i64>()`: the type argument names what is parsed to, and
        // Kāra names it as the receiver of an associated call, so the fix
        // writes `i64.parse(s)` (B-2026-10-29-39).
        if let (true, Some(t), Some(dot)) = (method == "parse", &ty, dot) {
            // On a `collect::<T>()` whose `from_iter` rewrite is offered this
            // round, the two edits would insert at one offset; the `parse`
            // edit waits, or the `collect` it moved into its argument would
            // lose its type (kata 2119).
            if self.from_iter_ends.contains(&dot) {
                self.error_at(
                    &format!(
                        "`::<..>` after a method name is Rust's turbofish; Kāra has no \
                         call-site type arguments -- the type to parse to is named before \
                         the call: `{t}.parse(s)`"
                    ),
                    start,
                );
                self.turbofishes.push((start, method, self.pos, None));
                return;
            }
            if self.check(&Token::LeftParen)
                && matches!(self.peek_token_ref_at(1), Token::RightParen)
            {
                let close = self.tokens[self.pos + 1].span;
                self.error_at(
                    &format!(
                        "{what}; Kāra has no call-site type arguments -- the type to parse \
                         to is named before the call: `{t}.parse(s)`"
                    ),
                    start,
                );
                self.fix_diffs.insert(
                    crate::resolver::SpanKey::from_span(&start),
                    vec![
                        crate::resolver::TextEdit {
                            offset: receiver_start,
                            length: 0,
                            replacement: format!("{t}.parse("),
                        },
                        crate::resolver::TextEdit {
                            offset: receiver_end.unwrap_or(dot),
                            length: close.offset + close.length - receiver_end.unwrap_or(dot),
                            replacement: ")".to_string(),
                        },
                    ],
                );
                self.turbofishes.push((start, method, self.pos, None));
                return;
            }
        }
        // `xs.flat_map(|n| n.digits().collect::<Vec<i32>>())`, and
        // `i64.parse(it.collect::<String>())`: a `collect` that ends an
        // argument of a method call. A method's parameter is generic or a
        // closure's return, so neither fixes what `collect` builds, and
        // deleting the list left it unsolved with no fix. The collection's
        // own `from_iter` names it in place (kata 2553, B-2026-12-04-13).
        // An argument of a plain function call keeps the delete: the
        // function's parameter type is the target (kata 2861). A `collect`
        // that is a whole statement is the same: nothing fixes what it
        // builds, and an f-string hole formats any type, so
        // `f"{it.collect::<String>()}"` (a statement in the hole's re-parse)
        // lost its type to the delete too (kata 1927, B-2026-12-02-218).
        if let (true, Some(dot)) = (method == "collect", dot) {
            let target = ty
                .as_deref()
                .and_then(collect_target_type)
                .or_else(|| self.turbofish_hole_collection(open, self.pos));
            if let Some(t) = target {
                let whole_statement = self.call_is_a_whole_statement(receiver_start);
                if self.check(&Token::LeftParen)
                    && matches!(self.peek_token_ref_at(1), Token::RightParen)
                    && (whole_statement || self.call_ends_a_method_argument(receiver_start))
                {
                    let close = self.tokens[self.pos + 1].span;
                    let why = if whole_statement {
                        "nothing here fixes what this `collect` builds"
                    } else {
                        "a method's parameter does not fix what this `collect` builds"
                    };
                    self.error_at(
                        &format!(
                            "{what}; Kāra has no call-site type arguments, and {why} -- \
                             name the collection before the call, as the receiver of its \
                             `from_iter`: `{t}.from_iter(it)`"
                        ),
                        start,
                    );
                    self.fix_diffs.insert(
                        crate::resolver::SpanKey::from_span(&start),
                        vec![
                            crate::resolver::TextEdit {
                                offset: receiver_start,
                                length: 0,
                                replacement: format!("{t}.from_iter("),
                            },
                            crate::resolver::TextEdit {
                                offset: receiver_end.unwrap_or(dot),
                                length: close.offset + close.length - receiver_end.unwrap_or(dot),
                                replacement: ")".to_string(),
                            },
                        ],
                    );
                    self.from_iter_ends.push(close.offset + close.length);
                    self.turbofishes.push((start, method, self.pos, None));
                    return;
                }
            }
        }
        self.turbofishes.push((start, method, self.pos, ty));
        self.error_at(
            &format!(
                "{what}; Kāra has no call-site type arguments -- remove it and annotate \
                 the binding instead (`let v: Vec[i64] = it.collect();`)"
            ),
            start,
        );
        self.fix_edits.insert(
            crate::resolver::SpanKey::from_span(&start),
            crate::resolver::TextEdit {
                offset: start.offset,
                length: end - start.offset,
                replacement: String::new(),
            },
        );
    }

    /// At a `[`: whether it holds a type's name (a capitalised name or a
    /// primitive's) up to its matching `]`, and `()` follows.
    fn bracketed_type_then_empty_call(&self) -> bool {
        let typeish = match self.peek_token_ref_at(1) {
            Token::Identifier { name, .. } => {
                name.starts_with(|c: char| c.is_ascii_uppercase())
                    || matches!(
                        name.as_str(),
                        "i8" | "i16"
                            | "i32"
                            | "i64"
                            | "i128"
                            | "isize"
                            | "u8"
                            | "u16"
                            | "u32"
                            | "u64"
                            | "u128"
                            | "usize"
                            | "f32"
                            | "f64"
                            | "bool"
                            | "char"
                    )
            }
            _ => false,
        };
        if !typeish {
            return false;
        }
        let mut depth: i64 = 0;
        for i in self.pos..self.tokens.len() {
            match self.tokens[i].token {
                Token::LeftBracket => depth += 1,
                Token::RightBracket => {
                    depth -= 1;
                    if depth == 0 {
                        return matches!(
                            self.tokens.get(i + 1).map(|t| &t.token),
                            Some(Token::LeftParen)
                        ) && matches!(
                            self.tokens.get(i + 2).map(|t| &t.token),
                            Some(Token::RightParen)
                        );
                    }
                }
                Token::EOF | Token::Semicolon | Token::LeftBrace | Token::RightBrace => {
                    return false
                }
                _ => {}
            }
        }
        false
    }

    /// Whether the call whose `(` is the current token is followed by a
    /// further `.method` / `?.method`, which makes its result a receiver.
    fn call_is_a_receiver(&self) -> bool {
        if !self.check(&Token::LeftParen) {
            return false;
        }
        let mut depth = 0usize;
        for (i, t) in self.tokens.iter().enumerate().skip(self.pos) {
            match t.token {
                Token::LeftParen | Token::LeftBracket | Token::LeftBrace => depth += 1,
                Token::RightParen | Token::RightBracket | Token::RightBrace => {
                    depth -= 1;
                    if depth == 0 {
                        return matches!(
                            self.tokens.get(i + 1).map(|t| &t.token),
                            Some(Token::Dot | Token::QuestionDot)
                        );
                    }
                }
                Token::EOF => return false,
                _ => {}
            }
        }
        false
    }

    /// Whether the empty call at the cursor, on a receiver starting at
    /// `receiver_start`, is a whole statement: a `{`, `;` or `}` just
    /// before the receiver and a `;` just after the call. An f-string hole
    /// is re-parsed as a statement, so a `collect` that is the whole of a
    /// hole counts (B-2026-12-02-218); a `let` value, a `return`, an
    /// assignment and a tail expression do not, as their type comes from
    /// the binding, the signature or the expected type.
    fn call_is_a_whole_statement(&self, receiver_start: usize) -> bool {
        if !matches!(
            self.tokens.get(self.pos + 2).map(|t| &t.token),
            Some(Token::Semicolon)
        ) {
            return false;
        }
        self.tokens[..self.pos]
            .iter()
            .position(|t| t.span.offset == receiver_start)
            .and_then(|i| i.checked_sub(1))
            .is_some_and(|i| {
                matches!(
                    self.tokens[i].token,
                    Token::LeftBrace | Token::Semicolon | Token::RightBrace
                )
            })
    }

    /// Whether the empty call at the cursor, on a receiver starting at
    /// `receiver_start`, ends an argument of a method call: the token after
    /// its `)` is `,` or `)`, and the nearest unclosed bracket before the
    /// receiver is a `(` that follows `.name` (`xs.flat_map(|n| ..)`,
    /// `i64.parse(..)`). The tail of a closure's block body counts as its
    /// end (`.flat_map(|n| { ..; it.collect::<T>() })`). A `[` met first, a
    /// `{` that is no closure's body, or a `(` of a plain call answers no.
    fn call_ends_a_method_argument(&self, receiver_start: usize) -> bool {
        let Some(first) = self.tokens[..self.pos]
            .iter()
            .position(|t| t.span.offset == receiver_start)
        else {
            return false;
        };
        let tok = |i: usize| self.tokens.get(i).map(|t| &t.token);
        // The token just past what the call ends: the argument, or the
        // closure body's block whose tail it is.
        let mut after = self.pos + 2;
        let mut depth: i64 = 0;
        let mut i = first;
        while i > 0 {
            i -= 1;
            match self.tokens[i].token {
                Token::RightParen | Token::RightBracket | Token::RightBrace => depth += 1,
                Token::LeftParen if depth == 0 => {
                    return matches!(tok(after), Some(Token::Comma | Token::RightParen))
                        && i >= 2
                        && matches!(self.tokens[i - 1].token, Token::Identifier { .. })
                        && matches!(self.tokens[i - 2].token, Token::Dot | Token::QuestionDot);
                }
                Token::LeftBrace if depth == 0 => {
                    // A closure's block body (`|n| {`), whose `}` follows
                    // the call: the closure is what ends the argument.
                    if !matches!(tok(after), Some(Token::RightBrace))
                        || !matches!(tok(i.wrapping_sub(1)), Some(Token::Pipe | Token::PipePipe))
                    {
                        return false;
                    }
                    after += 1;
                }
                Token::Semicolon if depth == 0 => {
                    if !matches!(tok(after), Some(Token::RightBrace)) {
                        return false;
                    }
                }
                Token::LeftBracket if depth == 0 => return false,
                Token::LeftParen | Token::LeftBracket | Token::LeftBrace => depth -= 1,
                Token::EOF => return false,
                _ => {}
            }
        }
        false
    }

    /// Whether the call about to be parsed, `()` at the cursor, is an
    /// operand of `==` or `!=`: the token after its `)` is one, or the token
    /// before its receiver, which starts at `receiver`, is.
    fn call_is_an_equality_operand(&self, receiver: Span) -> bool {
        let eq = |t: Option<&Token>| matches!(t, Some(Token::EqualEqual | Token::BangEqual));
        if eq(self.tokens.get(self.pos + 2).map(|t| &t.token)) {
            return true;
        }
        self.tokens[..self.pos]
            .iter()
            .position(|t| t.span.offset == receiver.offset)
            .and_then(|i| i.checked_sub(1))
            .is_some_and(|i| eq(Some(&self.tokens[i].token)))
    }

    /// The Kāra spelling of the turbofish list whose tokens run from `open`
    /// (its `<` or `[`) to just before `after`, when it is one type a `let`
    /// annotation can carry: `<Vec<char>>` is `Vec[char]`. None for two or
    /// more arguments, a `_` (an annotation takes no placeholder), an
    /// unclosed list, or a parser without its source text.
    /// The bare collection a turbofish with `_` holes names
    /// (`Vec` for `Vec<_>`, `Map` for `HashMap<_, _>`), or `None` when the
    /// list is not a known collection with holes in its arguments.
    /// The offset a receiver really starts at when it opens with a
    /// parenthesized expression: each `(` just before its first token whose
    /// `)` closes before `end`, where the receiver's last token ends, opens
    /// only the receiver's head (`(0..n).flat_map(..)`), so the call opens
    /// before it. One that closes at `end` wraps the whole receiver, so a
    /// call opened inside it is whole (`(s.trim()).parse::<i64>()` ->
    /// `(i64.parse(s.trim()))`), and one that closes after it is an outer
    /// call's (`f(it.collect::<T>())`); both stay outside (kata 1181).
    fn receiver_start_past_parens(&self, offset: usize, end: usize) -> usize {
        let mut first = self.tokens.partition_point(|t| t.span.offset < offset);
        if self.tokens.get(first).map(|t| t.span.offset) != Some(offset) {
            return offset;
        }
        while first > 0 && self.tokens[first - 1].token == Token::LeftParen {
            let mut depth: i64 = 0;
            let mut closes_inside = false;
            for t in &self.tokens[first - 1..] {
                if t.span.offset + t.span.length >= end {
                    break;
                }
                match t.token {
                    Token::LeftParen => depth += 1,
                    Token::RightParen => {
                        depth -= 1;
                        if depth == 0 {
                            closes_inside = true;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if !closes_inside {
                break;
            }
            first -= 1;
        }
        self.tokens[first].span.offset
    }

    fn turbofish_hole_collection(&self, open: usize, after: usize) -> Option<String> {
        let name = match &self.tokens.get(open + 1)?.token {
            Token::Identifier { name, .. } => name.clone(),
            _ => return None,
        };
        if !matches!(
            self.tokens.get(open + 2)?.token,
            Token::LessThan | Token::LeftBracket
        ) || !self
            .tokens
            .get(open + 3..after)?
            .iter()
            .any(|t| t.token == Token::Underscore)
        {
            return None;
        }
        let outer = match name.as_str() {
            "HashMap" => "Map",
            "HashSet" => "Set",
            "BTreeMap" => "SortedMap",
            "BTreeSet" => "SortedSet",
            n @ ("Vec" | "Set" | "Map" | "SortedSet" | "SortedMap" | "VecDeque") => n,
            _ => return None,
        };
        Some(outer.to_string())
    }

    fn turbofish_binding_type(&self, open: usize, after: usize) -> Option<String> {
        let (source, base) = self.source.as_ref()?;
        let first = self.tokens.get(open + 1)?.span;
        let close = self.tokens.get(after.checked_sub(1)?)?;
        if after <= open + 2
            || !matches!(
                close.token,
                Token::GreaterThan | Token::RightBracket | Token::GreaterGreater
            )
        {
            return None;
        }
        let mut depth = 0usize;
        for t in &self.tokens[open + 1..after - 1] {
            match t.token {
                Token::LessThan | Token::LeftBracket | Token::LeftParen => depth += 1,
                Token::GreaterThan | Token::RightBracket | Token::RightParen => {
                    depth = depth.checked_sub(1)?
                }
                Token::GreaterGreater => depth = depth.checked_sub(2)?,
                Token::Comma if depth == 0 => return None,
                Token::Underscore => return None,
                _ => {}
            }
        }
        // `>>` closes the list and one inner level: keep the inner half.
        let end = match close.token {
            Token::GreaterGreater => close.span.offset + 1,
            _ => close.span.offset,
        };
        let text = source.get(first.offset.checked_sub(*base)?..end.checked_sub(*base)?)?;
        if text.contains(['\n', '/', '"']) {
            return None;
        }
        Some(text.replace('<', "[").replace('>', "]"))
    }

    /// `Name[Args] { field: value }` — a struct literal carrying EXPLICIT
    /// generic arguments (design.md § Typestate via Phantom Type Parameters,
    /// `Connection[Disconnected] { socket: ... }`). Mirrors
    /// [`Self::lookahead_concrete_type_ufcs`]'s balanced-bracket scan, but
    /// requires the token after the matching `]` to be a `{` whose contents
    /// look like a struct-literal body rather than a block.
    ///
    /// Without this the postfix `[` loop reads `C[S]` as a SUBSCRIPT and the
    /// following `{` as a block, so `let c = C[S] { fd: 1 };` failed with
    /// "Expected Semicolon, found LeftBrace" and the same literal in tail
    /// position with "Expected expression, found Colon" — two different
    /// messages for one cause. Kāra has no turbofish, so there is no `::<>`
    /// spelling to disambiguate with. B-2026-08-24-3.
    fn lookahead_generic_struct_literal(&self) -> bool {
        // Require at least one token inside `[…]` and check it is a type-start,
        // so a value-shaped subscript (`grid[0] { … }`) never reaches the scan.
        let inner_start = self.pos + 1;
        if inner_start >= self.tokens.len() {
            return false;
        }
        if !Self::starts_type(&self.tokens[inner_start].token) {
            return false;
        }
        let mut depth: usize = 0;
        let mut i = self.pos;
        while i < self.tokens.len() {
            match &self.tokens[i].token {
                Token::LeftBracket => depth += 1,
                Token::RightBracket => {
                    depth -= 1;
                    if depth == 0 {
                        return self.looks_like_struct_literal_at(i + 1);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// First-token heuristic for "looks like the start of a type expression"
    /// — used by [`Self::lookahead_concrete_type_ufcs`] to reject value-
    /// shaped collection contents (integer literals, string literals, etc.)
    /// before committing to the UFCS branch.
    fn starts_type(tok: &Token) -> bool {
        matches!(
            tok,
            Token::Identifier { .. }
                | Token::SelfType
                | Token::Ref
                | Token::Mut
                | Token::Star
                | Token::LeftParen
        )
    }

    fn looks_like_struct_literal(&self) -> bool {
        self.looks_like_struct_literal_at(self.pos)
    }

    /// [`Self::looks_like_struct_literal`] against an ARBITRARY `{` position
    /// rather than `self.pos`. Needed by
    /// [`Self::lookahead_generic_struct_literal`], which has to judge the brace
    /// that follows a `[…]` generic-argument group without consuming it first.
    fn looks_like_struct_literal_at(&self, brace_pos: usize) -> bool {
        if !matches!(
            self.tokens.get(brace_pos).map(|t| &t.token),
            Some(Token::LeftBrace)
        ) {
            return false;
        }
        self.looks_like_struct_literal_body_at(brace_pos)
    }

    fn looks_like_struct_literal_body_at(&self, brace_pos: usize) -> bool {
        // Heuristic to disambiguate `Name { ... }` (struct literal) from
        // `expr { ... }` (expression followed by block).
        //
        // `{ ident :` — struct literal (explicit field)
        // `{ ident ,` — shorthand struct literal (at least 2 fields)
        // `{ ident }` — single-field shorthand struct literal (`P { a }`)
        // `{ }` — empty struct literal (outside a condition, as `{ ident }`)
        // `{ ..` — struct update
        //
        // The single-field shorthand `{ ident }` is genuinely ambiguous with a
        // block containing one expression (`if a > b { x }` must read `b`'s
        // value then the branch body `{ x }`). It is therefore accepted as a
        // struct literal EXCEPT in a `no_struct_literal` position — an
        // `if`/`while`/`for` condition — where the trailing `{` opens the body.
        // Without this a legitimate value-position single-field struct literal
        // (`fn mk(a: i64) -> P { P { a } }`, `let p = P { a };`) misparsed as
        // `P` followed by a block and failed with "expected 'P', found 'i64'"
        // (or a stray-brace parse error) — B-2026-07-08-23.
        if brace_pos + 2 >= self.tokens.len() {
            return false;
        }
        let next = &self.tokens[brace_pos + 1].token;
        let after = &self.tokens[brace_pos + 2].token;
        if matches!(
            (next, after),
            (Token::Identifier { .. }, Token::Colon)
                | (Token::Identifier { .. }, Token::Comma)
                | (Token::DotDot, _)
        ) {
            return true;
        }
        // A structural marker as the first field's name (`D { private: x }`)
        // is reported by the field parser, not read as a block
        // (B-2026-11-09-92).
        if matches!(after, Token::Colon)
            && next
                .keyword_spelling()
                .is_some_and(|kw| !crate::token::is_raw_escapable(kw))
        {
            return true;
        }
        // `{ }` is an empty struct literal or an empty block, as ambiguous as
        // `{ ident }`: in a condition it is the body (`if c == EOL { } else
        // { .. }`, B-2026-10-15-46).
        !self.no_struct_literal
            && matches!(
                (next, after),
                (Token::Identifier { .. }, Token::RightBrace) | (Token::RightBrace, _)
            )
    }

    /// Parse an expression with the `no_struct_literal` restriction ACTIVE — a
    /// bare `Name { … }` reads as `Name` + a following body block, not a struct
    /// literal. Used for `if`/`while`/`for` conditions. Saves and restores the
    /// prior flag so nested/sequential parses are unaffected.
    fn parse_condition_expr(&mut self) -> Option<Expr> {
        let saved = (self.no_struct_literal, self.keyword_block_is_name);
        self.no_struct_literal = true;
        self.keyword_block_is_name = true;
        let r = self.parse_expression();
        (self.no_struct_literal, self.keyword_block_is_name) = saved;
        r
    }

    /// Run `f` with the `no_struct_literal` restriction CLEARED — struct
    /// literals parse normally. Applied at the entry of every delimited
    /// sub-expression (parens, call args, array literals, struct-literal field
    /// values) so a struct literal nested inside a restricted condition still
    /// parses. A no-op when the flag was already clear (the common case).
    fn with_struct_literals<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let saved = (self.no_struct_literal, self.keyword_block_is_name);
        self.no_struct_literal = false;
        self.keyword_block_is_name = false;
        let r = f(self);
        (self.no_struct_literal, self.keyword_block_is_name) = saved;
        r
    }

    fn parse_struct_literal_body(&mut self, path: Vec<String>, start: &Span) -> Option<Expr> {
        self.parse_struct_literal_body_generic(path, None, start)
    }

    /// `parse_struct_literal_body` with explicit generic arguments written at
    /// the literal (`Connection[Disconnected] { socket: ... }`). `self.pos`
    /// must point at the `{`; the `[...]` has already been consumed by the
    /// caller. B-2026-08-24-3.
    fn parse_struct_literal_body_generic(
        &mut self,
        path: Vec<String>,
        generic_args: Option<Vec<GenericArg>>,
        start: &Span,
    ) -> Option<Expr> {
        let in_head = self.no_struct_literal;
        let lit = self
            .with_struct_literals(|p| p.parse_struct_literal_fields(path, generic_args, start))?;
        // design.md § 6: in the head of an `if`, `while`, `if let`, `while
        // let` or `for`, a `{` after a name starts the body, so a struct
        // literal there must be parenthesized (B-2026-11-05-23). The literal
        // is still read, so the error comes with its fix.
        if in_head {
            self.error_at(
                "a struct literal in a condition must be parenthesized: in the head of \
                 `if`, `while` or `for`, a `{` after a name starts the body",
                lit.span,
            );
            let end = lit.span.offset + lit.span.length;
            self.fix_diffs.insert(
                crate::resolver::SpanKey::from_span(&lit.span),
                vec![
                    crate::resolver::TextEdit {
                        offset: lit.span.offset,
                        length: 0,
                        replacement: "(".to_string(),
                    },
                    crate::resolver::TextEdit {
                        offset: end,
                        length: 0,
                        replacement: ")".to_string(),
                    },
                ],
            );
        }
        Some(lit)
    }

    fn parse_struct_literal_fields(
        &mut self,
        path: Vec<String>,
        generic_args: Option<Vec<GenericArg>>,
        start: &Span,
    ) -> Option<Expr> {
        self.expect(&Token::LeftBrace)?;
        let mut fields = Vec::new();
        let mut spread = None;
        while !self.check(&Token::RightBrace) && !self.is_at_end() {
            // Check for struct update: ..expr
            if self.eat(&Token::DotDot) {
                spread = Some(Box::new(self.parse_expression()?));
                // Spread must be last
                self.eat(&Token::Comma); // optional trailing comma
                break;
            }
            let fs = self.current_span();
            self.recover_marker_as_field_name();
            let name = self.expect_identifier()?;
            if self.eat(&Token::Colon) {
                // Explicit field: name: value
                let value = self.parse_expression()?;
                let end = self.current_span().offset;
                self.note_rust_heap_literal_collect(&path, &name, &value, end);
                fields.push(FieldInit {
                    name,
                    value,
                    shorthand: false,
                    span: self.span_from(&fs),
                });
            } else {
                // Shorthand field: `Point { x }` — name is also the value
                let span = self.span_from(&fs);
                fields.push(FieldInit {
                    value: Expr {
                        id: crate::ids::NodeId::DUMMY,
                        kind: ExprKind::Identifier(name.clone()),
                        span,
                    },
                    name,
                    shorthand: true,
                    span,
                });
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RightBrace)?;
        Some(Expr {
            id: crate::ids::NodeId::DUMMY,
            span: self.span_from(start),
            kind: ExprKind::StructLiteral {
                path,
                fields,
                spread,
                generic_args,
            },
        })
    }

    /// Python's reverse-sort keyword and free sorted key-lambda forms.
    /// Diagnose only complete recognized forms, with a help-only suggestion:
    /// ownership, comparison semantics and the intended receiver are unknown.
    /// Drop the invalid keyword from the internal token stream to recover.
    fn note_python_sort_keyword(&mut self, free: bool) {
        let first = self.pos;
        let mut keyword = first;
        if free {
            // Find exactly one top-level separator after the first argument.
            // Nested delimiters (including tuple/list/constructor literals)
            // must balance; never treat a nested comma as the separator.
            let mut closes = Vec::new();
            loop {
                match self.tok_at(keyword) {
                    Some(Token::LeftParen) => closes.push(Token::RightParen),
                    Some(Token::LeftBracket) => closes.push(Token::RightBracket),
                    Some(Token::LeftBrace) => closes.push(Token::RightBrace),
                    Some(t @ (Token::RightParen | Token::RightBracket | Token::RightBrace)) => {
                        if closes.pop().as_ref() != Some(t) {
                            return;
                        }
                    }
                    Some(Token::Comma) if closes.is_empty() => break,
                    Some(Token::EOF | Token::Semicolon) | None => return,
                    _ => {}
                }
                keyword += 1;
            }
            if keyword == first {
                return;
            }
            keyword += 1;
        }
        if free
            && matches!(self.tok_at(keyword), Some(Token::Identifier { name, raw: false }) if name == "key")
            && matches!(self.tok_at(keyword + 1), Some(Token::Equal))
            && matches!(self.tok_at(keyword + 2), Some(Token::Identifier { name, raw: false }) if name == "lambda")
            && matches!(
                self.tok_at(keyword + 3),
                Some(Token::Identifier { raw: false, .. })
            )
            && matches!(self.tok_at(keyword + 4), Some(Token::Colon))
        {
            // The one-parameter lambda must have a nonempty, balanced final
            // argument. Don't consume a later argument, an incomplete call,
            // or a mismatched delimiter while recovering.
            let body = keyword + 5;
            let mut end = body;
            let mut closes = Vec::new();
            loop {
                match self.tok_at(end) {
                    Some(Token::LeftParen) => closes.push(Token::RightParen),
                    Some(Token::LeftBracket) => closes.push(Token::RightBracket),
                    Some(Token::LeftBrace) => closes.push(Token::RightBrace),
                    Some(Token::RightParen) if closes.is_empty() => break,
                    Some(t @ (Token::RightParen | Token::RightBracket | Token::RightBrace)) => {
                        if closes.pop().as_ref() != Some(t) {
                            return;
                        }
                    }
                    Some(Token::Comma) if closes.is_empty() => return,
                    Some(Token::EOF | Token::Semicolon) | None => return,
                    _ => {}
                }
                end += 1;
            }
            if end == body {
                return;
            }
            let at = self.span_at(keyword);
            self.habit(
                "Python's `sorted(v, key=lambda x: ...)` is not Kāra; use `v.sorted_by(|a, b| key(a).cmp(key(b)))` with a pure key function, or precompute keys if evaluation order matters",
                at,
                Vec::new(),
            );
            self.tokens.drain(keyword - 1..end);
            return;
        }
        if !matches!(self.tok_at(keyword), Some(Token::Identifier { name, raw: false }) if name == "reverse")
            || !matches!(self.tok_at(keyword + 1), Some(Token::Equal))
            || !matches!(self.tok_at(keyword + 3), Some(Token::RightParen))
        {
            return;
        }
        let reverse = match self.tok_at(keyword + 2) {
            Some(Token::True) => true,
            Some(Token::False) => false,
            Some(Token::Identifier { name, raw: false }) if name == "True" => true,
            Some(Token::Identifier { name, raw: false }) if name == "False" => false,
            _ => return,
        };
        let at = self.span_at(keyword);
        let message = if free {
            if reverse {
                "Python's `sorted(v, reverse=True)` is not Kāra; use `v.sorted_by(|a, b| b.cmp(a))` for an owned descending copy"
            } else {
                "Python's `sorted(v, reverse=False)` is not Kāra; use `v.sorted()` for an owned ascending copy"
            }
        } else if reverse {
            "Python's `sort(reverse=True)` is not Kāra; use `v.sort_desc()` to sort in place descending"
        } else {
            "Python's `sort(reverse=False)` is not Kāra; use `v.sort()` to sort in place ascending"
        };
        self.habit(message, at, Vec::new());
        let start = if free { keyword - 1 } else { keyword };
        self.tokens.drain(start..keyword + 3);
    }

    /// Parse a `(...)` call-argument list. Struct literals in argument position
    /// are always unrestricted — a `Name { … }` arg is a struct literal even
    /// when the call sits in a condition (`while items.contains(P { x }) { … }`).
    fn parse_arg_list(&mut self) -> Option<Vec<CallArg>> {
        self.with_struct_literals(|p| p.parse_arg_list_inner(false))
    }

    /// The argument list of a call whose callee is named in Type case
    /// (design.md § Naming): an enum variant or tuple-struct constructor,
    /// `Some(..)`, `Ok(..)`, `Shape.Circle(..)`. A constructor has no
    /// parameter modes, so `ref place` / `mut ref place` in it is the
    /// borrow expression that builds a view, `Some(ref self.items[0])`
    /// (design.md § `ref place` borrows a place), not the call-site mode
    /// marker that the plain list rejects (B-2026-11-03-19).
    fn parse_ctor_arg_list(&mut self) -> Option<Vec<CallArg>> {
        self.with_struct_literals(|p| p.parse_arg_list_inner(true))
    }

    /// A callee name in Type case: an uppercase first letter and either a
    /// later lowercase letter or exactly one letter. `MAX` is a constant.
    fn is_ctor_name(name: &str) -> bool {
        starts_upper(name)
            && (name.chars().count() == 1 || name.chars().any(|c| c.is_ascii_lowercase()))
    }

    /// For a `(` at token `open` that starts an argument: the index of its
    /// `)` when the parentheses hold the whole argument (a `,` or the list's
    /// `)` follows) around one expression, not a tuple or `()`.
    fn whole_arg_parens(&self, open: usize) -> Option<usize> {
        if !matches!(self.tokens.get(open)?.token, Token::LeftParen) {
            return None;
        }
        let close = self.matching_paren(open)?;
        if close == open + 1
            || !matches!(
                self.tokens.get(close + 1)?.token,
                Token::Comma | Token::RightParen
            )
        {
            return None;
        }
        let mut depth = 0usize;
        for t in &self.tokens[open + 1..close] {
            match t.token {
                Token::LeftParen | Token::LeftBracket | Token::LeftBrace => depth += 1,
                Token::RightParen | Token::RightBracket | Token::RightBrace => {
                    depth = depth.saturating_sub(1)
                }
                Token::Comma if depth == 0 => return None,
                _ => {}
            }
        }
        Some(close)
    }

    fn parse_arg_list_inner(&mut self, ctor: bool) -> Option<Vec<CallArg>> {
        let mut args = Vec::new();
        while !self.check(&Token::RightParen) && !self.is_at_end() {
            let arg_start = self.current_span();
            // Lookahead: Identifier followed by Colon => labeled argument
            let label = if self.is_labeled_arg() {
                let name = self.expect_identifier()?;
                self.expect(&Token::Colon)?;
                Some(name)
            } else {
                None
            };

            // `f(&x)` / `f(&mut x)`: Rust's borrow sigils on an argument.
            // An argument borrows with no sigil and a writing one is marked
            // `mut x`, so in both cases only the `&` goes; a `mut` after it
            // is then the call-site marker below (B-2026-11-03-27).
            // `f(&&x)`, a borrow of a borrow (`MONTHS.contains(&&s[..3])`),
            // lexes as one `&&` and goes the same way (B-2026-11-11-70).
            let double = self.check(&Token::AmpAmp);
            if !ctor && (self.check(&Token::Amp) || double) {
                let amp = self.current_span();
                let is_mut = matches!(self.peek_token_ref_at(1), Token::Mut);
                let next = self
                    .tokens
                    .get(self.pos + 1)
                    .map_or(amp.offset + amp.length, |t| t.span.offset);
                let sigil = Span {
                    length: next.saturating_sub(amp.offset),
                    ..amp
                };
                self.error_at(
                    if double {
                        "`&&` on an argument is Rust syntax -- an argument is borrowed \
                         with no sigil, and Kāra has no borrow of a borrow: drop the `&&`"
                    } else if is_mut {
                        "`&mut` on an argument is Rust syntax -- an argument the callee \
                         writes is marked `mut x`: drop the `&`"
                    } else {
                        "`&` on an argument is Rust syntax -- an argument is borrowed \
                         with no sigil (the parameter's mode is on the callee's \
                         signature): drop the `&`"
                    },
                    sigil,
                );
                // `f(&(a - 1))`: with the `&` gone the parentheses only
                // group the whole argument, so they go too (kata 1124). A
                // tuple, `f(&(a, b))`, keeps them.
                let close = (!is_mut && !double)
                    .then(|| self.whole_arg_parens(self.pos + 1))
                    .flatten();
                let mut edits = vec![crate::resolver::TextEdit {
                    offset: sigil.offset,
                    length: sigil.length,
                    replacement: String::new(),
                }];
                if let Some(close) = close {
                    for k in [self.pos + 1, close] {
                        let paren = self.tokens[k].span;
                        edits.push(crate::resolver::TextEdit {
                            offset: paren.offset,
                            length: paren.length,
                            replacement: String::new(),
                        });
                    }
                }
                self.fix_diffs
                    .insert(crate::resolver::SpanKey::from_span(&sigil), edits);
                self.advance();
            }

            // Reject `ref <expr>` at call sites (design.md Part 1½ Rule 4).
            // The keyword `ref` is never legal in argument position; the
            // parameter's mode is declared on the callee's signature.
            if !ctor && self.check(&Token::Ref) {
                let ref_span = self.current_span();
                self.error(
                    "`ref` is not written at call sites. \
                     The parameter's mode is declared on the callee's signature. \
                     Remove the `ref` keyword.",
                );
                // B-2026-08-05-12 — attach the machine-applicable edit. The
                // prose already prescribes an unambiguous single-token
                // deletion, so leaving `replacement` empty made `karac fix`
                // skip the one diagnostic whose fix is least ambiguous, in the
                // same run where it applied `&&` -> `and` automatically.
                self.record_call_site_mode_deletion(self.pos, &ref_span);
                self.advance(); // consume `ref` and parse the rest of the arg
            }

            // Optional call-site `mut` marker. Disambiguate from `mut ref`
            // (also rejected) and from `mut <ident> = ...` (never valid in
            // argument position, but parse_expression will handle it).
            // B-2026-08-10-2 — remember WHERE the `mut` was, not just that it
            // was there. The typechecker's two call-site marker diagnostics
            // both prescribe deleting this token and had no way to name it:
            // `CallArg::span` starts at the label for `f(name: mut x)`, so it
            // cannot stand in.
            // In a constructor's list `mut ref place` is the borrow
            // expression; leave both tokens for `parse_expression`.
            let ctor_mut_ref =
                ctor && self.check(&Token::Mut) && matches!(self.peek_token_ref_at(1), Token::Ref);
            let mut_marker_span = if self.check(&Token::Mut) && !ctor_mut_ref {
                Some(self.current_span())
            } else {
                None
            };
            let mut_marker = if self.check(&Token::Mut) && !ctor_mut_ref {
                // Look ahead: if the next token is `ref`, the user wrote
                // `mut ref <expr>` — reject with a suggesting diagnostic.
                if self.pos + 1 < self.tokens.len()
                    && matches!(self.tokens[self.pos + 1].token, Token::Ref)
                {
                    let mut_span = self.current_span();
                    self.error(
                        "`mut ref` is not written at call sites. \
                         Use `mut <expr>` instead — the `ref` is implied by \
                         the callee's signature.",
                    );
                    // B-2026-08-05-12, sibling case the row asked to check:
                    // it had the same gap. Here `mut` STAYS and only `ref`
                    // goes, so the edit targets the `ref` token at `pos + 1`
                    // while the diagnostic is anchored at `mut`.
                    self.record_call_site_mode_deletion(self.pos + 1, &mut_span);
                    self.advance(); // consume `mut`
                    self.advance(); // consume `ref`
                    true
                } else {
                    self.advance(); // consume `mut`
                    true
                }
            } else {
                false
            };

            let value_start = self.current_span();
            let value = self.parse_expression()?;
            // Nothing binds around an argument, so a fix that deletes `as
            // T` from `pow((i + 1) as i64, e)` takes the parentheses too.
            self.note_whole_value_cast(&value_start, &value);
            args.push(CallArg {
                label,
                mut_marker,
                mut_marker_span,
                value,
                span: self.span_from(&arg_start),
            });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Some(args)
    }

    /// Check if the current position looks like a labeled argument: `identifier:`
    fn is_labeled_arg(&self) -> bool {
        if self.pos + 1 >= self.tokens.len() {
            return false;
        }
        matches!(&self.tokens[self.pos].token, Token::Identifier { .. })
            && matches!(&self.tokens[self.pos + 1].token, Token::Colon)
    }

    // ── Label Helpers ─────────────────────────────────────────────

    /// The construct after a label and its `:` — `while`, `for`, `loop`, or
    /// a block. The cursor sits just past the `:`; the caller has checked the
    /// next token with [`Self::is_loop_label`].
    fn parse_labeled_after_colon(&mut self, name: String, start: Span) -> Option<Expr> {
        match self.peek_token_ref() {
            Token::While => self.parse_while_expr_with_label(Some(name)),
            Token::For => self.parse_for_expr_with_label(Some(name)),
            Token::Loop => {
                self.advance();
                self.loop_labels.push((name.clone(), LabelKind::Loop));
                let body = self.parse_block()?;
                self.loop_labels.pop();
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::Loop {
                        label: Some(name),
                        body,
                        attributes: Vec::new(),
                    },
                })
            }
            Token::LeftBrace => {
                // Labeled block: `label: { ... }`. Use the label
                // identifier's span (`start`) for diagnostic span fidelity
                // (LB hard-stop default fallback: label_span on
                // LabeledBlock only; loop-side parity is v1.x polish).
                let label_span = start;
                self.loop_labels.push((name.clone(), LabelKind::Block));
                let body = self.parse_block()?;
                self.loop_labels.pop();
                Some(Expr {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: ExprKind::LabeledBlock {
                        label: name,
                        label_span,
                        body,
                    },
                })
            }
            _ => unreachable!(),
        }
    }

    /// `outer: loop` / `break outer` / `continue outer` — the label spelled
    /// without its `'`. Reported once per site with an edit that inserts the
    /// quote, so `karac fix` migrates old source mechanically.
    fn error_bare_label(&mut self, name: &str, at: &Span) {
        self.error_at(
            &format!("labels are written with a leading `'`: `'{name}`"),
            *at,
        );
        self.fix_edits.insert(
            crate::resolver::SpanKey::from_span(at),
            crate::resolver::TextEdit {
                offset: at.offset,
                length: 0,
                replacement: "'".to_string(),
            },
        );
    }

    /// Check if current position is `ident:` followed by a loop keyword
    /// (labeled loop) or `{` (labeled block — design.md § Loops > "Labeled
    /// blocks", syntax.md §5.3). Both forms share the `IDENT ":"` prefix
    /// and route through `parse_identifier_expr` to the appropriate sub-parser.
    fn is_loop_label(&self) -> bool {
        if self.pos + 1 >= self.tokens.len() {
            return false;
        }
        // Current token must be `:`, next must be while/for/loop or `{`.
        matches!(&self.tokens[self.pos].token, Token::Colon)
            && matches!(
                &self.tokens[self.pos + 1].token,
                Token::While | Token::For | Token::Loop | Token::LeftBrace
            )
    }

    /// Parse break arguments: `break ['label] [expr]`. A bare identifier is
    /// always a value — the label carries its `'`.
    fn parse_break_args(&mut self) -> (Option<String>, Option<Box<Expr>>) {
        if self.at_break_end() {
            return (None, None);
        }
        let label = match self.peek_token_ref() {
            Token::Label(name) => Some(name.clone()),
            // `break outer` naming an enclosing label: the pre-sigil spelling.
            // Read it as the label it meant, but say how it is written now.
            Token::Identifier { name, .. }
                if self.bare_label_names.contains(name)
                    && self.loop_labels.iter().any(|(n, _)| n == name) =>
            {
                let name = name.clone();
                let span = self.current_span();
                self.error_bare_label(&name, &span);
                Some(name)
            }
            _ => None,
        };
        if label.is_some() {
            self.advance();
            if self.at_break_end() {
                return (label, None);
            }
        }
        let value = self.parse_expression().map(Box::new);
        (label, value)
    }

    fn at_break_end(&self) -> bool {
        self.check(&Token::Semicolon) || self.check(&Token::RightBrace) || self.check(&Token::Comma)
    }

    /// Parse continue label: `continue [label]`. Returns the label name and
    /// the span of its identifier token (for B-2026-07-07-3's machine-
    /// applicable rename on a misspelled label).
    fn parse_continue_label(&mut self) -> (Option<String>, Option<Span>) {
        if self.check(&Token::Semicolon) || self.check(&Token::RightBrace) {
            return (None, None);
        }
        match self.peek_token_ref() {
            Token::Label(name) => {
                let name = name.clone();
                // The span names the label without its `'`, so a rename fix
                // replaces the name and keeps the sigil.
                let mut span = self.current_span();
                span.offset += 1;
                span.column += 1;
                span.length = span.length.saturating_sub(1);
                self.advance();
                (Some(name), Some(span))
            }
            // `continue outer` — continue takes no value, so a bare name here
            // can only be a label written without its `'`.
            Token::Identifier { name, .. } => {
                let name = name.clone();
                let span = self.current_span();
                self.error_bare_label(&name, &span);
                self.advance();
                (Some(name), Some(span))
            }
            _ => (None, None),
        }
    }

    /// A `match` arm whose body is an assignment written without braces —
    /// `Some(q) => total = total + q,` or `=> n += 1,`. Legal (design review
    /// 2026-10-07 § 5): the body is the block holding that one assignment, as
    /// if the author had written `=> { total = total + q; }`.
    ///
    /// Assignment is a statement, so `parse_expression` stops at the target
    /// and the caller hands it here. Returns the block when an assignment was
    /// consumed, and the untouched body otherwise (the common case), so the
    /// caller can use the result unconditionally.
    fn recover_assignment_arm_body(&mut self, expr: Expr) -> Expr {
        let target_span = expr.span;
        let compound = if self.eat(&Token::Equal) {
            None
        } else {
            match self.try_compound_op() {
                Some(op) => Some(op),
                None => return expr,
            }
        };

        let Some(value) = self.parse_expression() else {
            return Expr {
                id: crate::ids::NodeId::DUMMY,
                span: target_span,
                kind: ExprKind::Error,
            };
        };
        // A `;` before the arm's `,` is tolerated (`=> total = total + q;,`).
        self.eat(&Token::Semicolon);

        let span = self.span_from(&target_span);
        let kind = match compound {
            None => StmtKind::Assign {
                target: expr,
                value,
            },
            Some(op) => StmtKind::CompoundAssign {
                target: expr,
                op,
                value,
            },
        };
        Expr {
            id: crate::ids::NodeId::DUMMY,
            span,
            kind: ExprKind::Block(Block {
                stmts: vec![Stmt {
                    id: crate::ids::NodeId::DUMMY,
                    span,
                    kind,
                }],
                final_expr: None,
                span,
            }),
        }
    }

    // ── Compound Assignment Helper ────────────────────────────────

    pub(crate) fn try_compound_op(&mut self) -> Option<CompoundOp> {
        let op = match self.peek_token_ref() {
            Token::PlusEqual => CompoundOp::Add,
            Token::MinusEqual => CompoundOp::Sub,
            Token::StarEqual => CompoundOp::Mul,
            Token::SlashEqual => CompoundOp::Div,
            Token::PercentEqual => CompoundOp::Mod,
            Token::AmpEqual => CompoundOp::BitAnd,
            Token::PipeEqual => CompoundOp::BitOr,
            Token::CaretEqual => CompoundOp::BitXor,
            Token::LessLessEqual => CompoundOp::Shl,
            Token::GreaterGreaterEqual => CompoundOp::Shr,
            _ => return None,
        };
        self.advance();
        Some(op)
    }
}

/// Whether `name` is a primitive type, which can root an associated constant
/// (`i64.MAX`) but never a module path, and is never a binding's name.
pub(crate) fn is_primitive_type_name(name: &str) -> bool {
    matches!(
        name,
        "i8" | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "f16"
            | "bf16"
            | "f32"
            | "f64"
            | "bool"
            | "char"
    )
}

/// Whether a `select` arm's pattern is irrefutable over its operation's
/// result: a name, `_`, `name @ _`, or `()` for `after`. Every other form
/// tests a variant of the `Option` or `Result` a `recv` or `send` gives.
fn binds_whole(p: &Pattern) -> bool {
    match &p.kind {
        PatternKind::Wildcard | PatternKind::Binding(_) => true,
        PatternKind::AtBinding { pattern, .. } => binds_whole(pattern),
        PatternKind::Tuple(ps) => ps.is_empty(),
        _ => false,
    }
}

/// Whether `op` is an operation a `select` arm can wait on: a `recv()` or
/// a one-argument `send(..)` on a channel, or `after(duration)`.
fn is_select_op(op: &Expr) -> bool {
    match &op.kind {
        ExprKind::MethodCall { method, args, .. } => {
            (method == "recv" && args.is_empty()) || (method == "send" && args.len() == 1)
        }
        ExprKind::Call { callee, args } => {
            matches!(&callee.kind, ExprKind::Identifier(n) if n == "after") && args.len() == 1
        }
        _ => false,
    }
}

/// The collection a mid-chain `collect::<T>()` builds, spelled as an
/// expression names it (`Vec[Str]` for Rust's `Vec<&str>`, `Set[i64]` for
/// `HashSet<i64>`), or `None` when it is not a collection whose
/// `from_iter` the fix can name: `T` is the turbofish's type with its
/// brackets already square (B-2026-11-10-42).
fn collect_target_type(ty: &str) -> Option<String> {
    let t = ty
        .replace("&str", "Str")
        .replace("BTreeMap[", "SortedMap[")
        .replace("BTreeSet[", "SortedSet[")
        .replace("HashMap[", "Map[")
        .replace("HashSet[", "Set[");
    if t.contains(['&', '\'', '<', '>']) {
        return None;
    }
    let outer = t.split('[').next()?.trim();
    matches!(
        outer,
        "Vec" | "String" | "Set" | "Map" | "SortedSet" | "SortedMap" | "VecDeque"
    )
    .then_some(t)
}

/// The byte offset of the first `;` in `text` outside brackets and string
/// or char literals: the one between a `[v; n]` literal's operands.
/// `k1: v1, k2: v2` (a map literal's text between its brackets) as
/// `(k1, v1), (k2, v2)`, cut at the top-level `,` and `:`; `None` when an
/// entry does not split in two.
fn map_entries_as_pairs(text: &str) -> Option<String> {
    let mut pairs = Vec::new();
    for entry in split_top_level(text, ',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let parts = split_top_level(entry, ':');
        let [k, v] = parts.as_slice() else {
            return None;
        };
        pairs.push(format!("({}, {})", k.trim(), v.trim()));
    }
    Some(pairs.join(", "))
}

/// `text` cut at each `sep` outside brackets and quotes.
fn split_top_level(text: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut from) = (0i64, 0);
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            c if c == sep && depth == 0 => {
                parts.push(&text[from..i]);
                from = i + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&text[from..]);
    parts
}

fn top_level_semicolon(text: &str) -> Option<usize> {
    let mut depth = 0i64;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ';' if depth == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

/// The literal a number token's fix writes, when the fix is one integer or
/// float literal and nothing more.
fn fixed_number(fixed: &str) -> Option<ExprKind> {
    let mut lexer = crate::lexer::Lexer::new(fixed);
    let kind = match lexer.next_token().token {
        Token::Integer(n, sfx) => ExprKind::Integer(n, sfx),
        Token::Float(n, sfx) => ExprKind::Float(n, sfx),
        _ => return None,
    };
    (lexer.next_token().token == Token::EOF).then_some(kind)
}

/// A Rust `BinaryHeap<..>` type: where its name starts, and whether its items
/// are `Reverse` (B-2026-11-15-86).
pub(super) fn rust_heap_type(ty: &crate::ast::TypeExpr) -> Option<(usize, bool)> {
    let crate::ast::TypeKind::Path(path) = &ty.kind else {
        return None;
    };
    if path.segments.len() != 1 || path.segments[0] != "BinaryHeap" {
        return None;
    }
    let reversed = path.generic_args.as_ref().is_some_and(|args| {
        matches!(args.first(), Some(crate::ast::GenericArg::Type(t))
            if matches!(&t.kind, crate::ast::TypeKind::Path(p)
                if p.segments.last().is_some_and(|s| s == "Reverse")))
    });
    Some((path.span.offset, reversed))
}
