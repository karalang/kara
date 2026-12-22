//! Attribute parsing — both the `#[name(args)]` and the `@name(args)`
//! forms, plus the `#[unsafe(...)]` wrapper.
//!
//! Houses `parse_attributes` (the leading-attribute loop called by
//! `parse_item` and `parse_struct_body`), `parse_at_attribute`
//! (the `@name(args)` form), `parse_attribute` (the `#[name(args)]`
//! form — the main attribute grammar with positional / named
//! arguments, string values, and the `unsafe` keyword wrap), and
//! `parse_unsafe_wrapped_attribute` (the `#[unsafe(...)]` body).
//!
//! Lives in a sibling `impl super::Parser` block.

use crate::ast::*;
use crate::token::{Span, Token};

impl super::Parser {
    // ── Attributes ───────────────────────────────────────────────

    pub(crate) fn parse_attributes(&mut self) -> Vec<Attribute> {
        let mut attrs = Vec::new();
        while self.check(&Token::Pound) || self.check(&Token::At) {
            if self.check(&Token::At) {
                if let Some(attr) = self.parse_at_attribute() {
                    attrs.push(attr);
                }
            } else if let Some(attr) = self.parse_attribute(false) {
                attrs.push(attr);
            }
        }
        // Phase-10: at most one `#[target(...)]` per item — repeated
        // attributes have ambiguous combination semantics (union? inter-
        // section?), so the spec mandates a single merged list instead.
        let mut target_attrs = attrs.iter().filter(|a| a.is_bare("target"));
        if let (Some(_), Some(second)) = (target_attrs.next(), target_attrs.next()) {
            let span = second.span;
            self.errors.push(super::ParseError {
                kind: crate::parser::ParseErrorKind::Syntax,
                message: "multiple `#[target(...)]` attributes on one item — merge the \
                          target names into a single attribute, e.g. \
                          `#[target(wasm_browser, wasm_wasi)]`"
                    .to_string(),
                span,
            });
        }
        attrs
    }

    /// Parse module-level inner attributes — `#![name(args)]` lines at
    /// the top of the source file. Mirrors `parse_attributes` shape but
    /// requires the `#!` prefix. Stops at the first non-inner-attribute
    /// token; subsequent outer-attribute (`#[...]`) lines belong to the
    /// first item that follows.
    ///
    /// Phase-7 line 43 lands the first consumer, `#![rc_budget(max: N)]`.
    /// Other inner-attribute names parse here and are surfaced as
    /// unknown-attribute diagnostics by later passes — no parser
    /// allow-list, so the surface is extensible.
    pub(crate) fn parse_inner_attributes(&mut self) -> Vec<Attribute> {
        let mut attrs = Vec::new();
        while self.check(&Token::Pound)
            && matches!(self.peek_token_ref_at(1), Token::Bang)
            && matches!(self.peek_token_ref_at(2), Token::LeftBracket)
        {
            if let Some(attr) = self.parse_attribute(true) {
                attrs.push(attr);
            }
        }
        attrs
    }

    /// `@name` is not Kāra's attribute syntax (design.md § Attributes
    /// writes `#[name]`, B-2026-11-25-61). It is refused with a
    /// machine-applicable fix to `#[name]`, and still parsed as that
    /// attribute so the rest of the file checks.
    fn parse_at_attribute(&mut self) -> Option<Attribute> {
        let start = self.current_span();
        self.expect(&Token::At)?;
        let name_span = self.current_span();
        let name = self.expect_identifier()?;
        let span = self.span_from(&start);
        self.error_at(
            &format!("`@{name}` is not an attribute: write `#[{name}]` (design.md § Attributes)"),
            span,
        );
        self.fix_diffs.insert(
            crate::resolver::SpanKey::from_span(&span),
            vec![crate::resolver::TextEdit {
                offset: span.offset,
                length: span.length,
                replacement: format!("#[{name}]"),
            }],
        );
        Some(Attribute {
            span: self.span_from(&start),
            path: vec![name],
            path_spans: vec![name_span],
            args: Vec::new(),
            string_value: None,
            effect_args: Vec::new(),
        })
    }

    fn parse_attribute(&mut self, is_inner: bool) -> Option<Attribute> {
        let start = self.current_span();
        self.expect(&Token::Pound)?;
        if is_inner {
            // Inner-attribute prefix `#!` — `#[...]` would have already
            // bailed at the call site if the next token isn't `[`.
            self.expect(&Token::Bang)?;
        }
        self.expect(&Token::LeftBracket)?;

        // `#[unsafe(...)]` wrap (design.md § Linker Control Attributes)
        // — the soundness-affecting linker attributes (`no_mangle`,
        // `link_section`) must be authored inside an `unsafe(...)`
        // wrap. The wrap is a visual trust-boundary marker; the parser
        // unwraps it into a plain attribute so downstream consumers
        // (codegen `apply_linker_attrs`) keep working unchanged. The
        // formatter re-emits the wrap when rendering — see
        // `format_attributes` for the canonical rendering.
        if self.check(&Token::Unsafe) {
            return self.parse_unsafe_wrapped_attribute(start);
        }

        // Parse the attribute path — `IDENT ("::" IDENT)*` per syntax.md §8.
        // Bare-name attributes (`#[allow]`) produce a single-segment path;
        // namespaced ones (`#[diagnostic::on_unimplemented]`) produce
        // multi-segment paths that downstream namespace dispatch reads.
        let first_span = self.current_span();
        let first = self.expect_identifier()?;
        let mut path = vec![first];
        let mut path_spans = vec![first_span];
        while self.eat(&Token::ColonColon) {
            path_spans.push(self.current_span());
            path.push(self.expect_identifier()?);
        }
        // `name` retained as the leading segment for the existing bare-name
        // guards below; multi-segment paths bypass those guards via the
        // `path.len() == 1` checks.
        let name = path[0].clone();

        // Bare `#[no_mangle]` / `#[link_section(...)]` — reject with a
        // focused diagnostic suggesting the `#[unsafe(...)]` wrap. The
        // rejection is scoped to single-segment paths because the linker
        // attributes never appear inside a namespace.
        // Errors do NOT bail; we keep parsing so error recovery remains
        // useful and the rest of the file still type-checks.
        if path.len() == 1 && name == "no_mangle" {
            self.error(
                "bare `#[no_mangle]` is not allowed — write `#[unsafe(no_mangle)]` \
                 instead. The `unsafe(...)` wrap is a visual trust-boundary marker: \
                 disabling name mangling can collide with foreign symbols and is an \
                 obligation the compiler cannot verify. \
                 See design.md § Linker Control Attributes.",
            );
        } else if path.len() == 1 && name == "link_section" {
            self.error(
                "bare `#[link_section(...)]` is not allowed — write \
                 `#[unsafe(link_section(\"...\"))]` instead. The `unsafe(...)` wrap \
                 is a visual trust-boundary marker: section placement carries layout \
                 and aliasing obligations the compiler cannot verify. \
                 See design.md § Linker Control Attributes.",
            );
        }

        // `#[name = "string"]` is not Kāra syntax (design review 2026-10-07:
        // attribute arguments are written like a call's). It still parses
        // into `string_value` so the rest of the file checks, with an error
        // whose fix rewrites it to the call form: `#[name("string")]`, or
        // `#[name(note: "string")]` for the two attributes whose string is a
        // named `note`.
        let (args, string_value) = if self.check(&Token::Equal) {
            let eq_span = self.current_span();
            self.advance();
            match self.peek_token_ref() {
                Token::StringLiteral(s) => {
                    let s = s.clone();
                    let lit_span = self.current_span();
                    self.advance();
                    let open =
                        if path.len() == 1 && matches!(name.as_str(), "deprecated" | "unstable") {
                            "(note: "
                        } else if path.len() == 2 && path[1] == "on_unimplemented" {
                            "(message: "
                        } else {
                            "("
                        };
                    let path_text = path.join("::");
                    // `#[no_effect = "..."]` has its own error,
                    // E_NO_EFFECT_STRING_VALUE: its arguments are effect verbs,
                    // so the call form of a string would be refused in turn
                    // (B-2026-11-16-303).
                    // `#[profile = "embedded"]` and `#[inline = "never"]`
                    // likewise have their own, whose fix writes the bare name
                    // when the string holds one (B-2026-11-21-73).
                    let own_fix = path.len() == 1
                        && (name == "no_effect"
                            || (name == "profile" && super::items::bare_names(&s).is_some())
                            || (name == "inline" && matches!(s.as_str(), "always" | "never")));
                    if !own_fix {
                        let err_span = Span {
                            offset: eq_span.offset,
                            length: lit_span.offset + lit_span.length - eq_span.offset,
                            line: eq_span.line,
                            column: eq_span.column,
                        };
                        self.error_at(
                            &format!(
                                "attribute arguments are written like a call's, not with `=`; \
                                 write `#[{path_text}{open}\"...\")]`"
                            ),
                            err_span,
                        );
                        // Replace from the end of the path through `=` and the
                        // space after it, then close the call after the literal.
                        let name_end = self.tokens[self.pos - 3].span.offset
                            + self.tokens[self.pos - 3].span.length;
                        self.fix_diffs.insert(
                            crate::resolver::SpanKey::from_span(&err_span),
                            vec![
                                crate::resolver::TextEdit {
                                    offset: name_end,
                                    length: lit_span.offset - name_end,
                                    replacement: open.to_string(),
                                },
                                crate::resolver::TextEdit {
                                    offset: lit_span.offset + lit_span.length,
                                    length: 0,
                                    replacement: ")".to_string(),
                                },
                            ],
                        );
                    }
                    (Vec::new(), Some(s))
                }
                _ => {
                    self.error("Expected string literal after '=' in attribute");
                    return None;
                }
            }
        } else if path.len() == 1 && name == "no_effect" && self.check(&Token::LeftParen) {
            // `#[no_effect(allocates(Heap), panics)]` — the arguments are
            // effect VERBS, which are reserved keywords, so they can never
            // reach the generic expression path below: it rejected them with
            // "'allocates' is a reserved keyword and cannot be used as an
            // identifier", pointing at the very word design.md tells the
            // author to write (B-2026-08-17-8). Same shape of carve-out as
            // `#[repr(transparent)]` further down, and it delegates to the
            // `with`-clause verb parser so both spellings accept exactly one
            // grammar.
            self.advance(); // `(`
            let verbs = self.parse_no_effect_args(&start);
            self.expect(&Token::RightBracket)?;
            return Some(Attribute {
                span: self.span_from(&start),
                path,
                path_spans,
                args: Vec::new(),
                string_value: None,
                effect_args: verbs,
            });
        } else if self.eat(&Token::LeftParen) {
            let mut args = Vec::new();
            while !self.check(&Token::RightParen) && !self.is_at_end() {
                let arg_start = self.current_span();
                // Distinguish named (`name = value` / `name: value`) from
                // positional (`expr`) arg forms by two-token lookahead.
                // Named arg iff current token is a contextual-identifier
                // name AND the next token is `=` or `:`. Otherwise the arg
                // is a bare expression — used by `#[with_provider(Clock,
                // FakeClock.new)]` where the second argument is a method/
                // path expression, not an `ident = value` pair. Older
                // attributes that use `:` (`#[rc_budget(max: 5)]`) continue
                // to parse identically since the identifier-then-colon
                // shape still matches named.
                let (arg_name, value) = if self.is_named_attr_arg_head() {
                    let name = self.expect_attr_arg_name()?;
                    let val = if self.eat(&Token::Colon) {
                        Some(self.parse_expression()?)
                    } else if self.check(&Token::Equal) {
                        // `key = value` is not Kāra syntax: arguments are
                        // `key: value`, like a call's named arguments.
                        let eq_span = self.current_span();
                        self.advance();
                        self.error_at(
                            &format!(
                                "attribute arguments are written `{name}: value`, not \
                                 `{name} = value`"
                            ),
                            eq_span,
                        );
                        let name_end = self.tokens[self.pos - 2].span.offset
                            + self.tokens[self.pos - 2].span.length;
                        self.fix_edits.insert(
                            crate::resolver::SpanKey::from_span(&eq_span),
                            crate::resolver::TextEdit {
                                offset: name_end,
                                length: eq_span.offset + eq_span.length - name_end,
                                replacement: ":".to_string(),
                            },
                        );
                        Some(self.parse_expression()?)
                    } else {
                        None
                    };
                    (Some(name), val)
                } else if name == "repr" && self.at_kw("transparent") {
                    // `#[repr(transparent)]` — `transparent` is a reserved keyword
                    // (it also introduces a `transparent effect` declaration), so
                    // `parse_expression()` would reject it. Inside a `repr`
                    // attribute the token is the layout claim, not the keyword, so
                    // accept it as the bare identifier the downstream repr
                    // consumers expect (`#[repr(transparent)]` parses like
                    // `#[repr(C)]` / `#[repr(packed)]`). See design.md §
                    // `#[repr(transparent)]` for distinct-type FFI.
                    let kw_start = self.current_span();
                    self.advance();
                    (
                        None,
                        Some(Expr {
                            id: crate::ids::NodeId::DUMMY,
                            span: self.span_from(&kw_start),
                            kind: ExprKind::Identifier("transparent".to_string()),
                        }),
                    )
                } else {
                    (None, Some(self.parse_expression()?))
                };
                args.push(AttrArg {
                    name: arg_name,
                    value,
                    span: self.span_from(&arg_start),
                });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RightParen)?;
            (args, None)
        } else {
            (Vec::new(), None)
        };

        self.expect(&Token::RightBracket)?;

        // Slice 6 of the lint-level-attributes entry
        // (`docs/implementation_checklist/phase-5-diagnostics.md` §
        // "Lint level attributes" slice 6) + slice 5 of the
        // `unsafe_op_in_unsafe_fn` epic. `unsafe_op_in_unsafe_fn` is a
        // *hard rule*, not a lint — the central lint registry in
        // `src/lints.rs` intentionally excludes it. Kāra is greenfield
        // and there is no migration story, so all four lint-level
        // attributes (`#[allow]` / `#[warn]` / `#[deny]` / `#[expect]`)
        // are rejected uniformly on the rule with
        // `error[E_LINT_LEVEL_ON_HARD_RULE]`. The diagnostic redirects
        // the author to the actual fix: wrap the offending operation
        // in an `unsafe { ... }` block (with a `// Safety:` comment
        // per the `undocumented_unsafe` lint).
        //
        // Recognised in two surface forms — positional
        // (`#[allow(unsafe_op_in_unsafe_fn)]`, the form anyone would
        // write) and named (`#[allow(name = unsafe_op_in_unsafe_fn)]`,
        // theoretical only) — both are caught. Matching the four
        // attribute names by bare-string keeps the rejection
        // synchronous with the parser surface even though the lint
        // registry is the authoritative list elsewhere — we cannot
        // call `LintLevel::from_attr_name` from inside `ast::*`
        // expression-walk code without a circular import, and the
        // four names are a fixed v1 surface per the spec.
        if path.len() == 1
            && matches!(name.as_str(), "allow" | "warn" | "deny" | "expect")
            && args.iter().any(|a| {
                a.name.as_deref() == Some("unsafe_op_in_unsafe_fn")
                    || a.value
                        .as_ref()
                        .map(|v| {
                            matches!(&v.kind, ExprKind::Identifier(n) if n == "unsafe_op_in_unsafe_fn")
                        })
                        .unwrap_or(false)
            })
        {
            self.error(&format!(
                "error[E_LINT_LEVEL_ON_HARD_RULE]: \
                 `#[{name}(unsafe_op_in_unsafe_fn)]` is not accepted — \
                 `unsafe_op_in_unsafe_fn` is a hard rule, not a lint, \
                 so none of `#[allow]` / `#[warn]` / `#[deny]` / \
                 `#[expect]` apply (Kāra is greenfield; there is no \
                 migration story). Wrap the offending operation in an \
                 `unsafe {{ ... }}` block instead, and add a \
                 `// Safety: ...` comment above the block per the \
                 `undocumented_unsafe` lint."
            ));
        }

        // Phase-10: `#[target(...)]` argument validation — parse-level
        // per the tracker/spec. Grammar: comma-separated bare target
        // names, each optionally wrapped in `not(...)`; names from the
        // CLOSED v1 set; no general boolean logic (mixed positive +
        // negative lists are rejected — the combination has no defined
        // v1 semantics).
        if path.len() == 1 && name == "target" {
            if args.is_empty() {
                self.error(
                    "`#[target(...)]` needs at least one target name — \
                     e.g. `#[target(native)]` or `#[target(not(gpu))]`",
                );
            }
            let mut saw_positive = false;
            let mut saw_negative = false;
            for arg in &args {
                let classified = arg
                    .value
                    .as_ref()
                    .filter(|_| arg.name.is_none())
                    .and_then(crate::target::classify_target_arg);
                match classified {
                    Some((target_name, negated)) => {
                        if !negated && crate::target::later_track(&target_name).is_some() {
                            self.later_track_target_gates
                                .push((arg.span, target_name.clone()));
                        }
                        if !crate::target::V1_TARGETS.contains(&target_name.as_str()) {
                            self.errors.push(super::ParseError {
                                kind: crate::parser::ParseErrorKind::Syntax,
                                message: format!(
                                    "unknown target `{target_name}` in `#[target(...)]` — \
                                     the target set is closed: {}",
                                    crate::target::V1_TARGETS.join(", "),
                                ),
                                span: arg.span,
                            });
                        }
                        if negated {
                            saw_negative = true;
                        } else {
                            saw_positive = true;
                        }
                    }
                    None => {
                        self.errors.push(super::ParseError {
                            kind: crate::parser::ParseErrorKind::Syntax,
                            message: "invalid `#[target(...)]` argument — expected a bare \
                                      target name or `not(<target>)`; no general boolean \
                                      logic is supported (syntax.md § 8)"
                                .to_string(),
                            span: arg.span,
                        });
                    }
                }
            }
            if saw_positive && saw_negative {
                self.error(
                    "`#[target(...)]` cannot mix positive and negated names in one \
                     list — the combination has no defined semantics; use either \
                     `#[target(a, b)]` or `#[target(not(a), not(b))]`",
                );
            }
        }

        let attr = Attribute {
            span: self.span_from(&start),
            path,
            path_spans,
            args,
            string_value,
            effect_args: Vec::new(),
        };
        if attr.is_bare("cfg") {
            self.cfg_not_implemented(&attr);
        }
        Some(attr)
    }

    /// `#[cfg(...)]` is the spelling design.md § 4 gives conditional
    /// compilation, not implemented yet: the interim `#[target(...)]` gates
    /// an item on one target, so the error points there, with a fix when the
    /// attribute is exactly `#[cfg(target: "<name>")]` (B-2026-11-15-53).
    /// It read as an unknown attribute whose help said to write
    /// `#[diagnostic::cfg]`, and its twin on another target as a duplicate
    /// definition. Reported here, where every item is still present, so one
    /// check reports and one fix rewrites every `cfg`, whatever target it
    /// names.
    fn cfg_not_implemented(&mut self, attr: &Attribute) {
        let target = crate::target::cfg_target_name(attr);
        let spelled = target.as_deref().unwrap_or("native");
        self.errors.push(super::ParseError {
            kind: crate::parser::ParseErrorKind::ReservedSyntax,
            message: format!(
                "`#[cfg(...)]` is not implemented yet — gate the item on one target with \
                 `#[target({spelled})]` (design.md § 4: `#[target]` is the interim spelling of \
                 `#[cfg(target: ...)]`)"
            ),
            span: attr.span,
        });
        if let Some(t) = target {
            self.fix_edits.insert(
                crate::resolver::SpanKey::from_span(&attr.span),
                crate::resolver::TextEdit {
                    offset: attr.span.offset,
                    length: attr.span.length,
                    replacement: format!("#[target({t})]"),
                },
            );
        }
    }

    /// The argument list of `#[no_effect(...)]` — comma-separated effect
    /// verbs, parsed by the same routine the `with` clause uses.
    ///
    /// Recovery is deliberate: an unparseable verb consumes tokens up to the
    /// next `,` or `)` so one typo does not cascade into "expected item"
    /// errors for the whole rest of the file. `attr_span` is the `#`, so an
    /// empty list blames the attribute rather than whatever followed it.
    fn parse_no_effect_args(&mut self, attr_span: &Span) -> Vec<EffectVerb> {
        let mut verbs = Vec::new();
        let mut bad_verb = false;
        while !self.check(&Token::RightParen) && !self.is_at_end() {
            match self.try_parse_effect_verb() {
                Some(v) => verbs.push(v),
                None => {
                    let bad = self.current_span();
                    bad_verb = true;
                    self.error_at(
                        "error[E_NO_EFFECT_BAD_VERB]: `#[no_effect(...)]` takes effect \
                         verbs — `allocates(Heap)`, `panics`, `blocks`, `reads(Config)`. \
                         See design.md § `#[no_effect]`.",
                        bad,
                    );
                    while !self.check(&Token::Comma)
                        && !self.check(&Token::RightParen)
                        && !self.is_at_end()
                    {
                        self.advance();
                    }
                }
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RightParen);
        // A list whose only verbs were refused already has its error; it
        // is not also "empty" (B-2026-11-16-303).
        if verbs.is_empty() && !bad_verb {
            self.error_at(
                "error[E_NO_EFFECT_EMPTY]: `#[no_effect]` requires at least one effect \
                 verb — `#[no_effect(allocates(Heap))]`. An empty list forbids nothing, \
                 so it is a silent no-op rather than the guarantee it looks like.",
                *attr_span,
            );
        }
        verbs
    }

    /// Parse the `#[unsafe(NAME)]` / `#[unsafe(NAME("string"))]` wrap.
    /// `start` is the span of the leading `#`. The opening `#[` has
    /// already been consumed; the current token is `unsafe`.
    ///
    /// Currently the only inner names accepted are `no_mangle` and
    /// `link_section("name")` (per design.md § Linker Control Attributes).
    /// Any other inner name is rejected with a focused diagnostic — `used`
    /// in particular stays plain (`#[used]`) and is rejected here so a
    /// reader writing `#[unsafe(used)]` gets a helpful redirect rather
    /// than silent acceptance.
    ///
    /// The wrap is unwrapped at parse time: the resulting `Attribute`
    /// has `name == "no_mangle"` or `name == "link_section"` so existing
    /// downstream consumers (codegen `apply_linker_attrs`) keep working
    /// unchanged. The formatter re-emits the wrap on output.
    fn parse_unsafe_wrapped_attribute(&mut self, start: Span) -> Option<Attribute> {
        self.expect(&Token::Unsafe)?;
        self.expect(&Token::LeftParen)?;
        let inner_span = self.current_span();
        let inner_name = self.expect_identifier()?;

        let attr_string_value = match inner_name.as_str() {
            "no_mangle" => {
                // No further arguments accepted inside the wrap.
                None
            }
            "link_section" => {
                self.expect(&Token::LeftParen)?;
                let s = match self.peek_token_ref() {
                    Token::StringLiteral(s) => {
                        let s = s.clone();
                        self.advance();
                        s
                    }
                    _ => {
                        self.error(
                            "expected a string literal section name inside \
                             `#[unsafe(link_section(...))]`, e.g. \
                             `#[unsafe(link_section(\".init_array\"))]`",
                        );
                        return None;
                    }
                };
                self.expect(&Token::RightParen)?;
                Some(s)
            }
            _ => {
                self.error(&format!(
                    "unknown attribute inside `#[unsafe(...)]`: `{inner_name}`. The \
                     `#[unsafe(...)]` wrap is reserved for soundness-affecting linker \
                     attributes — `no_mangle` and `link_section(\"...\")`. Plain \
                     attributes (e.g. `#[used]`, `#[kara_name(\"...\")]`) \
                     are written without the wrap. \
                     See design.md § Linker Control Attributes."
                ));
                return None;
            }
        };

        self.expect(&Token::RightParen)?;
        self.expect(&Token::RightBracket)?;

        Some(Attribute {
            span: self.span_from(&start),
            path: vec![inner_name],
            path_spans: vec![inner_span],
            args: Vec::new(),
            string_value: attr_string_value,
            effect_args: Vec::new(),
        })
    }
}
