//! Block / statement parsing.
//!
//! Houses `parse_block` (the brace-delimited block grammar with the
//! statement / final-expression bifurcation), `parse_statement`
//! (the per-stmt dispatch — `let` / `defer` / `errdefer` / expression
//! / return / break / continue / compound-assign / regular assignment),
//! `parse_let_statement` (the `let [mut] pat (: type)? = value;` head),
//! plus the two special-form expressions parsed at statement-prefix
//! position (`providers { … }` and `offset_of!(…)`).
//!
//! Also houses the small statement-classification helpers
//! `is_statement_start`, `is_block_expr`, and `is_block_like_prefix`
//! (the last is a static helper called from exprs.rs).
//!
//! Lives in a sibling `impl super::Parser` block.

use crate::ast::*;
use crate::token::{Span, Token};

use super::ParseError;

impl super::Parser {
    // ── Blocks ───────────────────────────────────────────────────

    pub(crate) fn parse_block(&mut self) -> Option<Block> {
        let start = self.current_span();
        self.expect(&Token::LeftBrace)?;

        let mut stmts = Vec::new();
        let mut final_expr = None;

        let mut closed = true;
        while !self.check(&Token::RightBrace) && !self.is_at_end() {
            // A missing `}`: an item keyword at the start of a line, after
            // which the file reads on as items (`unclosed_before_item`).
            // The innermost open block reports it; every block open there
            // closes at it without a `}` of its own.
            if self.unclosed_item_at == Some(self.pos) {
                closed = false;
                break;
            }
            if self.unclosed_before_item() {
                let item = self.current_span();
                self.error_at(
                    &format!(
                        "expected `}}` before this item: the block opened at {}:{} is not \
                         closed, and this {} at the start of a line begins a new item",
                        start.line,
                        start.column,
                        self.peek_token_ref().describe()
                    ),
                    item,
                );
                self.unclosed_item_at = Some(self.pos);
                closed = false;
                break;
            }
            if matches!(self.peek_token_ref(), Token::ModuleDocComment(_)) {
                self.misplaced_module_doc();
                continue;
            }
            // An `else` with no `if` before it: one error, and what follows
            // (`{ … }` or `if …`) parses as the statement it reads as.
            if self.check(&Token::Else) {
                let at = self.current_span();
                self.error_at(
                    "`else` without an `if`: an `else` follows the `}` of an `if` \
                     block directly, with no `;` or statement between them",
                    at,
                );
                self.advance();
                continue;
            }
            // `test "name" { … }` is a top-level item only. Catching it
            // here — before falling into the statement / expression
            // dispatch — replaces the generic two-tokens-without-operator
            // parse error with a focused `E_TEST_BLOCK_NOT_TOP_LEVEL`,
            // and lets us skip the misplaced case's body cleanly so
            // surrounding statements still parse. See design.md §
            // Testing and `Item::TestCase`.
            if self.is_test_block_head() {
                self.reject_test_block_in_body();
                continue;
            }
            // `///` in a body documents nothing: no item is declared here.
            // design.md §3 discards it with a warning; it used to be the
            // parse error "Expected expression, found a doc comment".
            if matches!(self.peek_token_ref(), Token::DocComment(_)) {
                self.collect_leading_doc_comments();
                self.discard_pending_doc(super::DOC_STMT);
                continue;
            }
            // Try to parse a statement or final expression
            self.mend_statement_habits();
            let before = self.pos;
            if self.is_statement_start() {
                match self.parse_statement() {
                    Some(stmt) => stmts.push(stmt),
                    None => {
                        self.recover_stmt(before);
                    }
                }
            } else {
                // Try to parse an expression
                match self.parse_expression_stmt() {
                    Some(expr) => {
                        let semi = self.current_span();
                        if self.eat(&Token::Semicolon) {
                            // Expression statement
                            self.expr_stmt_semis
                                .insert(crate::resolver::SpanKey::from_span(&expr.span), semi);
                            stmts.push(Stmt {
                                id: crate::ids::NodeId::DUMMY,
                                span: expr.span,
                                kind: StmtKind::Expr(expr),
                            });
                        } else if self.check(&Token::RightBrace) {
                            // Last item in block without semicolon
                            if self.is_block_expr(&expr) {
                                // Block-like expressions (while, for, loop, etc.)
                                // are statements that don't need semicolons
                                stmts.push(Stmt {
                                    id: crate::ids::NodeId::DUMMY,
                                    span: expr.span,
                                    kind: StmtKind::Expr(expr),
                                });
                            } else {
                                // Value-producing expression (implicit return)
                                final_expr = Some(Box::new(expr));
                            }
                        } else if self.check(&Token::Comma) {
                            // Parallel / destructuring assignment:
                            // `t1, t2, ... = v1, v2, ...;`
                            stmts.push(self.finish_multi_assign(expr)?);
                        } else if self.eat(&Token::Equal) {
                            // Assignment: expr = value
                            let value_start = self.current_span();
                            let value = self.parse_expression()?;
                            self.note_whole_value_cast(&value_start, &value);
                            self.expect(&Token::Semicolon)?;
                            let span = expr.span;
                            stmts.push(Stmt {
                                id: crate::ids::NodeId::DUMMY,
                                span,
                                kind: StmtKind::Assign {
                                    target: expr,
                                    value,
                                },
                            });
                        } else if let Some(cop) = self.try_compound_op() {
                            // Compound assignment: expr += value
                            let value_start = self.current_span();
                            let value = self.parse_expression()?;
                            self.note_whole_value_cast(&value_start, &value);
                            self.expect(&Token::Semicolon)?;
                            let span = expr.span;
                            stmts.push(Stmt {
                                id: crate::ids::NodeId::DUMMY,
                                span,
                                kind: StmtKind::CompoundAssign {
                                    target: expr,
                                    op: cop,
                                    value,
                                },
                            });
                        } else if self.is_block_expr(&expr) {
                            // Block-like expressions (if, while, for, loop, match, unsafe)
                            // don't need semicolons when used as statements
                            stmts.push(Stmt {
                                id: crate::ids::NodeId::DUMMY,
                                span: expr.span,
                                kind: StmtKind::Expr(expr),
                            });
                        } else {
                            // Expression without semicolon and not at end
                            self.require_stmt_semicolon(&expr);
                            stmts.push(Stmt {
                                id: crate::ids::NodeId::DUMMY,
                                span: expr.span,
                                kind: StmtKind::Expr(expr),
                            });
                        }
                    }
                    None => {
                        self.recover_stmt(before);
                    }
                }
            }
        }

        if closed {
            self.expect(&Token::RightBrace)?;
        }

        Some(Block {
            stmts,
            final_expr,
            span: self.span_from(&start),
        })
    }

    /// Whether the token at the cursor is an item keyword that begins its
    /// line (column 1) inside a body, with the rest of the file reading as
    /// items after it: the body above is missing its `}`. A `fn` is that
    /// only when the item it starts is followed by the end of the file or by
    /// another line-starting token other than `}`; one followed by the body's
    /// own `}` is a nested `fn`, which [`Self::hoist_nested_fn`] reports.
    fn unclosed_before_item(&self) -> bool {
        let here = self.current_span();
        if here.column != 1 {
            return false;
        }
        match self.peek_token_ref() {
            Token::Struct | Token::Enum | Token::Impl | Token::Trait | Token::Pub => true,
            Token::Fn => {
                let mut i = self.pos;
                while i < self.tokens.len()
                    && !matches!(self.tokens[i].token, Token::LeftBrace | Token::EOF)
                {
                    i += 1;
                }
                let mut depth = 0usize;
                while i < self.tokens.len() {
                    match self.tokens[i].token {
                        Token::LeftBrace => depth += 1,
                        Token::RightBrace => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        Token::EOF => return true,
                        _ => {}
                    }
                    i += 1;
                }
                match self.tokens.get(i + 1) {
                    None => true,
                    Some(t) => {
                        matches!(t.token, Token::EOF)
                            || (t.span.column == 1 && !matches!(t.token, Token::RightBrace))
                    }
                }
            }
            _ => false,
        }
    }

    /// One top-level SCRIPT statement (script mode, design.md § Script mode):
    /// mirrors `parse_block`'s statement dispatch — `let`/`defer`/... via
    /// `parse_statement`, otherwise an expression statement with the same
    /// semicolon / assignment / compound-assignment / block-like handling —
    /// but terminated by EOF/next-item instead of `}` and with no
    /// final-expression semantics (the synthesized `fn main()` is unit; a
    /// trailing value expression is just a statement).
    pub(crate) fn parse_top_level_script_stmt(&mut self) -> Option<Stmt> {
        if self.is_statement_start() {
            return self.parse_statement();
        }
        let expr = self.parse_expression_stmt()?;
        if self.eat(&Token::Semicolon) {
            return Some(Stmt {
                id: crate::ids::NodeId::DUMMY,
                span: expr.span,
                kind: StmtKind::Expr(expr),
            });
        }
        if self.check(&Token::Comma) {
            return self.finish_multi_assign(expr);
        }
        if self.eat(&Token::Equal) {
            let value_start = self.current_span();
            let value = self.parse_expression()?;
            self.note_whole_value_cast(&value_start, &value);
            self.expect(&Token::Semicolon)?;
            let span = expr.span;
            return Some(Stmt {
                id: crate::ids::NodeId::DUMMY,
                span,
                kind: StmtKind::Assign {
                    target: expr,
                    value,
                },
            });
        }
        if let Some(cop) = self.try_compound_op() {
            let value_start = self.current_span();
            let value = self.parse_expression()?;
            self.note_whole_value_cast(&value_start, &value);
            self.expect(&Token::Semicolon)?;
            let span = expr.span;
            return Some(Stmt {
                id: crate::ids::NodeId::DUMMY,
                span,
                kind: StmtKind::CompoundAssign {
                    target: expr,
                    op: cop,
                    value,
                },
            });
        }
        // Block-like expression (`if`/`while`/`match`/...) or an expression
        // missing its `;` (diagnosed) — both are statements here.
        self.require_stmt_semicolon(&expr);
        Some(Stmt {
            id: crate::ids::NodeId::DUMMY,
            span: expr.span,
            kind: StmtKind::Expr(expr),
        })
    }

    /// Parse a `providers { R => e, ... } in { body }` expression.
    /// Caller positions at the `providers` keyword. Resource keys are
    /// bare identifiers (Type-class; the case-class check is a later
    /// pass). Trailing comma is accepted. Empty binding lists are
    /// rejected — an empty `providers { } in { body }` is semantically
    /// equivalent to just `body` and almost certainly a typo.
    /// Parse `providers { R => e, ... } in { body }` — the keyword
    /// `providers` is contextual and has already been consumed by the
    /// caller (`parse_identifier_expr`'s "providers"-name dispatch).
    /// `start` is the span of the consumed keyword for fidelity in the
    /// resulting Expr.
    pub(crate) fn parse_providers_block(&mut self, start: Span) -> Option<Expr> {
        self.expect(&Token::LeftBrace)?;

        let mut bindings: Vec<crate::ast::ProviderBinding> = Vec::new();
        while !self.check(&Token::RightBrace) && !self.is_at_end() {
            let resource_span = self.current_span();
            let resource = self.expect_identifier()?;
            self.expect(&Token::FatArrow)?;
            let value = self.parse_expression()?;
            bindings.push(crate::ast::ProviderBinding {
                resource,
                resource_span,
                value,
            });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RightBrace)?;

        if bindings.is_empty() {
            self.error("`providers { ... } in { ... }` requires at least one binding");
            return None;
        }

        self.expect(&Token::In)?;
        let body = self.parse_block()?;

        Some(Expr {
            id: crate::ids::NodeId::DUMMY,
            span: self.span_from(&start),
            kind: ExprKind::Providers { bindings, body },
        })
    }

    /// Parse the contextual special form `offset_of[T](field.path)`.
    /// `T` is a regular `TypeExpr` (so `offset_of[Vec[i64]](len)` works
    /// transparently); the paren contents are an identifier-only path
    /// `IDENT (. IDENT)*`. Any non-identifier expression form in the
    /// path position emits a focused diagnostic and returns `None`.
    /// See design.md § Field Offsets for the spec; the typechecker
    /// validates the path against `T`'s field set.
    pub(crate) fn parse_offset_of_special_form(&mut self, start: Span) -> Option<Expr> {
        self.expect(&Token::LeftBracket)?;
        let ty = self.parse_type()?;
        self.expect(&Token::RightBracket)?;
        self.expect(&Token::LeftParen)?;

        let mut field_path: Vec<String> = Vec::new();
        match self.peek_token_ref() {
            Token::Identifier { .. } => {
                field_path.push(self.expect_identifier()?);
            }
            _ => {
                self.error(
                    "error[E_OFFSET_OF_INVALID_PATH]: offset_of accepts a field-name path \
                     (e.g. `offset_of[T](field)` or `offset_of[T](inner.y)`); expression \
                     forms (literals, calls, indexing, dereferences) are not legal here",
                );
                return None;
            }
        }
        loop {
            match self.peek_token_ref() {
                Token::Dot => {
                    self.advance();
                    match self.peek_token_ref() {
                        Token::Identifier { .. } => {
                            field_path.push(self.expect_identifier()?);
                        }
                        _ => {
                            self.error(
                                "error[E_OFFSET_OF_INVALID_PATH]: each segment of the offset_of \
                                 field path must be a bare identifier; indexing, method calls, \
                                 and dereferences are not legal here",
                            );
                            return None;
                        }
                    }
                }
                Token::RightParen => break,
                // `field[0]` (indexing), `field()` (call), `*field` (deref),
                // and any other expression-form continuation are rejected
                // with a focused diagnostic. The generic "Expected
                // RightParen" message would point at the wrong intent.
                _ => {
                    self.error(
                        "error[E_OFFSET_OF_INVALID_PATH]: offset_of accepts a field-name path \
                         (e.g. `offset_of[T](field)` or `offset_of[T](inner.y)`); indexing, \
                         method calls, dereferences, and other expression forms are not legal \
                         here",
                    );
                    return None;
                }
            }
        }
        self.expect(&Token::RightParen)?;

        Some(Expr {
            id: crate::ids::NodeId::DUMMY,
            span: self.span_from(&start),
            kind: ExprKind::OffsetOf { ty, field_path },
        })
    }

    fn is_statement_start(&self) -> bool {
        if matches!(self.peek_token_ref(), Token::Pound) {
            // An attribute block introduces a STATEMENT unless what follows it
            // is a loop, which keeps its existing expression-position path
            // (`#[par_order_free]`, and a trailing `for` needs no `;` — routing
            // it through the statement parser would demand one). Scanning past
            // the block is the only way to tell, so scan.
            return !matches!(
                self.token_after_attribute_block(),
                Token::While | Token::For | Token::Loop
            );
        }
        // `pub const` / `private const` in a block: the statement parser
        // refuses the keyword and parses the constant.
        if matches!(self.peek_token_ref(), Token::Pub | Token::Private)
            && matches!(
                self.tokens.get(self.pos + 1).map(|t| &t.token),
                Some(Token::Const)
            )
        {
            return true;
        }
        matches!(
            self.peek_token(),
            Token::Let
                | Token::Defer
                | Token::ErrDefer
                | Token::Fn
                | Token::Const
                | Token::Struct
                | Token::Enum
        )
    }

    /// The first token after a run of `#[ … ]` attribute blocks at the cursor,
    /// found by counting bracket depth. Returns [`Token::EOF`] if the run is
    /// unterminated — a malformed attribute is the attribute parser's error to
    /// report, not this predicate's.
    fn token_after_attribute_block(&self) -> Token {
        let mut i = 0usize;
        loop {
            if !matches!(self.peek_token_ref_at(i), Token::Pound) {
                return self.peek_token_ref_at(i).clone();
            }
            i += 1; // past `#`
            if matches!(self.peek_token_ref_at(i), Token::Bang) {
                i += 1; // an inner attribute `#![ … ]`
            }
            if !matches!(self.peek_token_ref_at(i), Token::LeftBracket) {
                return self.peek_token_ref_at(i).clone();
            }
            let mut depth = 0usize;
            loop {
                match self.peek_token_ref_at(i) {
                    Token::LeftBracket => depth += 1,
                    Token::RightBracket => {
                        depth -= 1;
                        if depth == 0 {
                            i += 1;
                            break;
                        }
                    }
                    Token::EOF => return Token::EOF,
                    _ => {}
                }
                i += 1;
            }
        }
    }

    /// `test "..." { … }` head — module-scope item shape encountered
    /// inside a function body. Matches the same 3-token lookahead as
    /// the dispatcher in `parse_item`, so the rejection path here
    /// triggers exactly when the equivalent top-level form would
    /// produce an `Item::TestCase`.
    fn is_test_block_head(&self) -> bool {
        let Token::Identifier { name, .. } = self.peek_token() else {
            return false;
        };
        name == "test"
            && matches!(self.peek_token_ref_at(1), Token::StringLiteral(_))
            && matches!(self.peek_token_ref_at(2), Token::LeftBrace)
    }

    /// Emit `E_TEST_BLOCK_NOT_TOP_LEVEL` for a misplaced
    /// `test "name" { body }` and consume through the matching `}`
    /// so the enclosing block can keep parsing. The case body is
    /// dropped — slice 1 deliberately doesn't try to "rescue" it,
    /// since the misplacement signals either (a) a typo where the
    /// programmer meant a free-standing `assert_eq` call or (b) a
    /// case that was supposed to live at module scope; in both
    /// situations preserving the body adds noise downstream.
    fn reject_test_block_in_body(&mut self) {
        let start = self.current_span();
        // Consume `test`, the string literal, and `{`.
        self.advance();
        self.advance();
        self.advance();
        // Skip through to the matching `}` while balancing braces.
        let mut depth: usize = 1;
        while depth > 0 && !self.is_at_end() {
            match self.peek_token_ref() {
                Token::LeftBrace => {
                    depth += 1;
                    self.advance();
                }
                Token::RightBrace => {
                    depth -= 1;
                    self.advance();
                }
                _ => {
                    self.advance();
                }
            }
        }
        self.errors.push(super::ParseError {
            kind: crate::parser::ParseErrorKind::Syntax,
            message: "error[E_TEST_BLOCK_NOT_TOP_LEVEL]: `test \"name\" { body }` \
                      declares a top-level test \
                      case and may not appear inside a function body. \
                      Move the case to module scope (any `_test.kara` \
                      file) or, if you meant a runtime assertion, drop \
                      the `test \"...\"` wrapper and call the assertion \
                      directly."
                .to_string(),
            span: self.span_from(&start),
        });
    }

    /// `;` is required after every expression statement that does not end
    /// in a block (design review 2026-10-07 § 5). Called where a statement
    /// ended without one; reports it with an edit inserting the `;`.
    fn require_stmt_semicolon(&mut self, expr: &Expr) {
        if Self::is_block_like_prefix(expr)
            || matches!(
                &expr.kind,
                ExprKind::LabeledBlock { .. } | ExprKind::Try(_) | ExprKind::Comptime(_)
            )
        {
            return;
        }
        // `println!(..)`: the `!` abutting the name is Rust macro syntax, which
        // the next statement diagnoses and repairs; the `;` is not missing.
        if self.check(&Token::Bang)
            && self.current_span().offset == expr.span.offset + expr.span.length
        {
            return;
        }
        // `Self::f(..)` or another Rust path the parse could not take: the
        // `::` is the error, and a `;` before it is no fix (kata 1067).
        if self.check(&Token::ColonColon) {
            return;
        }
        // A statement that already failed to parse is not also missing its
        // `;`: the recovery stopped it early, so the next token is the error's.
        if self
            .errors
            .last()
            .is_some_and(|e| e.span.offset >= expr.span.offset)
        {
            return;
        }
        // `freeze r` anywhere but a `let` initializer (a block's tail, an
        // `if` arm): `freeze` is a contextual keyword there only, so the
        // statement reads as the name `freeze` and a missing `;`. Say what
        // the form is instead (B-2026-11-17-27).
        if matches!(&expr.kind, ExprKind::Identifier(n) if n == "freeze")
            && matches!(
                self.peek_token_ref(),
                Token::Identifier { .. } | Token::SelfValue
            )
        {
            self.error_at(
                "`freeze` is written only as a `let` initializer: `let g = freeze r;` \
                 binds the frozen handle, which lives as long as that binding. Bind it \
                 first and use `g` here",
                expr.span,
            );
            return;
        }
        // B-2026-12-25-4: Python's `n //= d` leaves `//= d` as
        // comment trivia here. Inserting a semicolon would silently turn
        // the intended assignment into a no-op. Only intervene at an
        // already-invalid statement, with the contiguous spelling on the
        // same line; ordinary comments and valid tail expressions stay as-is.
        let end = expr.span.offset + expr.span.length;
        if self.source.as_ref().is_some_and(|(source, base)| {
            end.checked_sub(*base)
                .and_then(|at| source.get(at..))
                .is_some_and(|tail| tail.trim_start_matches([' ', '\t']).starts_with("//="))
        }) {
            self.error_at(
                "Python's `//=` is floor-division assignment, not Kāra syntax; \
                 write explicit assignment (`n = n / d`) if truncation is intended; \
                 floor and truncating division differ for negative values",
                expr.span,
            );
            return;
        }
        self.error_at("expected `;` after this expression statement", expr.span);
        self.fix_edits.insert(
            crate::resolver::SpanKey::from_span(&expr.span),
            crate::resolver::TextEdit {
                offset: expr.span.offset + expr.span.length,
                length: 0,
                replacement: ";".to_string(),
            },
        );
    }

    /// A body that declares a value and ends in a `par for` with no `;`
    /// gives that loop's `Vec` (design.md § `par for`): the loop, parsed
    /// as a statement since a `for` has no value, becomes the body's tail.
    /// A body with no declared value keeps it a statement, its `Vec` of
    /// units unused.
    pub(crate) fn par_for_tail(&self, body: &mut Block) {
        if body.final_expr.is_some() {
            return;
        }
        let Some(Stmt {
            kind: StmtKind::Expr(e),
            ..
        }) = body.stmts.last()
        else {
            return;
        };
        if !matches!(e.kind, ExprKind::For { par: Some(_), .. })
            || self
                .expr_stmt_semis
                .contains_key(&crate::resolver::SpanKey::from_span(&e.span))
        {
            return;
        }
        if let Some(Stmt {
            kind: StmtKind::Expr(e),
            ..
        }) = body.stmts.pop()
        {
            body.final_expr = Some(Box::new(e));
        }
    }

    fn is_block_expr(&self, expr: &Expr) -> bool {
        // Block-like expressions that don't need semicolons when used as
        // statements, and are never a block's `final_expr`.
        //
        // `While` / `WhileLet` / `For` belong here because design.md gives
        // them type `()` unconditionally — there is no value to carry out, so
        // treating a trailing one as a statement loses nothing.
        //
        // `Loop` does NOT (B-2026-08-24-10). design.md § `loop` type
        // inference makes `loop` an EXPRESSION whose type is the LUB of its
        // `break` values, so a trailing `loop` is the block's value like any
        // other tail expression. Listing it here is what made
        // `fn pick() -> i64 { loop { break 30 } }` fall off the end of its own
        // body and yield `()` — and, because the typechecker then called the
        // loop `Never`, made codegen emit `unreachable` at the loop exit so
        // LLVM deleted the exit edge and the compiled binary hung.
        matches!(
            &expr.kind,
            ExprKind::While { .. } | ExprKind::WhileLet { .. } | ExprKind::For { .. }
        )
    }

    // Block-like expressions that, in statement context, terminate the
    // current statement at their closing `}`. The next token — even one
    // normally accepted as a postfix operator (`[`, `(`, `.`, `?`, `?.`)
    // — starts a fresh statement.
    //
    // Required so that `while cond { ... }` followed by `[1, 2]` on the
    // next line parses as two statements rather than as
    // `(while cond {...})[1, 2]`. To apply postfix to a block-like
    // expression in statement context, parenthesize:
    // `(if cond { v1 } else { v2 }).method()`.
    pub(crate) fn is_block_like_prefix(expr: &Expr) -> bool {
        matches!(
            &expr.kind,
            ExprKind::If { .. }
                | ExprKind::IfLet { .. }
                | ExprKind::Match { .. }
                | ExprKind::While { .. }
                | ExprKind::WhileLet { .. }
                | ExprKind::For { .. }
                | ExprKind::Loop { .. }
                | ExprKind::Block(_)
                | ExprKind::Unsafe(_)
                | ExprKind::Seq(_)
                | ExprKind::Par(_)
                | ExprKind::Lock { .. }
                | ExprKind::Providers { .. }
        )
    }

    // ── Statements ───────────────────────────────────────────────

    pub(crate) fn parse_statement(&mut self) -> Option<Stmt> {
        self.mend_statement_habits();
        match self.peek_token_ref() {
            Token::Let => self.parse_let_statement(),
            Token::Defer => {
                let start = self.current_span();
                self.advance();
                let body = if self.check(&Token::LeftBrace) {
                    self.parse_block()?
                } else {
                    // defer expr;
                    let expr = self.parse_expression()?;
                    self.expect(&Token::Semicolon)?;
                    let span = expr.span;
                    Block {
                        stmts: vec![Stmt {
                            id: crate::ids::NodeId::DUMMY,
                            span,
                            kind: StmtKind::Expr(expr),
                        }],
                        final_expr: None,
                        span,
                    }
                };
                Some(Stmt {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: StmtKind::Defer { body },
                })
            }
            Token::ErrDefer => {
                let start = self.current_span();
                self.advance();
                // errdefer(e) { ... } — paren-delimited binding
                let binding = if self.check(&Token::LeftParen) {
                    self.advance();
                    let name = self.expect_identifier()?;
                    self.expect(&Token::RightParen)?;
                    Some(name)
                } else {
                    None
                };
                let body = if self.check(&Token::LeftBrace) {
                    self.parse_block()?
                } else {
                    // errdefer expr;
                    let expr = self.parse_expression()?;
                    self.expect(&Token::Semicolon)?;
                    let span = expr.span;
                    Block {
                        stmts: vec![Stmt {
                            id: crate::ids::NodeId::DUMMY,
                            span,
                            kind: StmtKind::Expr(expr),
                        }],
                        final_expr: None,
                        span,
                    }
                };
                Some(Stmt {
                    id: crate::ids::NodeId::DUMMY,
                    span: self.span_from(&start),
                    kind: StmtKind::ErrDefer { binding, body },
                })
            }
            // Statement-position attributes. `#[allow(lint)] stmt;` and
            // `#[expect(lint)] let x = …;` are documented lint surface —
            // design.md § Lint Level Attributes, and § Module-Level Bindings
            // calls `#[allow(module_mut_binding)]` "per-binding, not
            // module-wide" — and used to be a parse error, because the only
            // attribute handling below statement level lived in the EXPRESSION
            // prefix parser and accepted nothing but a loop
            // (B-2026-08-21-12). Loops still go there; everything else is
            // handled here.
            Token::Pound => self.parse_attributed_statement(),
            // Rust's nested `fn` item (kata 1061).
            Token::Fn => self.hoist_nested_fn(),
            Token::Struct => self.hoist_nested_type("struct"),
            Token::Enum => self.hoist_nested_type("enum"),
            Token::Const => self.parse_block_const(),
            // `pub const` in a block: a block constant's scope is the rest of
            // the block, so it takes no visibility keyword (design.md §
            // Constants). Said so, then parsed as the constant it declares
            // (B-2026-11-22-33).
            Token::Pub | Token::Private
                if matches!(
                    self.tokens.get(self.pos + 1).map(|t| &t.token),
                    Some(Token::Const)
                ) =>
            {
                let span = self.current_span();
                let kw = if self.check(&Token::Pub) {
                    "pub"
                } else {
                    "private"
                };
                self.error_at(
                    &format!(
                        "a constant declared in a block takes no visibility keyword: it is \
                         visible to the rest of the block only; remove `{kw}`"
                    ),
                    span,
                );
                self.advance();
                self.parse_block_const()
            }
            _ => self.parse_expression_statement(),
        }
    }

    /// `const NAME: T = e;` as a statement: a block may declare a constant
    /// (design.md § Constants, B-2026-11-08-60). It is parsed as the `let` it
    /// is written like and marked in [`crate::ast::Program::block_const_spans`]
    /// by its name's span, so no walk in the compiler meets a new statement
    /// kind; [`crate::block_consts`] turns each one into a module-scope
    /// constant before name resolution, and the formatter writes the keyword
    /// back. A value-class name in the initializer (a local, a parameter, a
    /// pattern binding) is a run-time value, refused here.
    pub(crate) fn parse_block_const(&mut self) -> Option<Stmt> {
        let start = self.current_span();
        self.expect(&Token::Const)?;
        let name_span = self.current_span();
        let name = self.expect_identifier()?;
        // A one-letter `const N` is Const class (CN-7).
        if !crate::lexer::is_one_letter_const(&name) {
            self.check_ident_class(&name, crate::lexer::IdentClass::Const, "const", name_span);
        }
        self.expect(&Token::Colon)?;
        let ty = self.parse_type()?;
        self.expect(&Token::Equal)?;
        let value_start = self.current_span();
        let value = self.parse_expression()?;
        self.note_whole_value_cast(&value_start, &value);
        self.expect(&Token::Semicolon)?;
        let mut locals: Vec<(String, Span)> = Vec::new();
        crate::span_visitor::for_each_expr(&value, &mut |e| match &e.kind {
            // A primitive type is never a binding's name: it roots an
            // associated constant, `i32.MAX / 2` (kata 1473, B-2026-12-04-9).
            ExprKind::Identifier(n)
                if crate::lexer::classify_ident(n) == crate::lexer::IdentClass::Value
                    && !super::exprs::is_primitive_type_name(n) =>
            {
                locals.push((n.clone(), e.span));
            }
            ExprKind::SelfValue => locals.push(("self".to_string(), e.span)),
            _ => {}
        });
        for (local, at) in locals {
            self.error_at(
                &format!(
                    "the constant `{name}` cannot use `{local}`: a constant is computed at \
                     compile time, so its initializer may name other constants but no local \
                     binding, parameter or function (design.md § Constants)"
                ),
                at,
            );
        }
        self.block_const_spans
            .insert(crate::resolver::SpanKey::from_span(&name_span));
        Some(Stmt {
            id: crate::ids::NodeId::DUMMY,
            span: self.span_from(&start),
            kind: StmtKind::Let {
                is_mut: false,
                pattern: Pattern {
                    kind: PatternKind::Binding(name),
                    span: name_span,
                    id: crate::ids::NodeId::DUMMY,
                },
                ty: Some(ty),
                value,
            },
        })
    }

    /// The tail of [`Self::parse_statement`] — an expression, optionally
    /// followed by `=` / a compound operator / a comma list, then `;`.
    /// Extracted so the attribute arm can rewind into it when the attributes
    /// turn out to belong to a loop.
    fn parse_expression_statement(&mut self) -> Option<Stmt> {
        let expr = self.parse_expression()?;
        self.finish_expression_statement(expr, false)
    }

    /// The rest of an expression statement once its expression is parsed.
    /// With `block_ends`, a block-like expression (`{ … }`, `if`, `match`)
    /// needs no `;`, as in a block's own statement list: the attributed
    /// statement `#[allow(x)] { … }` reads that way (B-2026-11-13-27).
    fn finish_expression_statement(&mut self, expr: Expr, block_ends: bool) -> Option<Stmt> {
        {
            {
                if self.check(&Token::Comma) {
                    // Parallel / destructuring assignment:
                    // `t1, t2, ... = v1, v2, ...;`
                    self.finish_multi_assign(expr)
                } else if self.eat(&Token::Equal) {
                    // Assignment
                    let value = self.parse_expression()?;
                    let span = expr.span;
                    self.expect(&Token::Semicolon)?;
                    Some(Stmt {
                        id: crate::ids::NodeId::DUMMY,
                        span,
                        kind: StmtKind::Assign {
                            target: expr,
                            value,
                        },
                    })
                } else if let Some(cop) = self.try_compound_op() {
                    // Compound assignment
                    let value = self.parse_expression()?;
                    let span = expr.span;
                    self.expect(&Token::Semicolon)?;
                    Some(Stmt {
                        id: crate::ids::NodeId::DUMMY,
                        span,
                        kind: StmtKind::CompoundAssign {
                            target: expr,
                            op: cop,
                            value,
                        },
                    })
                } else if block_ends
                    && Self::is_block_like_prefix(&expr)
                    && !self.check(&Token::Semicolon)
                {
                    Some(Stmt {
                        id: crate::ids::NodeId::DUMMY,
                        span: expr.span,
                        kind: StmtKind::Expr(expr),
                    })
                } else {
                    let semi = self.current_span();
                    self.expect(&Token::Semicolon)?;
                    self.expr_stmt_semis
                        .insert(crate::resolver::SpanKey::from_span(&expr.span), semi);
                    Some(Stmt {
                        id: crate::ids::NodeId::DUMMY,
                        span: expr.span,
                        kind: StmtKind::Expr(expr),
                    })
                }
            }
        }
    }

    /// Parse a statement introduced by an attribute block.
    ///
    /// Only LINT-LEVEL attributes (`allow` / `warn` / `deny` / `expect`) are
    /// meaningful here; they are scanned into
    /// [`crate::ast::Program::stmt_lint_overrides`], keyed by the statement's
    /// own span, and the typechecker pushes them as a frame around that one
    /// statement. Any other attribute in this position is rejected by name
    /// rather than silently dropped — a `#[inline]` on a statement means the
    /// writer expected something to happen, and nothing would.
    ///
    /// A loop keeps its existing expression-position path: `#[par_order_free]`
    /// and the loop-attribute surface are parsed there, so when the attribute
    /// block turns out to precede `while` / `for` / `loop` this rewinds and
    /// lets the expression parser read the same attributes again.
    fn parse_attributed_statement(&mut self) -> Option<Stmt> {
        let saved = self.pos;
        let attributes = self.parse_attributes();
        // Rewind into the expression path for anything it already diagnoses
        // better than a generic statement rejection would: a loop (which owns
        // `#[par_order_free]` and needs no `;`), a MISPLACED loop attribute
        // (`#[par_order_free] if …` keeps "expected `while`, `for`, or `loop`
        // after attribute block"), and a codegen hint (which owns
        // `E_CODEGEN_HINT_ON_CLOSURE`). Duplicating those messages here would
        // be two places to keep in step.
        let defer_to_expression_path = matches!(
            self.peek_token_ref(),
            Token::While | Token::For | Token::Loop
        ) || attributes.iter().any(|a| a.is_par_order_free())
            // A codegen hint before a closure keeps its own message; before
            // a `let` or another statement it is a misplaced attribute like
            // any other (B-2026-11-16-303: `#[inline] let` was told it was
            // on a loop expression).
            || (attributes.iter().any(|a| a.codegen_hint_name().is_some())
                && !self.is_statement_start());
        if defer_to_expression_path {
            self.pos = saved;
            return self.parse_expression_statement();
        }
        // `#[derive(Clone)] struct P { … }` in a body: the type is hoisted
        // with its attributes (B-2026-11-21-5).
        let kw = match self.peek_token_ref() {
            Token::Struct => Some("struct"),
            Token::Enum => Some("enum"),
            _ => None,
        };
        if let Some(kw) = kw {
            self.pos = saved;
            return self.hoist_nested_type(kw);
        }

        let overrides = self.scan_lint_level_attrs(&attributes);
        for attr in &attributes {
            let is_lint_level = attr.path.len() == 1
                && crate::lints::LintLevel::from_attr_name(&attr.path[0]).is_some();
            if !is_lint_level {
                let name = attr.path.join("::");
                // A scoped arithmetic region is a deferred feature, not a
                // misplaced attribute (B-2026-11-25-71).
                let deferred = if matches!(name.as_str(), "wrapping" | "checked") {
                    " Scoped `#[wrapping]` / `#[checked]` blocks are deferred \
                     (docs/deferred.md § Scoped `#[wrapping]` / `#[checked]` \
                     Arithmetic Regions)."
                } else {
                    ""
                };
                self.error_at(
                    &format!(
                        "error[E_ATTRIBUTE_NOT_VALID_ON_STATEMENT]: `#[{name}]` cannot \
                         apply to a statement — only the lint-level attributes \
                         `#[allow]`, `#[warn]`, `#[deny]` and `#[expect]` are \
                         recognised here. Move it onto the enclosing item if it \
                         belongs there.{deferred}"
                    ),
                    attr.span,
                );
            }
        }

        // An expression statement reads as in a block's statement list, where
        // a block-like one needs no `;`.
        let stmt = if self.is_statement_start() {
            self.parse_statement()?
        } else {
            let expr = self.parse_expression_stmt()?;
            self.finish_expression_statement(expr, true)?
        };
        if !overrides.is_empty() {
            self.stmt_lint_overrides
                .insert(crate::resolver::SpanKey::from_span(&stmt.span), overrides);
        }
        Some(stmt)
    }

    /// Finish a parallel / destructuring assignment
    /// `t1, t2, ... = v1, v2, ...;` or `t1, t2, ... = tuple;`, entered with the first target `first`
    /// already parsed and the cursor sitting on the first comma.
    ///
    /// Produces a [`StmtKind::MultiAssign`] node. The [`crate::desugar`] pass
    /// rewrites it (before resolve) into a block-expr of `let`-temps + single
    /// `Assign`s that evaluates every right-hand value left-to-right before
    /// writing any target — so `a, b = b, a` swaps. Keeping the surface node
    /// lets the formatter round-trip the comma syntax verbatim.
    fn finish_multi_assign(&mut self, first: Expr) -> Option<Stmt> {
        let start = first.span;
        let mut targets = vec![first];
        while self.eat(&Token::Comma) {
            targets.push(self.parse_expression()?);
        }
        self.expect(&Token::Equal)?;
        let mut values = vec![self.parse_expression()?];
        while self.eat(&Token::Comma) {
            values.push(self.parse_expression()?);
        }
        self.expect(&Token::Semicolon)?;
        let span = self.span_from(&start);
        // A single value of tuple type is taken apart (design.md § Parallel
        // assignment, B-2026-11-09-38); its arity is the type checker's to
        // judge.
        if targets.len() != values.len() && values.len() != 1 {
            self.error_at(
                &format!(
                    "parallel assignment has {} target(s) but {} value(s); both sides must list the same number of elements",
                    targets.len(),
                    values.len()
                ),
                span,
            );
            return None;
        }
        Some(Stmt {
            id: crate::ids::NodeId::DUMMY,
            span,
            kind: StmtKind::MultiAssign { targets, values },
        })
    }

    /// `let v = it.collect::<Vec<char>>();`: the turbofish's fix deletes the
    /// list, and on its own that leaves `let v = it.collect();`, which cannot
    /// infer the collection. When the call is the whole initializer of a
    /// `let` binding one name with no annotation, the fix also writes the
    /// type onto the binding, as the message asks (B-2026-10-24-13). Only for
    /// `collect`, `sum` and `product`, whose type argument IS what they
    /// return; for any other method, or a call inside a larger expression,
    /// deleting the list stays the whole fix. `since` is how many turbofishes
    /// had been seen before the initializer.
    fn move_turbofish_to_binding(&mut self, since: usize, pattern: &Pattern, value: &Expr) {
        let PatternKind::Binding(_) = pattern.kind else {
            return;
        };
        // The call is the initializer, or the tail of a closure that is:
        // `let to32 = |v: ref Vec[i64]| v.iter().map(..).collect::<Vec<i32>>();`
        // loses its return type with the list, and the binding then takes
        // the closure's whole type, `Fn(ref Vec[i64]) -> Vec[i32]`, as the
        // arrow's fix does (move_closure_return_to_binding; kata 2861).
        let (call, params) = match &value.kind {
            ExprKind::MethodCall { .. } => (value, None),
            ExprKind::Closure { params, body, .. } => {
                let tail = match &body.kind {
                    ExprKind::Block(b) => b.final_expr.as_deref(),
                    _ => Some(&**body),
                };
                let Some(tail) = tail.filter(|t| matches!(t.kind, ExprKind::MethodCall { .. }))
                else {
                    return;
                };
                let Some(types) = closure_param_types(params) else {
                    return;
                };
                (tail, Some(types))
            }
            _ => return,
        };
        let value_end = call.span.offset + call.span.length;
        let mut found = None;
        for (span, method, after, ty) in &self.turbofishes[since..] {
            if !matches!(
                self.tokens.get(*after).map(|t| &t.token),
                Some(Token::LeftParen)
            ) {
                continue;
            }
            let mut depth = 0usize;
            let mut close = None;
            for t in &self.tokens[*after..] {
                match t.token {
                    Token::LeftParen | Token::LeftBracket | Token::LeftBrace => depth += 1,
                    Token::RightParen | Token::RightBracket | Token::RightBrace => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(t.span);
                            break;
                        }
                    }
                    Token::EOF => break,
                    _ => {}
                }
            }
            if close.is_some_and(|c| c.offset + c.length == value_end) {
                found = Some((*span, method.clone(), ty.clone()));
            }
        }
        let Some((span, method, Some(ty))) = found else {
            return;
        };
        if !matches!(method.as_str(), "collect" | "sum" | "product") {
            return;
        }
        let key = crate::resolver::SpanKey::from_span(&span);
        let Some(delete) = self.fix_edits.remove(&key) else {
            return;
        };
        let name_end = pattern.span.offset + pattern.span.length;
        self.fix_diffs.insert(
            key,
            vec![
                crate::resolver::TextEdit {
                    offset: name_end,
                    length: 0,
                    replacement: match params {
                        None => format!(": {ty}"),
                        Some(types) => format!(": Fn({}) -> {ty}", types.join(", ")),
                    },
                },
                delete,
            ],
        );
    }

    /// `let row = |r: i64| -> Vec[String] { .. };`: the arrow's fix deletes
    /// the return type, which leaves a `collect` / `sum` / `product` tail
    /// that cannot infer. When the closure is the whole initializer of a
    /// `let` binding one name with no annotation, and every parameter is
    /// typed, the fix
    /// also writes the closure's type onto the binding,
    /// `let row: Fn(i64) -> Vec[String] = |r: i64| { .. };`
    /// (B-2026-10-29-7). `since` is how many such closures had been seen
    /// before the initializer.
    fn move_closure_return_to_binding(&mut self, since: usize, pattern: &Pattern, value: &Expr) {
        let PatternKind::Binding(_) = pattern.kind else {
            return;
        };
        let ExprKind::Closure { params, body, .. } = &value.kind else {
            return;
        };
        // Only where deleting the type loses what the body needs: a tail
        // whose type comes from its use (`collect`, `sum`, `product`). Any
        // other body infers, and its closure may be a `MutFn` or `OnceFn`,
        // which an `Fn` annotation would refuse.
        let tail = match &body.kind {
            ExprKind::Block(b) => b.final_expr.as_deref(),
            _ => Some(&**body),
        };
        // A tail naming a local the body bound with no annotation from a
        // value holding a bare numeral (`let mut dist = vec![-1; n]; ...
        // dist`) also takes its element type from the deleted return type:
        // without it the literal defaults to `i64` and every caller's
        // `i32` comparison narrows (kata 2359, B-2026-11-21-41).
        fn bare_numeral(e: &Expr) -> bool {
            match &e.kind {
                ExprKind::Integer(_, None) | ExprKind::Float(_, None) => true,
                ExprKind::Unary { operand, .. } => bare_numeral(operand),
                ExprKind::RepeatLiteral { value, .. } => bare_numeral(value),
                ExprKind::ArrayLiteral(elems) => elems.iter().any(bare_numeral),
                ExprKind::Call { args, .. } => args.iter().any(|a| bare_numeral(&a.value)),
                ExprKind::MethodCall { object, args, .. } => {
                    bare_numeral(object) || args.iter().any(|a| bare_numeral(&a.value))
                }
                _ => false,
            }
        }
        // Whether `pattern` binds `name`, and the part of `value` it binds it
        // to when a tuple pattern lines up with a tuple value: `let (mut ans,
        // mut cnt) = (1, 1)` binds `ans` to the first `1` (kata 2943, B-2026-12-02-234).
        fn binds(pattern: &Pattern, name: &str) -> bool {
            match &pattern.kind {
                PatternKind::Binding(n) => n == name,
                PatternKind::Tuple(parts) => parts.iter().any(|p| binds(p, name)),
                _ => false,
            }
        }
        fn bound_value<'e>(pattern: &Pattern, value: &'e Expr, name: &str) -> Option<&'e Expr> {
            match (&pattern.kind, &value.kind) {
                (PatternKind::Binding(n), _) if n == name => Some(value),
                (PatternKind::Tuple(parts), ExprKind::Tuple(values))
                    if parts.len() == values.len() =>
                {
                    parts
                        .iter()
                        .zip(values)
                        .find_map(|(p, v)| bound_value(p, v, name))
                }
                _ => None,
            }
        }
        let literal_local = |t: &Expr| {
            let (ExprKind::Identifier(name), ExprKind::Block(b)) = (&t.kind, &body.kind) else {
                return false;
            };
            b.stmts.iter().rev().find_map(|s| match &s.kind {
                StmtKind::Let {
                    pattern, ty, value, ..
                } if binds(pattern, name) => Some(
                    ty.is_none() && bound_value(pattern, value, name).is_some_and(bare_numeral),
                ),
                _ => None,
            }) == Some(true)
        };
        // `ans + 1` over such a local takes its type from it too (kata 2943).
        fn over_local(e: &Expr, literal_local: &dyn Fn(&Expr) -> bool) -> bool {
            match &e.kind {
                ExprKind::Identifier(_) => literal_local(e),
                ExprKind::Binary { left, right, .. } => {
                    over_local(left, literal_local) || over_local(right, literal_local)
                }
                ExprKind::Unary { operand, .. } => over_local(operand, literal_local),
                _ => false,
            }
        }
        // `days[..m - 1].iter().sum::<i32>() + d`: arithmetic over such a
        // call takes its type from it too (kata 2409, B-2026-11-21-41).
        fn typed_by_use(e: &Expr) -> bool {
            match &e.kind {
                ExprKind::MethodCall { method, .. } => {
                    matches!(method.as_str(), "collect" | "sum" | "product")
                }
                ExprKind::Binary { left, right, .. } => typed_by_use(left) || typed_by_use(right),
                ExprKind::Unary { operand, .. } => typed_by_use(operand),
                _ => false,
            }
        }
        if !tail.is_some_and(|t| typed_by_use(t) || over_local(t, &literal_local)) {
            return;
        }
        let Some((_, arrow, ret)) = self.closure_returns[since..]
            .iter()
            .find(|(at, ..)| *at == value.span.offset)
            .cloned()
        else {
            return;
        };
        let Some(types) = closure_param_types(params) else {
            return;
        };
        let key = crate::resolver::SpanKey::from_span(&arrow);
        let Some(delete) = self.fix_edits.remove(&key) else {
            return;
        };
        let name_end = pattern.span.offset + pattern.span.length;
        self.fix_diffs.insert(
            key,
            vec![
                crate::resolver::TextEdit {
                    offset: name_end,
                    length: 0,
                    replacement: format!(": Fn({}) -> {ret}", types.join(", ")),
                },
                delete,
            ],
        );
    }

    fn parse_let_statement(&mut self) -> Option<Stmt> {
        let start = self.current_span();
        self.expect(&Token::Let)?;

        let is_mut = self.eat(&Token::Mut);
        let outer = self
            .let_pattern
            .replace((self.current_span().offset, is_mut));
        let pattern = self.parse_pattern();
        self.let_pattern = outer;
        let pattern = pattern?;

        let ty = if self.eat(&Token::Colon) {
            Some(self.parse_type()?)
        } else {
            None
        };

        // Uninitialized form: `let pat: T;` (no `=` initializer).
        // Requires a single-name pattern (destructuring needs a value) and a
        // type annotation (no RHS to infer from). Definite-assignment analysis
        // tracks initialization through later assignments. The pattern is
        // tested first: Rust's `let (x, y, z);` told to add a type only met
        // the destructuring refusal once it had one (B-2026-11-18-91).
        if self.check(&Token::Semicolon) {
            self.advance();
            let (name, name_span) = match &pattern.kind {
                PatternKind::Binding(name) => (name.clone(), pattern.span),
                _ => {
                    let shown = self
                        .source
                        .as_ref()
                        .and_then(|(source, base)| {
                            source.get(
                                pattern.span.offset.checked_sub(*base)?
                                    ..pattern.span.offset - base + pattern.span.length,
                            )
                        })
                        .filter(|t| !t.contains('\n'))
                        .map(str::to_string);
                    let whole = match shown {
                        Some(p) => format!("`let {p} = if .. {{ .. }} else {{ .. }};`"),
                        None => "`let (a, b) = if .. { (..) } else { (..) };`".to_string(),
                    };
                    self.errors.push(ParseError {
                        kind: crate::parser::ParseErrorKind::Syntax,
                        message: format!(
                            "uninitialized `let` must bind a single name; destructuring patterns \
                             require an initializer. Bind the whole pattern from one value \
                             ({whole}), or declare each name on its own (`let x: T;`)"
                        ),
                        span: pattern.span,
                    });
                    return None;
                }
            };
            let Some(ty) = ty else {
                self.errors.push(ParseError {
                    kind: crate::parser::ParseErrorKind::Syntax,
                    message: "uninitialized `let` requires a type annotation; write `let x: T;` (or supply an initializer with `= ...`)"
                        .to_string(),
                    span: self.span_from(&start),
                });
                return None;
            };
            return Some(Stmt {
                id: crate::ids::NodeId::DUMMY,
                span: self.span_from(&start),
                kind: StmtKind::LetUninit {
                    is_mut,
                    name,
                    name_span,
                    ty,
                },
            });
        }

        self.expect(&Token::Equal)?;
        // `freeze <place>` — B-2026-08-01-33 mechanism 3, stage 3. A
        // CONTEXTUAL keyword recognized in exactly one position (a `let`
        // initializer), so `freeze` stays a legal identifier and an existing
        // program using the name cannot break. Only when the NEXT token can
        // begin a place, mirroring the `frozen T` guard.
        let freeze_kw = matches!(self.peek_token_ref(), Token::Identifier { name, .. } if name == "freeze")
            && matches!(
                self.peek_token_at(1),
                Token::Identifier { .. } | Token::SelfValue
            );
        if freeze_kw {
            self.advance();
        }
        let turbofishes = self.turbofishes.len();
        let closures = self.closure_returns.len();
        let value_start = self.current_span();
        let value = self.parse_expression()?;
        self.note_whole_value_cast(&value_start, &value);
        if ty.is_none() {
            self.move_turbofish_to_binding(turbofishes, &pattern, &value);
            self.move_closure_return_to_binding(closures, &pattern, &value);
        }
        if freeze_kw {
            // Recorded against the FROZEN PLACE's span, which is the span the
            // ownership pass and codegen both already key on for an alias
            // binding — so the statement reuses that channel end to end.
            self.freeze_spans
                .insert(crate::resolver::SpanKey::from_span(&value.span));
        }

        // let ... else { diverging_block }
        if self.eat(&Token::Else) {
            let else_block = self.parse_block()?;
            // The trailing `;` is OPTIONAL, and that is a deliberate
            // under-commitment rather than the obvious reading of the grammar.
            //
            // syntax.md § Statements writes it as required —
            //   LET_ELSE_STATEMENT = "let" [ "mut" ] PATTERN "=" EXPR "else" BLOCK ";"
            // — and design.md's `if let` / `let...else` section ends every
            // example with `};`. The parser used to stop at the closing brace,
            // so the spelling BOTH documents use failed with `Expected
            // expression, found Semicolon` while the undocumented one compiled:
            // the feature was implemented and unreachable as written down
            // (B-2026-08-21-12, found by the design.md conformance sweep).
            //
            // Requiring it would match the grammar exactly, and it would also
            // reject the form this compiler's own tests are written in
            // (`tests/interpreter.rs::test_let_else_match_and_diverge`,
            // `tests/codegen.rs::test_e2e_let_else_binds_then_else_diverges`).
            // That is a language decision about whether a block-tailed binding
            // takes a terminator, not a defect, so it is left to the spec owner:
            // accepting both spellings removes the divergence without deciding
            // it. Tightening to required is a one-word change here plus those
            // two tests.
            self.eat(&Token::Semicolon);
            return Some(Stmt {
                id: crate::ids::NodeId::DUMMY,
                span: self.span_from(&start),
                kind: StmtKind::LetElse {
                    pattern,
                    ty,
                    value,
                    else_block,
                },
            });
        }

        let semi = self.current_span();
        self.expect(&Token::Semicolon)?;
        self.note_rust_heap_collect(ty.as_ref(), &value, semi.offset);
        if !is_mut && ty.is_none() && crate::ast::binds_names_to_themselves(&pattern, &value) {
            self.note_self_rebinding(&start, semi.offset + semi.length);
        }

        Some(Stmt {
            id: crate::ids::NodeId::DUMMY,
            span: self.span_from(&start),
            kind: StmtKind::Let {
                is_mut,
                pattern,
                ty,
                value,
            },
        })
    }
}

/// The parameter list of an `Fn(..)` annotation for a closure whose every
/// parameter is typed, or None when one is not. A bare closure parameter
/// borrows, as a `fn`'s does, so the closure's type is `Fn(ref T)`: an
/// `Fn(T)` annotation takes the argument owned and moves it out of every
/// caller (kata 2224, B-2026-11-17-141). A scalar copies either way and
/// stays bare.
fn closure_param_types(params: &[crate::ast::ClosureParam]) -> Option<Vec<String>> {
    const SCALARS: &[&str] = &[
        "i8", "i16", "i32", "i64", "i128", "u8", "u16", "u32", "u64", "u128", "isize", "usize",
        "f32", "f64", "bool", "char",
    ];
    let mut types = Vec::new();
    for p in params {
        let ty = crate::formatter::render_type_expr(p.ty.as_ref()?);
        types.push(if p.is_own {
            format!("own {ty}")
        } else if SCALARS.contains(&ty.as_str())
            || ty.starts_with("ref ")
            || ty.starts_with("mut ref ")
        {
            ty
        } else {
            format!("ref {ty}")
        });
    }
    Some(types)
}
