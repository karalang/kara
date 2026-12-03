//! Item-level parsing: the `parse_item` dispatcher + every concrete
//! item form.
//!
//! Houses the full Item grammar: functions (`parse_function`,
//! `parse_fn_params`, `parse_param`, `parse_param_pattern`), data
//! types (`parse_struct_def`, `parse_struct_fields`, `parse_enum_def`,
//! `parse_variant`, `parse_layout_def`, `parse_layout_field_list`),
//! trait surface (`parse_marker_trait`, `parse_trait_or_alias`,
//! `parse_trait_def_tail`, `parse_trait_alias_tail`,
//! `parse_assoc_type_decl`, `parse_trait_method`, `parse_impl_block`,
//! `parse_assoc_type_binding`), effect declarations
//! (`parse_effect_decl`, `parse_effect_group_body`,
//! `parse_optional_effect_list`, `parse_effect_list`,
//! `parse_resource`), module surface (`import_item`,
//! `parse_import_decl`, `parse_import_subtree`,
//! `group_import_leaves`,
//! `parse_const_decl`, `parse_alias_decl`,
//! `parse_independent_decl`, `parse_type_alias`,
//! `parse_distinct_type`), and extern blocks
//! (`parse_unsafe_extern_block`, `parse_extern_block_item_fn`,
//! `parse_extern_block_item_opaque_type`).
//!
//! Lives in a sibling `impl super::Parser` block.

use crate::ast::*;
use crate::lexer::IdentClass;
use crate::token::{Span, Token};

use super::{render_type_for_diagnostic, FnContext, ParseError};

impl super::Parser {
    // ── Items ────────────────────────────────────────────────────

    /// Another language's function keyword at an item head (`func main() {`,
    /// `def main():`, `function f(`): one diagnostic naming Kāra's `fn`
    /// instead of an `expected ;` per word (B-2026-11-07-40). Go's and
    /// JavaScript's are fixed to `fn` and parsed as a function; Python's
    /// body is indentation, not braces, so `def` gets no fix and its
    /// indented lines are skipped. `false` when the item was consumed.
    fn foreign_fn_keyword(&mut self) -> bool {
        let Token::Identifier { name, .. } = self.peek_token_ref() else {
            return true;
        };
        let word = name.clone();
        // Python's `class Name { .. }` with braces is a struct
        // (B-2026-11-20-74): its fields are Kāra's, written `x: T`.
        if word == "class"
            && matches!(self.peek_token_at(1), Token::Identifier { .. })
            && self.peek_token_at(2) == Token::LeftBrace
            && self.class_has_methods()
        {
            // Java's, C#'s and JavaScript's class, with methods and a
            // constructor (B-2026-11-24-8): its Kāra form is a struct and an
            // `impl`, two items, so it is told and skipped whole.
            let span = self.current_span();
            self.error_at(
                "`class` is Java's, C#'s and JavaScript's: Kāra declares the data with \
                 `struct Name { x: T }` and the methods in `impl Name { fn m(self) { .. } }`; \
                 a constructor is a function of the `impl`, `fn new(x: T) -> Name`, and a \
                 function needs no class around it",
                span,
            );
            self.skip_class();
            return false;
        }
        if word == "class"
            && matches!(self.peek_token_at(1), Token::Identifier { .. })
            && self.peek_token_at(2) == Token::LeftBrace
        {
            let span = self.current_span();
            self.error_at(
                "`class` is Python: Kāra declares a type with `struct Name { x: T }` and \
                 its methods in an `impl Name { .. }` block",
                span,
            );
            self.fix_edits.insert(
                crate::resolver::SpanKey::from_span(&span),
                crate::resolver::TextEdit {
                    offset: span.offset,
                    length: span.length,
                    replacement: "struct".to_string(),
                },
            );
            self.tokens[self.pos].token = Token::Struct;
            return true;
        }
        if !matches!(word.as_str(), "func" | "def" | "function" | "fun")
            || !matches!(self.peek_token_at(1), Token::Identifier { .. })
            || self.peek_token_at(2) != Token::LeftParen
        {
            return true;
        }
        let span = self.current_span();
        if word == "def" {
            self.error_at(
                "`def` is Python: Kāra declares a function with `fn name(x: T) -> R { .. }`, \
                 its body in braces, not indented after a `:`",
                span,
            );
            // Skip the definition: its head line and its indented body.
            let line = span.line;
            self.advance();
            while !self.is_at_end() {
                let at = self.current_span();
                if at.line != line && at.column == 1 {
                    break;
                }
                self.advance();
            }
            return false;
        }
        let lang = if word == "func" {
            "Go and Swift"
        } else {
            "JavaScript or Kotlin"
        };
        self.error_at(
            &format!("`{word}` is {lang}: Kāra declares a function with `fn`"),
            span,
        );
        self.fix_edits.insert(
            crate::resolver::SpanKey::from_span(&span),
            crate::resolver::TextEdit {
                offset: span.offset,
                length: span.length,
                replacement: "fn".to_string(),
            },
        );
        self.tokens[self.pos].token = Token::Fn;
        true
    }

    /// Eat a `pub`, and refuse Rust's scoped forms after it with the Kāra
    /// visibility that covers them: `pub(crate)`, `pub(super)` and
    /// `pub(in path)` are deleted (the default is the whole package), and
    /// `pub(self)` becomes `private`. Whether the item is `pub`; after a
    /// `pub(self)`, the next token is the `private` the fix writes.
    pub(crate) fn eat_pub(&mut self) -> bool {
        if !self.check(&Token::Pub) {
            return false;
        }
        if self.peek_token_at(1) != Token::LeftParen {
            self.advance();
            return true;
        }
        let scope = match self.peek_token_ref_at(2) {
            Token::Identifier { name, .. } if name == "crate" || name == "super" => name.clone(),
            Token::SelfValue => "self".to_string(),
            Token::In => "in".to_string(),
            _ => {
                self.advance();
                return true;
            }
        };
        let close = (self.pos + 3..(self.pos + 12).min(self.tokens.len()))
            .find(|&i| self.tokens[i].token == Token::RightParen);
        let Some(close) = close else {
            self.advance();
            return true;
        };
        let start = self.current_span();
        let end = self.tokens[close].span;
        let span = Span {
            length: end.offset + end.length - start.offset,
            ..start
        };
        let written = if scope == "in" {
            "pub(in ..)".to_string()
        } else {
            format!("pub({scope})")
        };
        if scope == "self" {
            self.error_at(
                &format!(
                    "`{written}` is Rust: Kāra limits an item to its directory with `private`"
                ),
                span,
            );
            self.fix_edits.insert(
                crate::resolver::SpanKey::from_span(&span),
                crate::resolver::TextEdit {
                    offset: span.offset,
                    length: span.length,
                    replacement: "private".to_string(),
                },
            );
            self.tokens[close].token = Token::Private;
            self.pos = close;
        } else {
            self.error_at(
                &format!(
                    "`{written}` is Rust: a Kāra item is visible to its whole package \
                     by default, so it needs no marker (`pub` exports it from the package, \
                     `private` keeps it to its directory)"
                ),
                span,
            );
            self.record_token_range_deletion(self.pos, close + 1, &span);
            self.pos = close + 1;
        }
        false
    }

    /// The start of the declaration whose keyword is at `keyword`: its
    /// first modifier (`pub`, `private`, `shared`) on the same line, else
    /// the keyword (B-2026-11-24-39).
    fn item_head_on(&mut self, keyword: &Span) -> Span {
        match self.item_head.take() {
            Some(h) if h.line == keyword.line && h.offset <= keyword.offset => h,
            _ => *keyword,
        }
    }

    pub(crate) fn parse_item(&mut self) -> Option<Item> {
        // Collect any leading `///` doc-comment tokens. The text gets
        // attached to the next item via `take_pending_doc` at the
        // item-construction site.
        self.collect_leading_doc_comments();
        let attributes = self.parse_attributes();
        self.mend_ts_java_item_forms();
        self.item_head = Some(self.current_span());
        // Visibility keyword: `pub` OR `private`, never both.
        let is_pub = self.eat_pub();
        let is_private = if !is_pub {
            self.eat(&Token::Private)
        } else if self.check(&Token::Private) {
            // `pub private` is a user mistake — be loud about it.
            self.error("cannot combine `pub` and `private` on the same item");
            self.advance();
            false
        } else {
            false
        };
        if is_private && self.check(&Token::Pub) {
            self.error("cannot combine `private` and `pub` on the same item");
            self.advance();
        }
        self.mend_go_item_forms();
        if !self.foreign_fn_keyword() {
            return None;
        }

        match self.peek_token_ref() {
            Token::Fn => Some(Item::Function(
                self.parse_function(attributes, is_pub, is_private, false, false)?,
            )),
            // `comptime fn ...` / `comptime unsafe fn ...` — the declaration
            // form of the comptime keyword (deferred.md § Comptime, form 1).
            // Mirrors the `unsafe`-dispatch shape above: peek past `comptime`
            // and route to `parse_function` with `is_comptime = true`.
            Token::Comptime => match self.peek_token_at(1) {
                Token::Fn => {
                    self.advance(); // consume `comptime`
                    Some(Item::Function(self.parse_function(
                        attributes, is_pub, is_private, false, true,
                    )?))
                }
                Token::Unsafe if self.peek_token_ref_at(2) == &Token::Fn => {
                    self.advance(); // consume `comptime`
                    self.advance(); // consume `unsafe`
                    Some(Item::Function(self.parse_function(
                        attributes, is_pub, is_private, true, true,
                    )?))
                }
                _ => {
                    self.error(
                        "expected `fn` after `comptime` at module scope — `comptime` may \
                         only prefix a `comptime fn` declaration (or be used as a \
                         `comptime { ... }` block expression / `comptime` parameter prefix).",
                    );
                    self.advance(); // consume `comptime` for recovery
                    None
                }
            },
            Token::Struct => Some(Item::StructDef(
                self.parse_struct_def(attributes, is_pub, is_private, false, false, None)?,
            )),
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "union"
                && matches!(self.peek_token_ref_at(1), Token::Identifier { .. }) =>
            {
                Some(Item::UnionDef(
                    self.parse_union_def(attributes, is_pub, is_private)?,
                ))
            }
            Token::Enum => Some(Item::EnumDef(
                self.parse_enum_def(attributes, is_pub, is_private, false, false)?,
            )),
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "shared"
                && matches!(self.peek_token_ref_at(1), Token::Struct | Token::Enum) =>
            {
                let shared_kw_span = self.current_span();
                self.advance();
                match self.peek_token_ref() {
                    Token::Struct => Some(Item::StructDef(self.parse_struct_def(
                        attributes,
                        is_pub,
                        is_private,
                        true,
                        false,
                        Some(shared_kw_span),
                    )?)),
                    Token::Enum => Some(Item::EnumDef(
                        self.parse_enum_def(attributes, is_pub, is_private, true, false)?,
                    )),
                    _ => {
                        self.error("Expected 'struct' or 'enum' after 'shared'");
                        None
                    }
                }
            }
            // `sync struct` / `sync enum` (spelled `par struct` / `par enum`
            // before Amendment 6, which still parses, as an error with a fix)
            // — the design's mechanism for
            // *intentional* concurrent struct sharing (always Arc; every `mut`
            // field constrained to `Atomic[T]` / `Mutex[T]`; cross-task-safe by
            // definition per design.md § "Part 5b: Concurrent Shared Types").
            // Mirrors the `Token::Shared` arm: consume `par`, then parse the
            // following `struct` / `enum` with `is_par = true`. The `par`
            // keyword span is threaded into `kind_keyword_span` (struct only)
            // for fix-it rewrites. Field-constraint validation (`mut` fields
            // must be `Atomic[T]` / `Mutex[T]`) and `mut self` rejection run in
            // the typechecker at the definition site, not here.
            Token::Identifier {
                ref name,
                raw: false,
            } if (name == "sync"
                && matches!(self.peek_token_ref_at(1), Token::Struct | Token::Enum))
                || (name == "par"
                    && matches!(
                        self.peek_token_ref_at(1),
                        Token::Struct | Token::Enum | Token::Fn | Token::Trait | Token::Impl
                    )) =>
            {
                let par_kw_span = self.current_span();
                let keyword = name.clone();
                // Amendment 6 renamed `par struct` / `par enum` to `sync
                // struct` / `sync enum`, since `par` names the fork-join
                // constructs. The old spelling still parses, so the rest of
                // the program is checked, with a `karac fix` to `sync`.
                if keyword == "par"
                    && matches!(self.peek_token_ref_at(1), Token::Struct | Token::Enum)
                {
                    let kind = if matches!(self.peek_token_ref_at(1), Token::Struct) {
                        "struct"
                    } else {
                        "enum"
                    };
                    self.error_at(
                        &format!(
                            "`par {kind}` is now `sync {kind}` (Amendment 6): `par` names the \
                             fork-join constructs; write `sync {kind}`"
                        ),
                        par_kw_span,
                    );
                    self.fix_edits.insert(
                        crate::resolver::SpanKey::from_span(&par_kw_span),
                        crate::resolver::TextEdit {
                            offset: par_kw_span.offset,
                            length: par_kw_span.length,
                            replacement: "sync".to_string(),
                        },
                    );
                }
                self.advance(); // consume `sync` / `par`
                match self.peek_token_ref() {
                    Token::Struct => Some(Item::StructDef(self.parse_struct_def(
                        attributes,
                        is_pub,
                        is_private,
                        false,
                        true,
                        Some(par_kw_span),
                    )?)),
                    Token::Enum => Some(Item::EnumDef(
                        self.parse_enum_def(attributes, is_pub, is_private, false, true)?,
                    )),
                    _ => {
                        self.error(&format!("Expected 'struct' or 'enum' after '{keyword}'"));
                        None
                    }
                }
            }
            Token::Trait => self.parse_trait_or_alias(attributes, is_pub, is_private),
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "marker" && matches!(self.peek_token_ref_at(1), Token::Trait) => Some(
                Item::MarkerTrait(self.parse_marker_trait(attributes, is_pub, is_private)?),
            ),
            Token::Impl => Some(Item::ImplBlock(self.parse_impl_block(attributes)?)),
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "effect" && self.effect_decl_follows() => {
                self.parse_effect_decl(is_pub, false, false)
            }
            // Bare `resource Db;` — shorthand for `effect resource Db;`
            // (the form the effect-system tests and docs use). Previously
            // this had NO arm and was SILENTLY DROPPED by item recovery
            // (tolerated because the effect checker accepts resource names
            // it hasn't seen declared); script mode's statement fallback
            // would now mis-route it into the synthesized main, so parse
            // it as the item it always denoted. Same body as the
            // `effect resource` arm in `parse_effect_decl`.
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "resource"
                && matches!(self.peek_token_ref_at(1), Token::Identifier { .. }) =>
            {
                let start = self.current_span();
                self.advance();
                self.parse_effect_resource_tail(&start)
            }
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "stable" && self.at_kw_at(1, "effect") => {
                self.advance();
                // stable effect group ...
                self.parse_effect_decl(is_pub, true, false)
            }
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "transparent" && self.at_kw_at(1, "effect") => {
                self.advance();
                self.parse_effect_decl(is_pub, false, true)
            }
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "layout"
                && matches!(self.peek_token_ref_at(1), Token::Identifier { .. }) =>
            {
                let def = self.parse_layout_def(attributes, is_pub)?;
                Some(Item::LayoutDef(def))
            }
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "mod" && matches!(self.peek_token_ref_at(1), Token::Identifier { .. }) => {
                self.reject_mod_decl();
                None
            }
            // `pure` marks an extern function as effect-free; it means nothing
            // on a function with a body, whose effects are inferred or checked.
            Token::ReservedFuture("pure") if matches!(self.peek_token_ref_at(1), Token::Fn) => {
                self.error(
                    "only functions in an `extern` block take `pure`; a function with \
                     a body has the effects its body has",
                );
                self.advance();
                let f = self.parse_function(attributes, is_pub, is_private, false, false)?;
                Some(Item::Function(f))
            }
            // `use a.b.C;` was the pre-module-system spelling of `import`. It is
            // gone (design review 2026-10-07 § 3); the diagnostic carries the
            // rewrite, and the declaration is parsed as the `import` it means
            // so the rest of the file still checks.
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "use" && matches!(self.peek_token_ref_at(1), Token::Identifier { .. }) => {
                if self.reject_rust_prelude_import()
                    || self.reject_rust_rc_import()
                    || self.reject_rust_atomic_import()
                    || self.reject_rust_bound_import()
                    || self.reject_rust_thread_import()
                    || self.reject_rust_fmt_import()
                    || self.reject_rust_io_trait_import()
                    || self.reject_rust_fs_io_import()
                    || self.reject_rust_regex_import()
                    || self.reject_rust_unix_fs_import()
                    || self.reject_rust_c_type_import()
                {
                    return None;
                }
                let use_span = self.current_span();
                self.error_at(
                    "`use` is not Kāra syntax; write `import` (`import a.b.C;`)",
                    use_span,
                );
                self.fix_edits.insert(
                    crate::resolver::SpanKey::from_span(&use_span),
                    crate::resolver::TextEdit {
                        offset: use_span.offset,
                        length: use_span.length,
                        replacement: "import".to_string(),
                    },
                );
                self.import_item(is_pub)
            }
            Token::Import => {
                if self.reject_rust_prelude_import()
                    || self.reject_rust_rc_import()
                    || self.reject_rust_atomic_import()
                    || self.reject_rust_bound_import()
                    || self.reject_rust_thread_import()
                    || self.reject_rust_fmt_import()
                    || self.reject_rust_io_trait_import()
                    || self.reject_rust_fs_io_import()
                    || self.reject_rust_regex_import()
                    || self.reject_rust_unix_fs_import()
                    || self.reject_rust_c_type_import()
                {
                    return None;
                }
                self.import_item(is_pub)
            }
            // Rust's `static NAME: T = v;` is a `const` (B-2026-11-20-15): the
            // keyword used to read as an expression statement, and the fix
            // inserted `;`s into the item. `static mut` is a mutable global,
            // which Kāra does not have, so it gets no fix.
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "static"
                && (matches!(self.peek_token_ref_at(1), Token::Identifier { .. })
                    && matches!(self.peek_token_ref_at(2), Token::Colon)
                    || matches!(self.peek_token_ref_at(1), Token::Mut)) =>
            {
                let at = self.current_span();
                if matches!(self.peek_token_ref_at(1), Token::Mut) {
                    let mut_end = self.tokens[self.pos + 1].span;
                    let whole = Span {
                        length: mut_end.offset + mut_end.length - at.offset,
                        ..at
                    };
                    self.error_at(
                        "`static mut` is Rust's mutable global -- Kāra has no mutable \
                         globals: pass the value to the functions that change it (a `mut \
                         ref` parameter), or hold it in a `shared struct` they share",
                        whole,
                    );
                    self.advance();
                } else {
                    self.error_at(
                        "`static` is Rust's -- a Kāra global is a `const`: write `const`",
                        at,
                    );
                    self.fix_edits.insert(
                        crate::resolver::SpanKey::from_span(&at),
                        crate::resolver::TextEdit {
                            offset: at.offset,
                            length: at.length,
                            replacement: "const".to_string(),
                        },
                    );
                }
                self.tokens[self.pos].token = Token::Const;
                let decl = self.parse_const_decl(attributes, is_pub, is_private)?;
                Some(Item::ConstDecl(decl))
            }
            Token::Const => {
                let decl = self.parse_const_decl(attributes, is_pub, is_private)?;
                Some(Item::ConstDecl(decl))
            }
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "alias"
                && matches!(self.peek_token_ref_at(1), Token::Identifier { .. }) =>
            {
                let decl = self.parse_alias_decl()?;
                Some(Item::AliasDecl(decl))
            }
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "independent"
                && matches!(self.peek_token_ref_at(1), Token::Identifier { .. }) =>
            {
                let decl = self.parse_independent_decl()?;
                Some(Item::IndependentDecl(decl))
            }
            Token::Unsafe => {
                // `unsafe` at module scope prefixes one of:
                //   - `unsafe extern "ABI" { ... }` block (FFI trust boundary)
                //   - `unsafe fn name(...) { ... }` (declaration-side
                //     precondition: callers must wrap calls to this fn in
                //     `unsafe { ... }` per the `unsafe_op_in_unsafe_fn`
                //     rule, which also requires unsafe ops INSIDE the
                //     body to be wrapped even when the outer fn is
                //     `unsafe fn`)
                // Dispatch is by lookahead at the token after `unsafe`.
                match self.peek_token_at(1) {
                    Token::Extern => {
                        let decl =
                            self.parse_unsafe_extern_block(attributes, is_pub, is_private)?;
                        Some(Item::ExternBlock(decl))
                    }
                    Token::Fn => {
                        self.advance(); // consume `unsafe`
                        Some(Item::Function(self.parse_function(
                            attributes, is_pub, is_private, true, false,
                        )?))
                    }
                    _ => {
                        self.error(
                            "expected `extern` or `fn` after `unsafe` at module scope — \
                             `unsafe` may only prefix an `unsafe extern \"ABI\" { ... }` \
                             block or an `unsafe fn` declaration.",
                        );
                        self.advance(); // consume `unsafe` for recovery
                        None
                    }
                }
            }
            Token::Extern => {
                // Two module-scope `extern` shapes are distinguished by
                // lookahead past the ABI string:
                //
                //   extern "ABI" fn name(...) { body }  → an *export*
                //     definition (a Kāra body callable from C). This IS
                //     a definition — the compiler owns the body, so no
                //     `unsafe` trust boundary is required (the dual of a
                //     foreign *import*, which does need `unsafe extern`).
                //     See design.md § Panic Semantics at the FFI Boundary.
                //
                //   extern "ABI" { ... }  /  extern "ABI" fn name(...);
                //     → a bare foreign *import* — no longer accepted at
                //     module scope; imports must live inside an
                //     `unsafe extern "ABI" { ... }` block (the trust
                //     boundary the programmer asserts at).
                if matches!(self.peek_token_ref_at(1), Token::StringLiteral(_))
                    && matches!(self.peek_token_ref_at(2), Token::Fn)
                    && self.extern_fn_has_body()
                {
                    self.parse_extern_export_fn(attributes, is_pub, is_private)
                        .map(Item::Function)
                } else if matches!(self.peek_token_ref_at(1), Token::StringLiteral(_))
                    && matches!(self.peek_token_ref_at(2), Token::LeftBrace)
                {
                    // Rust's `extern "C" { .. }` block: the same block with
                    // the trust boundary written, which the fix inserts, and
                    // the block parses as the `unsafe extern` it means.
                    let at = self.current_span();
                    self.error_at(
                        "a foreign-import block is written `unsafe extern \"ABI\" { ... }` \
                         in Kāra: the `unsafe` marks the trust boundary at which the \
                         programmer asserts the foreign signatures, ABI and effects \
                         (design.md § FFI > `unsafe extern { ... }` block requirement)",
                        at,
                    );
                    self.fix_edits.insert(
                        crate::resolver::SpanKey::from_span(&at),
                        crate::resolver::TextEdit {
                            offset: at.offset,
                            length: 0,
                            replacement: "unsafe ".to_string(),
                        },
                    );
                    self.tokens.insert(self.pos, Self::synth(Token::Unsafe, at));
                    self.parse_unsafe_extern_block(attributes, is_pub, is_private)
                        .map(Item::ExternBlock)
                } else {
                    // `extern "ABI" fn name(...);` (semicolon, no body) is a
                    // bare foreign *import* declaration — still rejected;
                    // imports must live inside `unsafe extern { ... }`.
                    self.error_bare_extern_at_module_scope();
                    None
                }
            }
            // `host fn name(...) [-> T] with ...;` — target-neutral
            // host-function declaration, phase-10 per `syntax.md § 3.16`.
            // Unlike `extern`, host fns are module-scope items (no
            // `unsafe { }` block): the trust assertion lives in the
            // REQUIRED `with` clause, and the compiler owns the
            // target-specific lowering.
            //
            // `host` is a CONTEXTUAL keyword (same mechanism as `test`
            // above): only `host` immediately followed by `fn` at item
            // position dispatches here. Everywhere else `host` stays an
            // ordinary identifier — it is the single most common
            // networking parameter name (`create_server(host: String,
            // port: u16)`), and Kāra's v1 is backend-first; hard-reserving
            // it would wound exactly the programs the language targets.
            Token::Identifier { ref name, .. }
                if name == "host" && matches!(self.peek_token_ref_at(1), Token::Fn) =>
            {
                let decl = self.parse_host_function(attributes, is_pub, is_private)?;
                Some(Item::ExternFunction(decl))
            }
            Token::Identifier {
                ref name,
                raw: false,
            } if name == "distinct" && matches!(self.peek_token_ref_at(1), Token::Type) => {
                let def = self.parse_distinct_type(attributes, is_pub, is_private)?;
                Some(Item::DistinctType(def))
            }
            Token::Type => {
                let def = self.parse_type_alias(attributes, is_pub, is_private)?;
                Some(Item::TypeAlias(def))
            }
            Token::Let => {
                // Script mode (design.md § Script mode, phase-8 Q7): a
                // top-level `let` whose binding name is Value-class
                // (lowercase — `let x = ...`), or whose pattern is not a
                // plain name (`let (a, b) = ...`), is a SCRIPT STATEMENT,
                // not a module-level const binding. Return `None` without
                // an error so `parse_program`'s statement fallback collects
                // it into the synthesized `fn main`. Const-class
                // (SCREAMING_SNAKE) names keep the existing ModuleBinding
                // path; Type-class names also stay on it so E_MODULE_LET's
                // `const` fix, which renames to SCREAMING_SNAKE_CASE, fires
                // for the module-const-with-wrong-case mistake
                // (B-2026-11-17-125). Guarded on a bare `let` (no attributes
                // / visibility — those unambiguously mean a module binding
                // was intended).
                if attributes.is_empty() && !is_pub && !is_private {
                    let name_tok = if matches!(self.peek_token_ref_at(1), Token::Mut) {
                        self.peek_token_at(2)
                    } else {
                        self.peek_token_at(1)
                    };
                    let is_script_let = match &name_tok {
                        Token::Identifier { name, .. } => matches!(
                            crate::lexer::classify_ident(name),
                            crate::lexer::IdentClass::Value
                        ),
                        // Non-identifier pattern head (tuple destructure,
                        // etc.) — never a module binding shape.
                        _ => true,
                    };
                    if is_script_let {
                        return None;
                    }
                }
                let decl = self.parse_module_binding(attributes, is_pub, is_private)?;
                Some(Item::ModuleBinding(decl))
            }
            // `test "name" { body }` — top-level test-case declaration
            // per design.md § Testing. A 3-token lookahead pins the
            // shape (`test` IDENT + string literal + `{`) so a bare
            // `test` identifier in any other position keeps parsing
            // as an expression / call / etc. — there is no `test`
            // keyword token. See `Item::TestCase`.
            Token::Identifier { ref name, .. }
                if name == "test"
                    && matches!(self.peek_token_ref_at(1), Token::StringLiteral(_))
                    && matches!(self.peek_token_ref_at(2), Token::LeftBrace) =>
            {
                if is_pub || is_private {
                    self.error(
                        "test cases cannot have a visibility modifier — \
                         `pub` / `private` are meaningless because test \
                         cases are not callables",
                    );
                }
                let case = self.parse_test_case(attributes)?;
                Some(Item::TestCase(case))
            }
            _ => {
                if !attributes.is_empty() || is_pub || is_private {
                    self.error("Expected item declaration after attributes/pub/private");
                }
                None
            }
        }
    }

    // ── Functions ────────────────────────────────────────────────

    pub(super) fn parse_function(
        &mut self,
        attributes: Vec<Attribute>,
        is_pub: bool,
        is_private: bool,
        is_unsafe: bool,
        is_comptime: bool,
    ) -> Option<Function> {
        let start = self.current_span();
        let member = std::mem::replace(&mut self.member_fn_name, false);
        self.expect(&Token::Fn)?;
        let name = if member {
            self.expect_method_name()?
        } else {
            self.expect_identifier()?
        };
        let name_span = self.span_from(&start);
        self.check_ident_class(&name, IdentClass::Value, "fn", name_span);
        // Take the item-level doc *before* descending into the param list —
        // per-param doc collection inside `parse_fn_params` would otherwise
        // overwrite it.
        let doc_comment = self.take_pending_doc();
        let generics_from = self.pos;
        let generic_params = self.parse_optional_generic_params();
        let generics_to = self.pos;
        let effect_vars = self.push_effect_scope(generic_params.as_ref());

        self.expect(&Token::LeftParen)?;
        self.fn_context_stack.push(FnContext::Function);
        // Cleared before the receiver parse so a previous function's `frozen
        // self` can never leak into this one, and taken immediately after.
        self.frozen_self_consumed = false;
        self.own_self_consumed = false;
        let m0 = self.pattern_muts.len();
        let (self_param, self_span, params) = self.parse_fn_params()?;
        // `(mut a, b): (i64, i64)` (B-2026-11-04-76): fixed in the body.
        let muts = self.take_pattern_muts(m0);
        let self_is_frozen = std::mem::take(&mut self.frozen_self_consumed);
        let self_is_own = std::mem::take(&mut self.own_self_consumed);
        self.fn_context_stack.pop();
        self.expect(&Token::RightParen)?;
        let close = self.tokens[self.pos.saturating_sub(1)].span;
        self.mend_ts_result_colon();
        self.mend_go_result_without_arrow(close);
        self.mend_python_none_result();

        let return_type = if self.eat(&Token::Arrow) {
            Some(self.parse_return_type()?)
        } else {
            None
        };

        let effects = self.parse_optional_effect_list(&effect_vars);
        let requires = self.parse_requires_clauses();
        let ensures = self.parse_ensures_clauses();
        let bounds_before = self.rust_fn_bounds.len();
        let where_from = self.pos;
        let where_clause = self.parse_optional_where_clause();
        if self.rust_fn_bounds.len() > bounds_before {
            let bounds = self.rust_fn_bounds.split_off(bounds_before);
            self.move_rust_fn_bounds(
                bounds,
                (generics_from, generics_to),
                &params,
                (where_from, self.pos),
            );
        }
        let mut body = self.parse_block()?;
        if return_type.as_ref().is_some_and(|t| {
            !matches!(&t.kind, TypeKind::Unit | TypeKind::Error)
                && !matches!(&t.kind, TypeKind::Tuple(v) if v.is_empty())
        }) {
            self.par_for_tail(&mut body);
        }
        self.fix_pattern_muts(muts, body.span, true);
        self.effect_var_stack.pop();

        // `#[track_caller]` is a bare type-level attribute on `fn`
        // items. Set the flag at parse so codegen / runtime slices can
        // consult one bool. The attribute MUST take no arguments —
        // `#[track_caller(...)]` or `#[track_caller = "..."]` is a
        // focused diagnostic at parse time so users see the malformed
        // shape immediately rather than discovering it through silent
        // ignore. Placement validation (must be on `fn`, rejected on
        // structs / enums / traits / impl blocks / etc.) lives in the
        // resolver — mirrors the `#[non_exhaustive]` parser/resolver
        // split, so downstream tools that re-parse without a resolver
        // still see the captured attribute.
        let is_track_caller = self.scan_track_caller_attr(&attributes);
        let is_gpu = self.scan_gpu_attr(&attributes);
        let (inline_hint, is_cold) = self.scan_codegen_hint_attrs(&attributes);
        let deprecation = self.scan_deprecated_attr(&attributes);
        let unstable = self.scan_unstable_attr(&attributes);
        let lint_overrides = self.scan_lint_level_attrs(&attributes);
        let profile_compat = self.scan_profile_attr(&attributes);
        let no_effect = self.scan_no_effect_attr(&attributes);
        self.validate_target_feature_attr(&attributes, is_unsafe);
        self.validate_multiversion_attr(&attributes);

        Some(Function {
            span: self.span_from(&start),
            attributes,
            doc_comment,
            is_pub,
            is_private,
            is_unsafe,
            is_comptime,
            name,
            generic_params,
            params,
            self_param,
            self_is_frozen,
            self_is_own,
            self_span,
            return_type,
            effects,
            requires,
            ensures,
            where_clause,
            body,
            stdlib_origin: false,
            deprecation,
            unstable,
            is_track_caller,
            is_gpu,
            inline_hint,
            is_cold,
            lint_overrides,
            profile_compat,
            no_effect,
            // FFI export ABI is attached by the module-scope `extern
            // "ABI" fn` parse path after this constructor returns;
            // every other call (plain fn, `unsafe fn`, methods) leaves
            // it `None`.
            abi: None,
        })
    }

    /// Decide, by lookahead from the current `extern` token, whether an
    /// `extern "ABI" fn ...` is an *export definition* (`{ body }`, the
    /// form this parser path handles) or a bare foreign-import
    /// *declaration* (`;`-terminated, rejected). Scans forward to the
    /// first top-level `{` (→ definition) or `;` (→ declaration), tracking
    /// paren/bracket depth so the param list, a `-> Type[..]` return, and
    /// a `with reads(R)` clause don't trip the scan. Returns `false` on
    /// EOF (treated as a malformed declaration → the bare-import error).
    fn extern_fn_has_body(&self) -> bool {
        let mut i = 0;
        let mut paren = 0i32;
        let mut bracket = 0i32;
        loop {
            match self.peek_token_at(i) {
                Token::EOF => return false,
                Token::LeftParen => paren += 1,
                Token::RightParen => paren -= 1,
                Token::LeftBracket => bracket += 1,
                Token::RightBracket => bracket -= 1,
                Token::LeftBrace if paren == 0 && bracket == 0 => return true,
                Token::Semicolon if paren == 0 && bracket == 0 => return false,
                _ => {}
            }
            i += 1;
        }
    }

    /// Parse an FFI *export* definition — `[pub] extern "ABI" fn name(...)
    /// { body }`, a Kāra body exposed to C. The caller has already
    /// confirmed (by lookahead) that the next three tokens are
    /// `extern STRING fn`. Only `"C"` and `"C-unwind"` are valid export
    /// ABIs; `"host"` has its own `host fn` form, and any other ABI is a
    /// focused diagnostic. The parsed [`Function`] carries the ABI in its
    /// `abi` field so the effect checker and codegen can apply the
    /// boundary rules (design.md § Panic Semantics at the FFI Boundary).
    fn parse_extern_export_fn(
        &mut self,
        attributes: Vec<Attribute>,
        is_pub: bool,
        is_private: bool,
    ) -> Option<Function> {
        let extern_span = self.current_span();
        self.expect(&Token::Extern)?;
        let abi_span = self.current_span();
        let abi = match self.peek_token_ref() {
            Token::StringLiteral(s) => {
                let s = s.clone();
                self.advance();
                s
            }
            // Unreachable given the caller's lookahead, but keep a
            // defensive diagnostic rather than panicking.
            _ => {
                self.error("expected ABI string (e.g., \"C\") after `extern`");
                return None;
            }
        };
        match abi.as_str() {
            "C" => {}
            "C-unwind" => self.cunwind_abi_spans.push(abi_span),
            "host" => {
                self.error_at(
                    "`\"host\"` is not an FFI export ABI — use a `host fn` \
                     definition for target-neutral host bindings \
                     (`host fn name(...) with ...;`, see syntax.md § 3.16).",
                    abi_span,
                );
            }
            other => {
                // Reserved-but-unimplemented calling conventions get a
                // targeted "reserved at v1" diagnostic; only a genuinely
                // unknown ABI falls through to the generic message.
                if !self.reserved_abi_diagnostic(other, abi_span) {
                    self.error_at(
                        &format!(
                            "unsupported FFI export ABI \"{other}\" — only \"C\" \
                             and \"C-unwind\" may be used on a `extern \"ABI\" fn` \
                             definition. See design.md § Panic Semantics at the \
                             FFI Boundary."
                        ),
                        abi_span,
                    );
                }
            }
        }
        let fn_span = self.current_span();
        self.extern_export_heads.push(Span {
            offset: extern_span.offset,
            length: fn_span.offset.saturating_sub(extern_span.offset),
            line: extern_span.line,
            column: extern_span.column,
        });
        let mut func = self.parse_function(attributes, is_pub, is_private, false, false)?;
        func.abi = Some(abi);
        Some(func)
    }

    /// Scan `attributes` for `#[track_caller]`. Sets the flag when
    /// the attribute is present (in any number of occurrences — a
    /// duplicate is not a parser error, it is idempotent). Emits a
    /// focused `E_TRACK_CALLER_ARGS_NOT_PERMITTED` parse diagnostic
    /// for every offending occurrence that carries args or a string
    /// value — the attribute is bare. Diagnostic is anchored at the
    /// attribute's own span so the user can navigate directly to the
    /// malformed `#[...]`.
    /// The fix for an attribute written with arguments its form refuses:
    /// rewrite the whole `#[...]` as `#[{written}]`, keyed by the attribute's
    /// span, which the diagnostic is anchored at (B-2026-11-21-73).
    fn rewrite_attr_fix(&mut self, attr: &Attribute, written: &str) {
        let at = self
            .tokens
            .partition_point(|t| t.span.offset < attr.span.offset);
        let inner = self
            .tokens
            .get(at + 1)
            .is_some_and(|t| matches!(t.token, Token::Bang));
        self.fix_edits.insert(
            crate::resolver::SpanKey::from_span(&attr.span),
            crate::resolver::TextEdit {
                offset: attr.span.offset,
                length: attr.span.length,
                replacement: format!("#{}[{written}]", if inner { "!" } else { "" }),
            },
        );
    }

    pub(crate) fn scan_track_caller_attr(&mut self, attributes: &[Attribute]) -> bool {
        let mut present = false;
        for attr in attributes {
            if !attr.is_bare("track_caller") {
                continue;
            }
            present = true;
            if !attr.args.is_empty() || attr.string_value.is_some() {
                self.errors.push(super::ParseError {
                    kind: crate::parser::ParseErrorKind::Syntax,
                    message: "error[E_TRACK_CALLER_ARGS_NOT_PERMITTED]: \
                              `#[track_caller]` takes no arguments — \
                              the attribute redirects the panic-site \
                              location and has no configurable shape; \
                              remove the arguments"
                        .to_string(),
                    span: attr.span,
                });
                self.rewrite_attr_fix(attr, "track_caller");
            }
        }
        present
    }

    /// Scan `attributes` for `#[gpu]`. Sets the flag when the attribute
    /// is present (idempotent across duplicate occurrences). `#[gpu]` is
    /// the GPU-subset *constraint* marker (design.md § GPU Subset
    /// Constraints): it asserts the function uses only GPU-compatible
    /// features and is GPU-callable — it does not route work to the GPU.
    /// The attribute is **bare**; any args or string value
    /// (`#[gpu(...)]`, `#[gpu = "..."]`) is a focused
    /// `E_GPU_ARGS_NOT_PERMITTED` parse diagnostic anchored at the
    /// attribute span. Placement validation (must be on a `fn`; rejected
    /// on structs / enums / traits / impl blocks / etc.) lives in the
    /// resolver — mirrors the `#[track_caller]` parser/resolver split so
    /// downstream tools that re-parse without a resolver still see the
    /// captured marker. FE-1 captures the flag only; the enforcement
    /// that consumes it lands in FE-2…FE-4.
    pub(crate) fn scan_gpu_attr(&mut self, attributes: &[Attribute]) -> bool {
        let mut present = false;
        for attr in attributes {
            if !attr.is_bare("gpu") {
                continue;
            }
            present = true;
            if !attr.args.is_empty() || attr.string_value.is_some() {
                self.errors.push(super::ParseError {
                    kind: crate::parser::ParseErrorKind::Syntax,
                    message: "error[E_GPU_ARGS_NOT_PERMITTED]: \
                              `#[gpu]` takes no arguments — it is a bare \
                              constraint marker asserting the function uses \
                              only the GPU-compatible subset; remove the \
                              arguments"
                        .to_string(),
                    span: attr.span,
                });
                self.rewrite_attr_fix(attr, "gpu");
            }
        }
        present
    }

    /// Scan `attributes` for the codegen-hint attributes
    /// (`#[inline]`, `#[inline(always)]`, `#[inline(never)]`, `#[cold]`)
    /// and return the resolved `(inline_hint, is_cold)` pair. Mirrors
    /// the `#[track_caller]` parser/resolver split: arg-shape and
    /// intra-function conflicts are diagnosed here at parse so the user
    /// sees the malformed/contradictory shape immediately; placement
    /// (rejected on closures, foreign-fn decls, whole impl blocks, and
    /// non-fn items) lives in the resolver/parser-expr layers.
    ///
    /// Diagnostics emitted here:
    /// - `E_MALFORMED_ATTRIBUTE_ARGS` — `#[inline(foo)]`,
    ///   `#[inline(always, never)]`, `#[inline = "x"]`, `#[cold(...)]`.
    /// - `E_INLINE_HINT_CONFLICT` — two *different* inline-axis
    ///   attributes on one function (e.g. `#[inline]` + `#[inline(never)]`).
    ///   Repeating the *same* inline-axis attribute is tolerated here
    ///   (the general attribute checker owns `E_DUPLICATE_ATTRIBUTE`).
    /// - `E_COLD_INLINE_ALWAYS_CONFLICT` — `#[cold]` + `#[inline(always)]`.
    ///   Every other `#[cold]` + inline combination is legal.
    ///
    /// See design.md § Codegen Hint Attributes.
    /// Validate `#[target_feature(enable = "...")]` placement (design.md §
    /// Multiversioning, floor/ceiling composition). A target-feature function
    /// widens its CPU-feature set above the module baseline for its own body, so
    /// calling it on hardware lacking the feature is undefined behavior — v1
    /// therefore requires the function be `unsafe fn` (the caller asserts the
    /// target supports it; the `#[multiversion]` sugar will later provide the
    /// safe, runtime-dispatched form that relaxes this). Also rejects an
    /// empty/malformed feature list. Non-fatal — parsing continues.
    fn validate_target_feature_attr(&mut self, attributes: &[Attribute], is_unsafe: bool) {
        let Some(tf) = attributes.iter().find(|a| a.is_bare("target_feature")) else {
            return;
        };
        let span = tf.span;
        if crate::ast::target_feature_enables(attributes).is_empty() {
            self.errors.push(super::ParseError {
                kind: crate::parser::ParseErrorKind::Syntax,
                message: "error[E_TARGET_FEATURE_EMPTY]: `#[target_feature(...)]` needs at least \
                          one feature — e.g. `#[target_feature(enable: \"avx2\")]`"
                    .to_string(),
                span,
            });
            return;
        }
        if !is_unsafe {
            self.errors.push(super::ParseError {
                kind: crate::parser::ParseErrorKind::Syntax,
                message: "error[E_TARGET_FEATURE_REQUIRES_UNSAFE]: a `#[target_feature]` function \
                          widens its CPU-feature set above the baseline, so calling it on hardware \
                          without the feature is undefined — mark it `unsafe fn` (the caller \
                          asserts the target supports it)"
                    .to_string(),
                span,
            });
        }
    }

    /// Validate `#[multiversion(baseline, "avx2", "avx512f")]` (design.md §
    /// Multiversioning). It desugars to per-feature `#[target_feature]` variant
    /// clones + a `cpu.supports` dispatch thunk. Placement-independent check: the
    /// feature list must be non-empty. Scope by placement is validated separately
    /// — free functions and `self`-receiver methods are supported (any
    /// genericity); associated impl functions (no `self`) are rejected in
    /// `parse_impl_block` where the receiver context is known. Non-fatal —
    /// parsing continues.
    fn validate_multiversion_attr(&mut self, attributes: &[Attribute]) {
        let Some(mv) = attributes.iter().find(|a| a.is_bare("multiversion")) else {
            return;
        };
        if crate::ast::multiversion_feature_list(attributes)
            .unwrap_or_default()
            .is_empty()
        {
            self.errors.push(super::ParseError {
                kind: crate::parser::ParseErrorKind::Syntax,
                message: "error[E_MULTIVERSION_EMPTY]: `#[multiversion(...)]` needs at least one \
                          feature variant — e.g. `#[multiversion(baseline, \"avx2\")]`"
                    .to_string(),
                span: mv.span,
            });
        }
    }

    pub(crate) fn scan_codegen_hint_attrs(
        &mut self,
        attributes: &[Attribute],
    ) -> (Option<crate::ast::InlineHint>, bool) {
        use crate::ast::{ExprKind, InlineHint};

        // First inline-axis attribute seen, with its display form and span.
        let mut inline: Option<(InlineHint, &'static str, Span)> = None;
        // Span of the `#[inline(always)]` occurrence, for the cold conflict.
        let mut always_span: Option<Span> = None;
        let mut is_cold = false;

        let display = |h: InlineHint| match h {
            InlineHint::Default => "`#[inline]`",
            InlineHint::Always => "`#[inline(always)]`",
            InlineHint::Never => "`#[inline(never)]`",
        };

        for attr in attributes {
            if attr.is_bare("inline") {
                // Resolve the inline-axis variant from the arg shape.
                let hint = if let Some(value) = &attr.string_value {
                    self.push_malformed_inline(&attr.span);
                    // `#[inline = "always"]` names one of the forms; any other
                    // string leaves the choice of three to the author.
                    if matches!(value.as_str(), "always" | "never") {
                        let written = format!("inline({value})");
                        self.rewrite_attr_fix(attr, &written);
                    }
                    continue;
                } else if attr.args.is_empty() {
                    InlineHint::Default
                } else if attr.args.len() == 1 && attr.args[0].name.is_none() {
                    match attr.args[0].value.as_ref().map(|e| &e.kind) {
                        Some(ExprKind::Identifier(s)) if s == "always" => InlineHint::Always,
                        Some(ExprKind::Identifier(s)) if s == "never" => InlineHint::Never,
                        Some(ExprKind::Path { segments, .. })
                            if segments.len() == 1 && segments[0] == "always" =>
                        {
                            InlineHint::Always
                        }
                        Some(ExprKind::Path { segments, .. })
                            if segments.len() == 1 && segments[0] == "never" =>
                        {
                            InlineHint::Never
                        }
                        Some(ExprKind::StringLit(value))
                            if matches!(value.as_str(), "always" | "never") =>
                        {
                            self.push_malformed_inline(&attr.span);
                            let written = format!("inline({value})");
                            self.rewrite_attr_fix(attr, &written);
                            continue;
                        }
                        _ => {
                            self.push_malformed_inline(&attr.span);
                            continue;
                        }
                    }
                } else {
                    self.push_malformed_inline(&attr.span);
                    continue;
                };
                if hint == InlineHint::Always {
                    always_span = Some(attr.span);
                }
                match &inline {
                    None => inline = Some((hint, display(hint), attr.span)),
                    Some((prev, prev_disp, _)) if *prev != hint => {
                        // Two different inline-axis attributes — mutually
                        // exclusive. Anchor at the second; name both.
                        self.errors.push(super::ParseError {
                            kind: crate::parser::ParseErrorKind::Syntax,
                            message: format!(
                                "error[E_INLINE_HINT_CONFLICT]: {prev_disp} and {} are \
                                 mutually exclusive — keep only the inlining hint you mean",
                                display(hint),
                            ),
                            span: attr.span,
                        });
                    }
                    // Same inline-axis attribute repeated: tolerated here;
                    // E_DUPLICATE_ATTRIBUTE belongs to the general checker.
                    Some(_) => {}
                }
            } else if attr.is_bare("cold") {
                if !attr.args.is_empty() || attr.string_value.is_some() {
                    self.errors.push(super::ParseError {
                        kind: crate::parser::ParseErrorKind::Syntax,
                        message: "error[E_MALFORMED_ATTRIBUTE_ARGS]: `#[cold]` accepts no \
                                  arguments — write it as a bare `#[cold]`"
                            .to_string(),
                        span: attr.span,
                    });
                    self.rewrite_attr_fix(attr, "cold");
                    continue;
                }
                is_cold = true;
            }
        }

        // Cross-axis conflict: `#[cold]` + `#[inline(always)]`.
        if is_cold {
            if let Some(span) = always_span {
                self.errors.push(super::ParseError {
                    kind: crate::parser::ParseErrorKind::Syntax,
                    message: "error[E_COLD_INLINE_ALWAYS_CONFLICT]: `#[cold]` and \
                              `#[inline(always)]` express opposite intents — a cold function \
                              is rarely run, so force-inlining it everywhere contradicts the \
                              hint. Keep `#[cold]` with `#[inline]`/`#[inline(never)]`, or drop \
                              `#[cold]`"
                        .to_string(),
                    span,
                });
            }
        }

        (inline.map(|(h, _, _)| h), is_cold)
    }

    /// Push the shared `E_MALFORMED_ATTRIBUTE_ARGS` diagnostic for a
    /// badly-shaped `#[inline(...)]` attribute.
    fn push_malformed_inline(&mut self, span: &Span) {
        self.errors.push(super::ParseError {
            kind: crate::parser::ParseErrorKind::Syntax,
            message: "error[E_MALFORMED_ATTRIBUTE_ARGS]: `#[inline]` takes no arguments or a \
                      single `always` / `never` keyword — write `#[inline]`, \
                      `#[inline(always)]`, or `#[inline(never)]`"
                .to_string(),
            span: *span,
        });
    }

    /// Scan `attributes` for `#[profile(P1, P2, ...)]` and return the
    /// collected profile-name list. Slice 1+2 of v60 item entry at
    /// line 499 — parser surface for profile-compatibility marking
    /// before the effect-checker integration in slice 3.
    ///
    /// **Argument shape.** Bare positional identifiers only:
    /// `#[profile(embedded, kernel)]`. Reject everything else with
    /// focused parse diagnostics:
    /// - `E_PROFILE_NO_PROFILES` on `#[profile]` (bare, no parens) or
    ///   `#[profile()]` (parens, empty list).
    /// - `E_PROFILE_STRING_VALUE` on `#[profile = "..."]` shorthand or
    ///   `#[profile("embedded")]` (string-literal positional).
    /// - `E_PROFILE_NAMED_ARG` on `#[profile(name: embedded)]` or
    ///   `#[profile(name = embedded)]`.
    /// - `E_PROFILE_NON_IDENT_ARG` on positional non-identifier args
    ///   (`#[profile(42)]`, `#[profile(true)]`).
    ///
    /// **Duplicates** within a single attribute (`#[profile(a, a)]`)
    /// are silently tolerated at parse — the resolver dedupes when it
    /// computes the constraint-intersection in slice 3. Multiple
    /// `#[profile(...)]` attributes on the same function accumulate
    /// (union of all listed names) — again, slice 3 dedupes.
    /// `#[no_effect(...)]` payload for one item — the union across repeated
    /// attributes, in source order.
    ///
    /// The verbs themselves were parsed in `parse_attribute` (they are
    /// keywords, so they cannot survive the generic arg path); this only
    /// collects them and rejects the shapes that are syntactically well-formed
    /// but meaningless. `#[no_effect = "..."]` is one of those: it parses as a
    /// string-valued attribute and would otherwise be silently ignored,
    /// leaving the author believing they had a guarantee.
    pub(crate) fn scan_no_effect_attr(&mut self, attributes: &[Attribute]) -> Vec<EffectVerb> {
        let mut out = Vec::new();
        for attr in attributes {
            if !attr.is_bare("no_effect") {
                continue;
            }
            if attr.string_value.is_some() {
                self.errors.push(super::ParseError {
                    kind: crate::parser::ParseErrorKind::Syntax,
                    message: "error[E_NO_EFFECT_STRING_VALUE]: \
                              `#[no_effect = \"...\"]` is not a recognised shape; use \
                              `#[no_effect(VERB, ...)]` with effect verbs, e.g. \
                              `#[no_effect(allocates(Heap))]`"
                        .to_string(),
                    span: attr.span,
                });
                // The string's text is what goes in the parentheses, when it
                // reads as a verb list; the fixed attribute is then checked
                // as any other (B-2026-11-21-73).
                let verbs = attr.string_value.as_deref().unwrap_or("").trim();
                if !verbs.is_empty()
                    && verbs
                        .chars()
                        .all(|c| c.is_alphanumeric() || "_(), :".contains(c))
                {
                    let written = format!("no_effect({verbs})");
                    self.rewrite_attr_fix(attr, &written);
                }
                continue;
            }
            // The parenthesised list was checked as it was parsed, and an
            // empty or refused one already has its error there; report the
            // attribute once (B-2026-11-16-303).
            let start = attr.span.offset;
            let end = start + attr.span.length;
            let reported = self.errors.iter().any(|e| {
                (e.message.starts_with("error[E_NO_EFFECT_EMPTY]")
                    || e.message.starts_with("error[E_NO_EFFECT_BAD_VERB]"))
                    && (start..end).contains(&e.span.offset)
            });
            if attr.effect_args.is_empty() && !reported {
                // Bare `#[no_effect]` with no parens at all. The parenthesised
                // empty list already reported at parse; this catches the other
                // spelling, and for the same reason — an attribute that reads
                // as a guarantee must never be a silent no-op.
                self.errors.push(super::ParseError {
                    kind: crate::parser::ParseErrorKind::Syntax,
                    message: "error[E_NO_EFFECT_EMPTY]: \
                              `#[no_effect]` requires at least one effect verb — \
                              `#[no_effect(allocates(Heap))]`, `#[no_effect(panics)]`. \
                              See design.md § `#[no_effect]`."
                        .to_string(),
                    span: attr.span,
                });
                continue;
            }
            out.extend(attr.effect_args.iter().cloned());
        }
        out
    }

    pub(crate) fn scan_profile_attr(&mut self, attributes: &[Attribute]) -> Vec<String> {
        use crate::ast::ExprKind;
        let mut out = Vec::new();
        for attr in attributes {
            if !attr.is_bare("profile") {
                continue;
            }
            if attr.string_value.is_some() {
                self.errors.push(super::ParseError {
                    kind: crate::parser::ParseErrorKind::Syntax,
                    message: "error[E_PROFILE_STRING_VALUE]: \
                              `#[profile = \"...\"]` is not a recognised shape; \
                              use `#[profile(NAME, ...)]` with bare profile names"
                        .to_string(),
                    span: attr.span,
                });
                if let Some(names) = attr.string_value.as_deref().and_then(bare_names) {
                    let written = format!("profile({names})");
                    self.rewrite_attr_fix(attr, &written);
                }
                continue;
            }
            if attr.args.is_empty() {
                self.errors.push(super::ParseError {
                    kind: crate::parser::ParseErrorKind::Syntax,
                    message: "error[E_PROFILE_NO_PROFILES]: \
                              `#[profile]` requires at least one profile name — \
                              `#[profile(default)]`, `#[profile(embedded, kernel)]`, etc."
                        .to_string(),
                    span: attr.span,
                });
                continue;
            }
            for arg in &attr.args {
                if arg.name.is_some() {
                    self.errors.push(super::ParseError {
                        kind: crate::parser::ParseErrorKind::Syntax,
                        message: "error[E_PROFILE_NAMED_ARG]: \
                                  `#[profile(...)]` takes positional profile names only; \
                                  remove the `name:` / `name =` prefix"
                            .to_string(),
                        span: arg.span,
                    });
                    // B-2026-08-10-2's sweep — the same gap as the call-site
                    // markers, found by enumerating the family rather than
                    // waiting for the next dogfooding session to hit it. The
                    // prefix runs from the argument's start to its value, so
                    // the deletion is exact without needing the name token's
                    // own span; an argument with no value (`#[profile(name:)]`)
                    // has no such bound and keeps prose only.
                    if let Some(value) = arg.value.as_ref() {
                        if value.span.offset > arg.span.offset {
                            self.fix_edits.insert(
                                crate::resolver::SpanKey::from_span(&arg.span),
                                crate::resolver::TextEdit {
                                    offset: arg.span.offset,
                                    length: value.span.offset - arg.span.offset,
                                    replacement: String::new(),
                                },
                            );
                        }
                    }
                    continue;
                }
                let Some(value_expr) = &arg.value else {
                    continue;
                };
                let name = match &value_expr.kind {
                    ExprKind::Identifier(s) => s.clone(),
                    ExprKind::Path { segments, .. } if segments.len() == 1 => segments[0].clone(),
                    ExprKind::StringLit(text) => {
                        self.errors.push(super::ParseError {
                            kind: crate::parser::ParseErrorKind::Syntax,
                            message: "error[E_PROFILE_STRING_VALUE]: \
                                      `#[profile(...)]` takes bare profile names, not \
                                      string literals — write `#[profile(embedded)]` \
                                      instead of `#[profile(\"embedded\")]`"
                                .to_string(),
                            span: arg.span,
                        });
                        // The literal's text is the name (B-2026-11-21-73).
                        if let Some(names) = bare_names(text) {
                            self.fix_edits.insert(
                                crate::resolver::SpanKey::from_span(&arg.span),
                                crate::resolver::TextEdit {
                                    offset: arg.span.offset,
                                    length: arg.span.length,
                                    replacement: names,
                                },
                            );
                        }
                        continue;
                    }
                    _ => {
                        self.errors.push(super::ParseError {
                            kind: crate::parser::ParseErrorKind::Syntax,
                            message: "error[E_PROFILE_NON_IDENT_ARG]: \
                                      `#[profile(...)]` takes bare profile-name identifiers; \
                                      this argument is not an identifier"
                                .to_string(),
                            span: arg.span,
                        });
                        continue;
                    }
                };
                out.push(name);
            }
        }
        out
    }

    /// Scan `attributes` for `#[deprecated]` and produce the
    /// `Deprecation` payload (slice 1/2 of design.md §
    /// `#[deprecated]` for Item Deprecation). Recognises three
    /// forms:
    /// - bare `#[deprecated]` → `Deprecation { since: None, note: None }`
    /// - `#[deprecated = "note"]` (an error with a fix to the long
    ///   form, still read as the note so the rest of the file checks)
    /// - long form `#[deprecated(since: "...", note: "...")]` —
    ///   both fields optional, accepted as `name = value` AND
    ///   `name: value` (the attribute-arg parser already accepts
    ///   both shapes; downstream stays uniform via `AttrArg.name`).
    ///
    /// Unknown keys (`#[deprecated(authored_by: "...")]`) emit
    /// `E_DEPRECATED_UNKNOWN_FIELD` enumerating the accepted set
    /// (`since`, `note`). Non-string values (`#[deprecated(since: 1)]`)
    /// emit `E_DEPRECATED_FIELD_NOT_STRING` naming the offending key.
    /// Positional args (`#[deprecated("oops")]`) emit
    /// `E_DEPRECATED_POSITIONAL_ARG` — the fields are named; a
    /// positional string gets a fix that names it `note:`.
    ///
    /// Multiple `#[deprecated]` attributes on the same item: only the
    /// first one wins; subsequent ones produce
    /// `E_DEPRECATED_DUPLICATE`. Same idempotency rule as Rust.
    /// The fix for a positional string in `#[deprecated(...)]` /
    /// `#[unstable(...)]`: name it `note:`.
    fn push_note_fix(&mut self, arg: &AttrArg) {
        if matches!(
            arg.value.as_ref().map(|v| &v.kind),
            Some(ExprKind::StringLit(_))
        ) {
            self.fix_edits.insert(
                crate::resolver::SpanKey::from_span(&arg.span),
                crate::resolver::TextEdit {
                    offset: arg.span.offset,
                    length: 0,
                    replacement: "note: ".to_string(),
                },
            );
        }
    }

    pub(crate) fn scan_deprecated_attr(&mut self, attributes: &[Attribute]) -> Option<Deprecation> {
        let mut first: Option<Deprecation> = None;
        for attr in attributes {
            if !attr.is_bare("deprecated") {
                continue;
            }
            if first.is_some() {
                self.errors.push(super::ParseError {
                    kind: crate::parser::ParseErrorKind::Syntax,
                    message: "error[E_DEPRECATED_DUPLICATE]: \
                              multiple `#[deprecated]` attributes on the \
                              same item; keep one and remove the rest"
                        .to_string(),
                    span: attr.span,
                });
                continue;
            }
            // Shorthand: `#[deprecated = "note"]`
            if let Some(s) = &attr.string_value {
                if !attr.args.is_empty() {
                    // Shouldn't happen — the attribute parser uses
                    // string_value XOR args, but pin the assumption.
                    self.errors.push(super::ParseError {
                        kind: crate::parser::ParseErrorKind::Syntax,
                        message: "error[E_DEPRECATED_DUPLICATE]: \
                                  `#[deprecated = \"...\"]` cannot also \
                                  carry parenthesised arguments"
                            .to_string(),
                        span: attr.span,
                    });
                    continue;
                }
                first = Some(Deprecation {
                    span: attr.span,
                    since: None,
                    note: Some(s.clone()),
                });
                continue;
            }
            // Bare or long form: `#[deprecated]` / `#[deprecated(...)]`
            let mut since: Option<String> = None;
            let mut note: Option<String> = None;
            for arg in &attr.args {
                let Some(name) = &arg.name else {
                    self.errors.push(super::ParseError {
                        kind: crate::parser::ParseErrorKind::Syntax,
                        message: "error[E_DEPRECATED_POSITIONAL_ARG]: \
                                  `#[deprecated(...)]` requires named \
                                  arguments — use `since: \"...\"` and/or \
                                  `note: \"...\"`"
                            .to_string(),
                        span: arg.span,
                    });
                    self.push_note_fix(arg);
                    continue;
                };
                let field_slot = match name.as_str() {
                    "since" => &mut since,
                    "note" => &mut note,
                    other => {
                        self.errors.push(super::ParseError {
                            kind: crate::parser::ParseErrorKind::Syntax,
                            message: format!(
                                "error[E_DEPRECATED_UNKNOWN_FIELD]: \
                                 `#[deprecated]` does not accept field \
                                 `{other}`; the accepted fields are \
                                 `since` and `note`",
                            ),
                            span: arg.span,
                        });
                        continue;
                    }
                };
                let Some(value_expr) = &arg.value else {
                    self.errors.push(super::ParseError {
                        kind: crate::parser::ParseErrorKind::Syntax,
                        message: format!(
                            "error[E_DEPRECATED_FIELD_NOT_STRING]: \
                             `#[deprecated]` field `{name}` requires a \
                             string-literal value",
                        ),
                        span: arg.span,
                    });
                    continue;
                };
                let ExprKind::StringLit(s) = &value_expr.kind else {
                    self.errors.push(super::ParseError {
                        kind: crate::parser::ParseErrorKind::Syntax,
                        message: format!(
                            "error[E_DEPRECATED_FIELD_NOT_STRING]: \
                             `#[deprecated]` field `{name}` requires a \
                             string-literal value",
                        ),
                        span: arg.span,
                    });
                    continue;
                };
                *field_slot = Some(s.clone());
            }
            first = Some(Deprecation {
                span: attr.span,
                since,
                note,
            });
        }
        first
    }

    /// Scan `attributes` for `#[unstable]` and produce the
    /// `Unstable` payload (phase-8 line 49 / design.md § v1
    /// Positioning > Stable surface vs. unstable extension
    /// points). Recognises:
    /// - bare `#[unstable]` → `Unstable { note: None }`
    /// - `#[unstable = "note"]` (an error with a fix to the long form,
    ///   still read as the note)
    /// - long form `#[unstable(note: "...")]` — `note` is the
    ///   only field captured at v1; future RFC may add `feature`
    ///   / `issue`. Unknown named keys are silently ignored
    ///   (no `E_*` for those — so adding a key later is
    ///   non-breaking). Positional args emit
    ///   `E_UNSTABLE_POSITIONAL_ARG`; multiple occurrences emit
    ///   `E_UNSTABLE_DUPLICATE`.
    pub(crate) fn scan_unstable_attr(&mut self, attributes: &[Attribute]) -> Option<Unstable> {
        let mut first: Option<Unstable> = None;
        for attr in attributes {
            if !attr.is_bare("unstable") {
                continue;
            }
            if first.is_some() {
                self.errors.push(super::ParseError {
                    kind: crate::parser::ParseErrorKind::Syntax,
                    message: "error[E_UNSTABLE_DUPLICATE]: \
                              multiple `#[unstable]` attributes on the \
                              same item; keep one and remove the rest"
                        .to_string(),
                    span: attr.span,
                });
                continue;
            }
            // Shorthand: `#[unstable = "note"]`
            if let Some(s) = &attr.string_value {
                first = Some(Unstable {
                    span: attr.span,
                    note: Some(s.clone()),
                });
                continue;
            }
            // Bare or long form.
            let mut note: Option<String> = None;
            for arg in &attr.args {
                let Some(name) = &arg.name else {
                    self.errors.push(super::ParseError {
                        kind: crate::parser::ParseErrorKind::Syntax,
                        message: "error[E_UNSTABLE_POSITIONAL_ARG]: \
                                  `#[unstable(...)]` requires named \
                                  arguments — use `note: \"...\"`"
                            .to_string(),
                        span: arg.span,
                    });
                    self.push_note_fix(arg);
                    continue;
                };
                if name != "note" {
                    // Unknown keys are silently ignored so a future
                    // RFC can add `feature` / `issue` without
                    // breaking existing source.
                    continue;
                }
                let Some(value_expr) = &arg.value else {
                    continue;
                };
                let ExprKind::StringLit(s) = &value_expr.kind else {
                    continue;
                };
                if note.is_none() {
                    note = Some(s.clone());
                }
            }
            first = Some(Unstable {
                span: attr.span,
                note,
            });
        }
        first
    }

    /// Scan `attributes` for `#[diagnostic::on_unimplemented(...)]` and
    /// return the first occurrence's payload (slice 3 of item 36's
    /// `#[diagnostic::*]` attribute namespace entry). Best-effort
    /// extraction — malformed shapes (positional args, unknown fields,
    /// non-string values, the `= "string"` shorthand, multiple
    /// occurrences) are silently tolerated here; the
    /// `malformed_diagnostic_attribute` warning is produced by the
    /// post-parse lint pass in [`crate::diagnostic_attrs_lint`], which
    /// also handles the off-target case. Keeping shape diagnostics out
    /// of the parser scan lets a single warning flow through one cascade
    /// rather than splitting between `E_*` parse errors (deprecation's
    /// approach) and a `warn`-by-default lint (the spec's choice here).
    pub(crate) fn scan_on_unimplemented_attr(
        &mut self,
        attributes: &[Attribute],
    ) -> Option<OnUnimplemented> {
        for attr in attributes {
            if attr.path.len() != 2
                || attr.path[0] != "diagnostic"
                || attr.path[1] != "on_unimplemented"
            {
                continue;
            }
            let mut message: Option<String> = None;
            let mut label: Option<String> = None;
            let mut note: Option<String> = None;
            for arg in &attr.args {
                let Some(name) = &arg.name else {
                    continue;
                };
                let field_slot = match name.as_str() {
                    "message" => &mut message,
                    "label" => &mut label,
                    "note" => &mut note,
                    _ => continue,
                };
                let Some(value_expr) = &arg.value else {
                    continue;
                };
                let ExprKind::StringLit(s) = &value_expr.kind else {
                    continue;
                };
                if field_slot.is_none() {
                    *field_slot = Some(s.clone());
                }
            }
            return Some(OnUnimplemented {
                span: attr.span,
                message,
                label,
                note,
            });
        }
        None
    }

    /// Scan `attributes` for `#[diagnostic::do_not_recommend]` and
    /// return `true` if any occurrence is present (slice 4 of item 36).
    /// The attribute is a pure flag — argument-less per spec; the lint
    /// pass in [`crate::diagnostic_attrs_lint`] warns when an
    /// argument-bearing form is observed, when the attribute lands on a
    /// non-impl item, or when it appears multiple times on one impl.
    /// The parser scan is intentionally lenient: any presence flips the
    /// flag, so even a malformed-shape `#[diagnostic::do_not_recommend(x)]`
    /// still skips the impl from the candidate list (the warning fires
    /// independently). The spec's "purely diagnostic" framing means
    /// erring on the side of suppression is the safer default.
    pub(crate) fn scan_do_not_recommend_attr(&mut self, attributes: &[Attribute]) -> bool {
        attributes.iter().any(|attr| {
            attr.path.len() == 2
                && attr.path[0] == "diagnostic"
                && attr.path[1] == "do_not_recommend"
        })
    }

    /// Scan `attributes` for the four lint-level attributes —
    /// `#[allow(...)]`, `#[warn(...)]`, `#[deny(...)]`,
    /// `#[expect(...)]` — and produce one `LintLevelOverride`
    /// per (level, lint-name) pair. Per `design.md § Lint Level
    /// Attributes`, each attribute accepts a comma-separated list
    /// of lint identifiers (no values, no nested attributes).
    ///
    /// **Diagnostics emitted at this slice.**
    /// - `E_DUPLICATE_LINT_LEVEL` — the same lint name appears
    ///   more than once in the **same** attribute, e.g.
    ///   `#[allow(deprecated, deprecated)]`. The first occurrence
    ///   is recorded; the duplicates are dropped after the error
    ///   fires. Per the spec, this is unconditionally an error
    ///   (not a lint) — bad surface, no recovery semantics.
    /// - `E_LINT_LEVEL_NON_IDENT_ARG` — an attribute argument is
    ///   not a bare identifier (`#[allow("deprecated")]`,
    ///   `#[allow(deprecated = "...")]`, `#[allow(1)]`). The
    ///   spec requires bare identifiers; positional non-ident
    ///   args and key=value shapes are malformed.
    /// - `E_LINT_LEVEL_NO_ARGS` — the attribute has zero lint
    ///   names (`#[allow()]` or `#[allow]`). Each lint-level
    ///   attribute must name at least one lint to have any
    ///   effect.
    ///
    /// **Deferred.** Unknown lint names (per `lints::lint_by_name`)
    /// are *silently accepted* at this slice. Per the design.md
    /// "Naming" rule, an unknown lint surfaces the
    /// `unknown_lint` warning (suppressible) once the lint
    /// emission infrastructure lands — silencing today is the
    /// safe choice because `#[allow(removed_lint)]` from older
    /// code must keep building. Cross-attribute duplicates
    /// (`#[allow(deprecated)]` plus `#[allow(deprecated)]`) in one scope
    /// are the same error (B-2026-11-19-50).
    pub(crate) fn scan_lint_level_attrs(
        &mut self,
        attributes: &[Attribute],
    ) -> Vec<crate::lints::LintLevelOverride> {
        use crate::lints::{LintLevel, LintLevelOverride};
        let mut overrides = Vec::new();
        // One scope: a lint named by two of its attributes
        // (`#[allow(deprecated)]` then `#[deny(deprecated)]`) is the same
        // duplicate as one named twice in one (design.md §17 Lint levels,
        // B-2026-11-19-50).
        let mut in_scope: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for attr in attributes {
            // Lint-level attributes are bare-name only — `#[allow(...)]`,
            // not `#[diagnostic::allow(...)]`. Multi-segment paths fall
            // through to namespace dispatch (item 36's `KnownAttributeNamespace`).
            if attr.path.len() != 1 {
                continue;
            }
            let Some(level) = LintLevel::from_attr_name(&attr.path[0]) else {
                continue;
            };
            if attr.string_value.is_some() {
                self.errors.push(super::ParseError {
                    kind: crate::parser::ParseErrorKind::Syntax,
                    message: format!(
                        "error[E_LINT_LEVEL_NON_IDENT_ARG]: \
                         `#[{}]` does not accept a string value — \
                         name the lint(s) inside parens, as in \
                         `#[{}(lint_name)]`",
                        attr.path[0], attr.path[0],
                    ),
                    span: attr.span,
                });
                continue;
            }
            if attr.args.is_empty() {
                self.errors.push(super::ParseError {
                    kind: crate::parser::ParseErrorKind::Syntax,
                    message: format!(
                        "error[E_LINT_LEVEL_NO_ARGS]: \
                         `#[{}]` requires at least one lint name — \
                         write `#[{}(lint_name)]`",
                        attr.path[0], attr.path[0],
                    ),
                    span: attr.span,
                });
                continue;
            }
            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            for (ai, arg) in attr.args.iter().enumerate() {
                // Extract the lint name. The attribute parser
                // produces three shapes for an arg:
                //   - bare `IDENT` → name=None, value=Some(Identifier(N))
                //   - `IDENT: expr` / `IDENT = expr` → name=Some(N),
                //     value=Some(expr)
                //   - bare expr (not Identifier) → name=None,
                //     value=Some(other)
                // The first is what `#[allow(deprecated)]` produces
                // and the only legal shape here. The other two are
                // both `E_LINT_LEVEL_NON_IDENT_ARG`.
                let lint_name: Option<String> = match (&arg.name, &arg.value) {
                    (None, Some(v)) => match &v.kind {
                        crate::ast::ExprKind::Identifier(n) => Some(n.clone()),
                        _ => None,
                    },
                    _ => None,
                };
                let Some(name) = lint_name else {
                    self.errors.push(super::ParseError {
                        kind: crate::parser::ParseErrorKind::Syntax,
                        message: format!(
                            "error[E_LINT_LEVEL_NON_IDENT_ARG]: \
                             `#[{}(...)]` accepts bare lint-name \
                             identifiers only — drop the value \
                             expression",
                            attr.path[0],
                        ),
                        span: arg.span,
                    });
                    continue;
                };
                if !seen.insert(name.clone()) {
                    self.errors.push(super::ParseError {
                        kind: crate::parser::ParseErrorKind::DuplicateLintLevel,
                        message: format!(
                            "error[E_DUPLICATE_LINT_LEVEL]: lint \
                             name `{}` appears more than once in \
                             `#[{}(...)]`",
                            name, attr.path[0],
                        ),
                        span: arg.span,
                    });
                    // The repeat says nothing the first did not, so the fix
                    // deletes it with the comma before it.
                    if let Some(prev) = ai.checked_sub(1).map(|i| &attr.args[i]) {
                        let from = prev.span.offset + prev.span.length;
                        let to = arg.span.offset + arg.span.length;
                        if to > from {
                            self.fix_edits.insert(
                                crate::resolver::SpanKey::from_span(&arg.span),
                                crate::resolver::TextEdit {
                                    offset: from,
                                    length: to - from,
                                    replacement: String::new(),
                                },
                            );
                        }
                    }
                    continue;
                }
                if let Some(first) = in_scope.get(&name) {
                    self.errors.push(super::ParseError {
                        kind: crate::parser::ParseErrorKind::DuplicateLintLevel,
                        message: format!(
                            "error[E_DUPLICATE_LINT_LEVEL]: lint \
                             name `{}` already has a level here, from \
                             `#[{}]`; one scope sets a lint's level once. Remove `{}` from \
                             one of the two attributes",
                            name, first, name,
                        ),
                        span: arg.span,
                    });
                    continue;
                }
                in_scope.insert(name.clone(), attr.path[0].clone());
                overrides.push(LintLevelOverride {
                    span: arg.span,
                    level,
                    lint: name.clone(),
                });
            }
        }
        overrides
    }

    /// The middle tuple element is the receiver's source span (see
    /// [`Self::try_parse_self_param`]) — `None` when there is no
    /// receiver.
    pub(super) fn parse_fn_params(
        &mut self,
    ) -> Option<(Option<SelfParam>, Option<Span>, Vec<Param>)> {
        let mut self_param = None;
        let mut self_span = None;
        let mut params = Vec::new();

        if self.check(&Token::RightParen) {
            return Some((None, None, params));
        }

        // A `///` before the receiver is ignored: `self` is not a documented
        // parameter (design.md §3 Doc comments). The doc comments are skipped
        // when a receiver follows them; before any other parameter they stay
        // for `parse_param` to attach.
        let before_docs = self.pos;
        while matches!(self.peek_token_ref(), Token::DocComment(_)) {
            self.advance();
        }

        // Check for self parameter. `frozen` is a CONTEXTUAL keyword, so it
        // arrives as an identifier and only counts as a receiver mode when the
        // very next token is `self` — a method named `frozen` or a parameter
        // called `frozen` still parses as it always did.
        if self.at_receiver() {
            if let Some((sp, sp_span)) = self.try_parse_self_param() {
                self_param = Some(sp);
                self_span = Some(sp_span);
                if !self.check(&Token::Semicolon) && !self.eat(&Token::Comma) {
                    return Some((self_param, self_span, params));
                }
            } else {
                self.pos = before_docs;
            }
        } else {
            self.pos = before_docs;
        }

        // Parse remaining params. A `;` ends the positional ones: those
        // after it are named (design.md § Named and default parameters).
        let mut named = false;
        loop {
            if self.check(&Token::Semicolon) {
                let semi = self.current_span();
                self.advance();
                if named {
                    self.error_at(
                        "a parameter list has at most one `;`, before its named parameters",
                        semi,
                    );
                }
                named = true;
            }
            if self.check(&Token::RightParen) {
                break;
            }
            self.mend_c_param();
            self.mend_java_param();
            let mut param = self.parse_param()?;
            param.is_named = named;
            params.push(param);
            if !self.eat(&Token::Comma) && !self.check(&Token::Semicolon) {
                break;
            }
        }

        Some((self_param, self_span, params))
    }

    /// Whether the next tokens may begin a receiver (`self`, `ref self`,
    /// `mut ref self`, `own self`, `frozen self`, `&self`, `&mut self`), as
    /// [`Self::try_parse_self_param`] decides it finally.
    fn at_receiver(&self) -> bool {
        let frozen_self = matches!(self.peek_token_ref(), Token::Identifier { name, .. } if name == "frozen")
            && matches!(self.peek_token_ref_at(1), Token::SelfValue);
        frozen_self
            || self.check(&Token::SelfValue)
            || (self.at_kw("own") && matches!(self.peek_token_ref_at(1), Token::SelfValue))
            || self.check(&Token::Ref)
            || self.check(&Token::Mut)
            || (self.check(&Token::Amp)
                && (matches!(self.peek_token_ref_at(1), Token::SelfValue)
                    || (matches!(self.peek_token_ref_at(1), Token::Mut)
                        && matches!(self.peek_token_ref_at(2), Token::SelfValue))))
    }

    /// Returns the receiver mode plus the span covering exactly the
    /// receiver tokens (from the first receiver token through `self`),
    /// so receiver-mode diagnostics can attach a machine-applicable
    /// edit over the verbatim receiver text.
    fn try_parse_self_param(&mut self) -> Option<(SelfParam, Span)> {
        let saved = self.pos;
        let start = self.current_span();

        // `frozen self` — B-2026-08-01-33 mechanism 3, stage 2.7.
        //
        // Lowers to `ref self`, exactly as `frozen T` lowers to `ref T`: the
        // design calls a frozen value "non-owning, non-counting", non-owning
        // is what `ref` already means, and a `ref self` receiver on a `shared
        // struct` was MEASURED to emit no refcount traffic in the caller's
        // frame, the callee's frame, or a nested `ref self` call (0/0 in all
        // three). So this needs no codegen change; what it adds is a receiver
        // the frozen escape checker can see, which is the whole point —
        // admitting a method call on a frozen place is only sound if the
        // callee's BODY is checked, and only a declared mode gets it checked.
        //
        // Recorded on `Function::self_is_frozen` rather than as a fourth
        // `SelfParam` variant; see that field's comment for why.
        if matches!(self.peek_token_ref(), Token::Identifier { name, .. } if name == "frozen")
            && matches!(self.peek_token_ref_at(1), Token::SelfValue)
        {
            self.advance();
            self.advance();
            self.frozen_self_consumed = true;
            return Some((SelfParam::Ref, self.span_from(&start)));
        }

        // `own self` — the owned/consuming receiver (core semantics
        // amendment 8, D5). Until a bare `self` flips to borrowed it is the
        // same receiver as `self`; the spelling is recorded for `karac fmt`.
        if self.at_kw("own") && matches!(self.peek_token_ref_at(1), Token::SelfValue) {
            self.advance();
            if self.eat(&Token::SelfValue) {
                self.own_self_consumed = true;
                return Some((SelfParam::Owned, self.span_from(&start)));
            }
            self.pos = saved;
            return None;
        }

        // self (bare — owned/consuming receiver under 2A)
        if self.eat(&Token::SelfValue) {
            // `self: mut ref Self` is Rust's typed receiver: the mode goes
            // before `self` (B-2026-11-01-5).
            if self.check(&Token::Colon) {
                self.advance();
                let ty = self.parse_type()?;
                // `Self`, or the impl's own type by name (`self: ref
                // Tournament`, kata 2225, B-2026-11-17-142).
                let own_name = self.impl_self_name.clone();
                let is_self = |t: &crate::ast::TypeExpr| {
                    matches!(&t.kind, TypeKind::Path(p)
                        if p.segments == ["Self"]
                            || (p.segments.len() == 1 && own_name.as_ref() == Some(&p.segments[0])))
                };
                let (mode, kara) = match &ty.kind {
                    TypeKind::MutRef(inner) if is_self(inner) => {
                        (SelfParam::MutRef, Some("mut ref self"))
                    }
                    TypeKind::Ref(inner) if is_self(inner) => (SelfParam::Owned, Some("self")),
                    _ if is_self(&ty) => (SelfParam::Owned, Some("own self")),
                    _ => (SelfParam::Owned, None),
                };
                let span = self.span_from(&start);
                let written = format!("self: {}", render_type_for_diagnostic(&ty));
                match kara {
                    Some(kara) => self.rust_receiver(
                        &format!(
                            "`{written}` is Rust syntax -- a receiver's mode goes before \
                             `self`: write `{kara}`"
                        ),
                        span,
                        kara,
                    ),
                    None => self.error_at(
                        &format!(
                            "`{written}` is Rust syntax -- a receiver is `self`, `own self` \
                             or `mut ref self`, with no type"
                        ),
                        span,
                    ),
                }
                return Some((mode, span));
            }
            return Some((SelfParam::Owned, self.span_from(&start)));
        }

        // `&self` / `&mut self`: Rust's borrowed receivers. A bare `self`
        // already borrows (D5) and a writing one is `mut ref self`.
        if self.eat(&Token::Amp) {
            let is_mut = self.eat(&Token::Mut);
            if self.eat(&Token::SelfValue) {
                let span = self.span_from(&start);
                if is_mut {
                    self.rust_receiver(
                        "`&mut self` is Rust syntax -- a receiver that writes is `mut ref self`",
                        span,
                        "mut ref self",
                    );
                    return Some((SelfParam::MutRef, span));
                }
                self.rust_receiver(
                    "`&self` is Rust syntax -- a bare `self` already borrows: write `self`",
                    span,
                    "self",
                );
                return Some((SelfParam::Owned, span));
            }
            self.pos = saved;
            return None;
        }

        // mut ref self
        if self.eat(&Token::Mut) {
            if self.eat(&Token::Ref) && self.eat(&Token::SelfValue) {
                return Some((SelfParam::MutRef, self.span_from(&start)));
            }
            // `mut self`: in Rust an owned receiver bound mutably. A method
            // that hands `self` back (`fn serve(mut self) -> Port { .. self }`,
            // a builder's `-> Self`) consumes it, which is `own self`, whose
            // fields it may write; any other is taken to change its receiver,
            // which is `mut ref self` (B-2026-11-27-40).
            self.pos = saved;
            if matches!(self.peek_token_ref_at(1), Token::SelfValue) {
                self.advance();
                self.advance();
                let span = self.span_from(&start);
                if self.mut_self_hands_back() {
                    self.rust_receiver(
                        "`mut self` is Rust syntax -- a receiver that is consumed (this method \
                         hands `self` back) is `own self`, and its fields can be written",
                        span,
                        "own self",
                    );
                    self.own_self_consumed = true;
                    return Some((SelfParam::Owned, span));
                }
                self.rust_receiver(
                    "`mut self` is Rust syntax -- a receiver that writes is `mut ref self` \
                     (one that consumes is `own self`)",
                    span,
                    "mut ref self",
                );
                return Some((SelfParam::MutRef, span));
            }
            return None;
        }

        // ref self
        if self.eat(&Token::Ref) {
            if self.eat(&Token::SelfValue) {
                return Some((SelfParam::Ref, self.span_from(&start)));
            }
            // `ref mut self`, the Rust pattern order.
            if self.check(&Token::Mut) && matches!(self.peek_token_ref_at(1), Token::SelfValue) {
                self.advance();
                self.advance();
                let span = self.span_from(&start);
                self.rust_receiver(
                    "`ref mut self` is Rust syntax -- a receiver that writes is `mut ref self`",
                    span,
                    "mut ref self",
                );
                return Some((SelfParam::MutRef, span));
            }
            self.pos = saved;
            return None;
        }

        None
    }

    /// Report a Rust-spelled receiver at `span` with the machine edit that
    /// rewrites it to `kara` (B-2026-11-01-5).
    /// With the cursor just past a `mut self` receiver: whether the method's
    /// return type names `Self` (or the impl's type) and its body uses a bare
    /// `self`, not only `self.field` or `self[i]`, which is a method that
    /// hands its receiver back. Token lookahead only; consumes nothing.
    fn mut_self_hands_back(&self) -> bool {
        let token = |i: usize| self.tokens.get(i).map(|t| &t.token);
        let own_name = self.impl_self_name.clone();
        let mut i = self.pos;
        let mut depth = 0usize;
        // The `)` that closes the parameter list.
        loop {
            match token(i) {
                None => return false,
                Some(Token::LeftParen | Token::LeftBracket) => depth += 1,
                Some(Token::RightParen) if depth == 0 => break,
                Some(Token::RightParen | Token::RightBracket) => depth -= 1,
                _ => {}
            }
            i += 1;
        }
        i += 1;
        if !matches!(token(i), Some(Token::Arrow)) {
            return false;
        }
        // The return type, up to the body's `{`.
        let mut names_self = false;
        loop {
            i += 1;
            match token(i) {
                None | Some(Token::Semicolon) => return false,
                Some(Token::LeftBrace) => break,
                Some(Token::SelfType) => names_self = true,
                Some(Token::Identifier { name, .. })
                    if own_name.as_deref() == Some(name.as_str()) =>
                {
                    names_self = true
                }
                _ => {}
            }
        }
        if !names_self {
            return false;
        }
        let mut braces = 0usize;
        loop {
            match token(i) {
                None => return false,
                Some(Token::LeftBrace) => braces += 1,
                Some(Token::RightBrace) => {
                    braces -= 1;
                    if braces == 0 {
                        return false;
                    }
                }
                Some(Token::SelfValue)
                    if !matches!(token(i + 1), Some(Token::Dot | Token::LeftBracket)) =>
                {
                    return true;
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn rust_receiver(&mut self, message: &str, span: Span, kara: &str) {
        self.error_at(message, span);
        self.fix_edits.insert(
            crate::resolver::SpanKey::from_span(&span),
            crate::resolver::TextEdit {
                offset: span.offset,
                length: span.length,
                replacement: kara.to_string(),
            },
        );
    }

    pub(super) fn parse_param(&mut self) -> Option<Param> {
        // Collect any `///` doc comments preceding this parameter. Mirrors
        // the item-level pattern in `parse_item` — collect first, consume
        // via `take_pending_doc` at construction. Callers must drain the
        // surrounding item's pending_doc before descending into the param
        // list to avoid clobbering.
        self.collect_leading_doc_comments();
        let start = self.current_span();

        // `comptime`-prefixed parameter — the call-site argument must be a
        // compile-time-known value. Only meaningful on a `comptime fn`; the
        // typechecker rule that enforces "comptime arg required" lands with
        // the evaluator. Slice 1 records the marker here. Spec: deferred.md §
        // Comptime (form 3, the parameter prefix).
        // A `comptime` here is the parameter PREFIX — but only when something
        // that can begin a parameter pattern follows it. `comptime :` is never
        // a valid prefix (the prefix must be followed by a binding), so that
        // shape is a parameter NAMED `comptime`, and consuming the keyword
        // would leave the pattern parser to blame the `:` it then found:
        // `Expected parameter pattern, found Colon` (B-2026-09-02-33). Leaving
        // the token unconsumed lets it reach the reserved-keyword path and
        // report `'comptime' is a reserved keyword …; write `r#comptime` …`,
        // which is both true and actionable. One token of lookahead decides it
        // completely: `,` and `)` close the parameter for the same reason `:`
        // opens its type, so none of the three can follow the prefix.
        let is_comptime = if self.check(&Token::Comptime)
            && !matches!(
                self.peek_token_at(1),
                Token::Colon | Token::Comma | Token::RightParen
            ) {
            self.eat(&Token::Comptime)
        } else {
            false
        };

        // A mode written before the parameter's NAME (`own nums: T`), by
        // analogy with `own self`: report it, then parse on as if the mode
        // were where it belongs (B-2026-10-12-12).
        let misplaced_own = self.misplaced_param_mode();

        // Focused diagnostic for the anonymous-parameter shape — `fn f(Type)`
        // / `trait T { fn m(self, Type); }`. Try to recognize a TYPE in
        // parameter position with no preceding name+colon; if it succeeds,
        // emit `E_TRAIT_METHOD_ANONYMOUS_PARAM` / `E_FN_ANONYMOUS_PARAM`
        // (per design.md § Trait method parameter names — required) and
        // recover by treating the parameter as `_: TY`.
        if let Some(ty) = self.try_parse_anonymous_param_type() {
            let doc_comment = self.take_pending_doc();
            let ty_span = ty.span;
            let pattern = Pattern {
                id: crate::ids::NodeId::DUMMY,
                kind: PatternKind::Wildcard,
                span: ty_span,
            };
            return Some(Param {
                span: self.span_from(&start),
                pattern,
                ty,
                default_value: None,
                doc_comment,
                is_comptime,
                // The anonymous-parameter recovery shape (`fn f(Type)`) is an
                // error either way, and its type is parsed without the
                // `frozen` permission, so a `frozen` there is already
                // reported. Never frozen.
                is_frozen: false,
                is_own: false,
                is_named: false,
            });
        }

        // A `comptime` param may bind a `Type` pseudovalue, so allow a
        // Type-class binding name (`comptime T: Type`) without the snake_case
        // lint. Scope the relaxation to just this pattern parse.
        self.allow_type_class_param_name = is_comptime;
        let pattern = self.parse_param_pattern()?;
        self.allow_type_class_param_name = false;
        let name_end = self.tokens[self.pos.saturating_sub(1)].span;
        self.mend_go_missing_colon(name_end, "parameter");
        self.expect(&Token::Colon)?;
        // The one position stage 1 accepts `frozen` (B-2026-08-01-33). Scoped
        // to this single call so the flag cannot leak into a default-value
        // expression or a sibling parse. `parse_type` reports back through
        // `frozen_consumed`, which is cleared here as well as taken, so a
        // parameter can never inherit a previous parameter's mode.
        //
        // NOT on a foreign-import parameter: an `extern` signature is ABI, and
        // the mode's meaning comes entirely from checking the callee's body,
        // which for a foreign function does not exist. Accepting it there would
        // record a mode that can never mean anything — the same
        // accept-a-spelling-with-undecided-semantics trap the positional
        // restriction exists to avoid, refused for the same reason.
        self.frozen_ok = self.fn_context_stack.last() != Some(&FnContext::Extern);
        self.escaping_ok = true;
        self.frozen_consumed = false;
        // `x: own T` (D5): owned, which a bare `T` also means until the flip.
        let own_span = self.current_span();
        let own_written = self.at_kw("own");
        let is_own = self.at_kw("own")
            && !matches!(
                self.peek_token_ref_at(1),
                Token::Comma | Token::RightParen | Token::Equal
            )
            && self.eat_kw("own")
            || misplaced_own;
        // `xs: ..T` is a homogeneous variadic parameter, a deferred feature:
        // say so instead of "Expected type, found `..`" (B-2026-11-25-71),
        // and read the element type so the rest of the list parses.
        if matches!(self.peek_token_ref_at(0), Token::DotDot) {
            let at = self.current_span();
            self.error_at(
                "a variadic parameter (`xs: ..T`) is deferred (docs/deferred.md § \
                 Homogeneous Varargs) and not in 0.8; take a `Slice[T]` or `Vec[T]` \
                 instead",
                at,
            );
            self.advance();
        }
        let ty = self.parse_type();
        self.frozen_ok = false;
        self.escaping_ok = false;
        let is_frozen = std::mem::take(&mut self.frozen_consumed);
        let ty = ty?;
        // `own ref T` is no mode: `own T` owns the argument and a bare `T`
        // borrows it (core-semantics.md §4.1).
        if own_written && is_own && matches!(ty.kind, TypeKind::Ref(_) | TypeKind::MutRef(_)) {
            self.error_at(
                "`own` and `ref` together are not a parameter mode: `own T` owns the \
                 argument, a bare `T` borrows it and `mut ref T` borrows it to write \
                 (core-semantics.md §4.1). Write one of them",
                own_span,
            );
        }
        // design.md § Escaping function values: "An `escaping` parameter is
        // owned ... `own` is not written beside `escaping`" (B-2026-11-04-69).
        if own_written
            && is_own
            && self
                .escaping_fn_types
                .contains(&crate::resolver::SpanKey::from_span(&ty.span))
        {
            self.error_at(
                "an `escaping` parameter is owned, so `own` is not written beside \
                 `escaping` (design.md § Escaping function values)",
                own_span,
            );
            // `own` and the whitespace character that must follow it.
            self.fix_edits.insert(
                crate::resolver::SpanKey::from_span(&own_span),
                crate::resolver::TextEdit {
                    offset: own_span.offset,
                    length: own_span.length + 1,
                    replacement: String::new(),
                },
            );
        }
        let default_value = if self.eat(&Token::Equal) {
            Some(self.parse_expression()?)
        } else {
            None
        };
        let doc_comment = self.take_pending_doc();
        Some(Param {
            span: self.span_from(&start),
            pattern,
            ty,
            default_value,
            doc_comment,
            is_comptime,
            is_frozen,
            is_own,
            is_named: false,
        })
    }

    /// A parameter mode written before the parameter's name instead of in
    /// its type: `own nums: T`, `mut ref v: T`, `ref v: T` or `mut v: T`. A
    /// receiver spells its mode before `self` (`own self`), which is what
    /// invites the slip; a parameter writes it in the type (`nums: own T`,
    /// design.md § Parameter modes). Reports it with the machine-applicable
    /// move where there is one, consumes the mode words so the parameter
    /// parses on, and returns whether the mode was `own` (B-2026-10-12-12).
    fn misplaced_param_mode(&mut self) -> bool {
        let words = match (self.peek_token_ref(), self.peek_token_ref_at(1)) {
            (Token::Identifier { name, raw: false }, _) if name == "own" => 1,
            (Token::Mut, Token::Ref) => 2,
            (Token::Ref | Token::Mut, _) => 1,
            _ => return false,
        };
        let name_at = self.pos + words;
        let (Some(name_tok), Some(colon)) =
            (self.tokens.get(name_at), self.tokens.get(name_at + 1))
        else {
            return false;
        };
        let Token::Identifier { name, raw } = &name_tok.token else {
            return false;
        };
        if colon.token != Token::Colon {
            return false;
        }
        let name = if *raw {
            format!("r#{name}")
        } else {
            name.clone()
        };
        let start = self.tokens[self.pos].span;
        let name_span = name_tok.span;
        let colon_end = colon.span.offset + colon.span.length;
        let mode = match words {
            2 => "mut ref",
            _ => match self.peek_token_ref() {
                Token::Ref => "ref",
                Token::Mut => "mut",
                _ => "own",
            },
        };
        let (advice, edit) = match mode {
            // `x: ref T` is the redundant spelling of a bare `T`: drop it.
            "ref" => (
                format!("a bare `{name}: T` already borrows, so drop the `ref`"),
                Some((start.offset, name_span.offset - start.offset, String::new())),
            ),
            // `mut v: T` is Rust's owned parameter that the body changes,
            // so the edit writes `v: own T` and a `let mut v = v;` at the
            // body's start (kata 2008); `v: mut ref T`, which changes the
            // caller's value, would change the contract, so it stays advice.
            "mut" => {
                // A scalar is copied in, so a bare `v: i32` is already the
                // body's own value and `own` would say nothing (kata 2169's
                // `mut num1: i32`).
                let copied = matches!(
                    self.tokens.get(name_at + 2).map(|t| &t.token),
                    Some(Token::Identifier { name: ty, raw: false }) if matches!(
                        ty.as_str(),
                        "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8" | "u16"
                            | "u32" | "u64" | "u128" | "usize" | "f32" | "f64" | "bool" | "char"
                    )
                );
                self.pattern_muts.push((
                    crate::resolver::SpanKey::from_span(&start),
                    crate::resolver::TextEdit {
                        offset: start.offset,
                        length: colon_end - start.offset,
                        replacement: if copied {
                            format!("{name}:")
                        } else {
                            format!("{name}: own")
                        },
                    },
                    name.clone(),
                ));
                let advice = if copied {
                    format!(
                        "Rust's `mut {name}: T` is a copy the body changes: a scalar \
                         parameter is already copied in, so write `{name}: T` and `let mut \
                         {name} = {name};` at the body's start, or `{name}: mut ref T` to \
                         change the caller's value"
                    )
                } else {
                    format!(
                        "Rust's `mut {name}: T` is an owned parameter the body changes: \
                         write `{name}: own T` and `let mut {name} = {name};` at the body's \
                         start, or `{name}: mut ref T` to change the caller's value"
                    )
                };
                (advice, None)
            }
            _ => (
                format!("write `{name}: {mode} T`"),
                Some((
                    start.offset,
                    colon_end - start.offset,
                    format!("{name}: {mode}"),
                )),
            ),
        };
        let receiver = if mode == "mut" { "mut ref" } else { mode };
        self.errors.push(ParseError {
            message: format!(
                "a parameter's mode is written in its type, not before its name \
                 (only a receiver writes it first, as in `{receiver} self`): {advice}"
            ),
            span: start,
            kind: super::ParseErrorKind::UnexpectedToken,
        });
        if let Some((offset, length, replacement)) = edit {
            self.fix_edits.insert(
                crate::resolver::SpanKey::from_span(&start),
                crate::resolver::TextEdit {
                    offset,
                    length,
                    replacement,
                },
            );
        }
        for _ in 0..words {
            self.advance();
        }
        mode == "own"
    }

    /// Speculatively recognize the shape `fn f(TYPE)` — a TYPE in parameter
    /// position with no preceding name+colon. Returns `Some(ty)` after
    /// emitting the focused anonymous-parameter diagnostic; the caller
    /// recovers by treating the parameter as `_: TY` so the rest of the
    /// signature keeps parsing. Returns `None` if the position does not
    /// look like an anonymous param (the parser state is fully restored,
    /// including any errors `parse_type` produced before deciding the
    /// position was something else).
    fn try_parse_anonymous_param_type(&mut self) -> Option<TypeExpr> {
        // Cheap rule-out: positions that start a normal name-bound parameter.
        match self.peek_token_ref() {
            // `_: TY` — the wildcard pattern path; treat as a normal param.
            Token::Underscore => return None,
            // `name: TY` and `name { … }` (struct destructure) and
            // `name(…)` (tuple-struct destructure) all start a pattern.
            Token::Identifier { .. } => {
                let next = self.tokens.get(self.pos + 1).map(|t| &t.token);
                if matches!(
                    next,
                    Some(Token::Colon) | Some(Token::LeftBrace) | Some(Token::LeftParen)
                ) {
                    return None;
                }
            }
            _ => {}
        }

        let saved_pos = self.pos;
        let saved_errors_len = self.errors.len();
        let ty = self.parse_type();

        // Only recognize the anonymous shape when the type parse succeeded
        // and landed on a token that ends a parameter (`,` / `)` / `=`).
        // Anything else means we miss-classified — restore state so the
        // caller's normal pattern-then-type parse runs and produces the
        // existing diagnostic.
        let landed_well = matches!(
            self.peek_token(),
            Token::Comma | Token::RightParen | Token::Equal
        );
        let ty = match (ty, landed_well) {
            (Some(ty), true) => ty,
            _ => {
                self.pos = saved_pos;
                self.errors.truncate(saved_errors_len);
                return None;
            }
        };

        let (code, kind_label) = match self.fn_context_stack.last() {
            Some(FnContext::TraitMethod) => ("E_TRAIT_METHOD_ANONYMOUS_PARAM", "trait method"),
            // Default to the free-function diagnostic when the context
            // stack is empty (defensive — every signature site should
            // have pushed before reaching `parse_param`).
            _ => ("E_FN_ANONYMOUS_PARAM", "function"),
        };
        let type_text = render_type_for_diagnostic(&ty);
        self.errors.push(ParseError {
            kind: crate::parser::ParseErrorKind::Syntax,
            message: format!(
                "error[{code}]: {kind_label} parameters require a name; \
                 write `_: {type_text}` for an unused parameter, or \
                 `arg: {type_text}` for a meaningful name"
            ),
            span: ty.span,
        });
        Some(ty)
    }

    /// Parse an irrefutable pattern for a function parameter position.
    /// Supports: identifier, `_`, tuple `(a, b)`, and struct `Name { x, y }`.
    /// At `mut name` in a parameter pattern: report it as Rust syntax,
    /// queue the fix (drop the `mut`, rebind in the body) on
    /// `pattern_muts`, and step past the `mut`. `closure` marks the
    /// top-level closure parameter, which gets its own wording.
    pub(crate) fn report_param_pattern_mut(&mut self, closure: bool) {
        let mut_span = self.current_span();
        let next = self.tokens.get(self.pos + 1).map(|t| t.span.offset);
        let Token::Identifier { name, .. } = self.peek_token_ref_at(1) else {
            return;
        };
        let name = name.clone();
        if closure {
            self.error(&format!(
                "`mut {name}` on a closure parameter is Rust syntax -- Kāra has no \
                 `mut` in a pattern; a closure parameter takes its mode from the \
                 slot it fills, so rebind it in the body: `let mut {name} = {name};`"
            ));
        } else {
            self.error(&format!(
                "`mut {name}` inside a parameter's pattern is Rust syntax -- Kāra has \
                 no `mut` in a pattern; rebind it in the body: `let mut {name} = {name};`"
            ));
        }
        self.pattern_muts.push((
            crate::resolver::SpanKey::from_span(&mut_span),
            crate::resolver::TextEdit {
                offset: mut_span.offset,
                length: next.map_or(mut_span.length, |n| n - mut_span.offset),
                replacement: String::new(),
            },
            name,
        ));
        self.advance();
    }

    pub(crate) fn parse_param_pattern(&mut self) -> Option<Pattern> {
        let start = self.current_span();
        match self.peek_token_ref() {
            // Wildcard
            Token::Underscore => {
                self.advance();
                Some(Pattern {
                    id: crate::ids::NodeId::DUMMY,
                    kind: PatternKind::Wildcard,
                    span: self.span_from(&start),
                })
            }
            // Tuple destructuring: (a, b, ...)
            Token::LeftParen => {
                self.advance();
                let mut patterns = Vec::new();
                while !self.check(&Token::RightParen) && !self.is_at_end() {
                    patterns.push(self.parse_param_pattern()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RightParen)?;
                Some(Pattern {
                    id: crate::ids::NodeId::DUMMY,
                    kind: PatternKind::Tuple(patterns),
                    span: self.span_from(&start),
                })
            }
            // `[a, b, c]: Array[i64, 3]`, and `ref name` / `mut ref name`
            // inside a destructured parameter: any irrefutable pattern may
            // stand in parameter position (design.md § Destructuring
            // parameters; B-2026-11-18-27), so these take the general
            // grammar, and the typechecker judges irrefutability against
            // the declared type.
            Token::LeftBracket | Token::Ref => self.parse_single_pattern(),
            Token::Mut if matches!(self.peek_token_ref_at(1), Token::Ref) => {
                self.parse_single_pattern()
            }
            // `name @ (a, b)`, a qualified variant `E.A(x)`, and Rust's
            // `E::A(x)`: the general grammar too (B-2026-11-18-27).
            Token::Identifier { .. }
                if matches!(
                    self.peek_token_ref_at(1),
                    Token::At | Token::Dot | Token::ColonColon
                ) =>
            {
                self.parse_single_pattern()
            }
            // Identifier — could be plain binding or struct destructure `Name { ... }`
            Token::Identifier { .. } => {
                let name = self.expect_identifier()?;
                if self.check(&Token::LeftBrace) {
                    // Struct destructuring: Name { field1, field2: pat, ... }
                    self.advance();
                    let mut fields = Vec::new();
                    let mut has_rest = false;
                    while !self.check(&Token::RightBrace) && !self.is_at_end() {
                        // `Request { headers, .. }`: the fields not named are
                        // ignored (design.md § Patterns, B-2026-11-04-63).
                        if self.check(&Token::DotDot) {
                            let dotdot_span = self.current_span();
                            self.advance();
                            has_rest = true;
                            if self.eat(&Token::Comma) && !self.check(&Token::RightBrace) {
                                self.errors.push(super::ParseError {
                                    kind: crate::parser::ParseErrorKind::Syntax,
                                    message: "error[E_REST_PATTERN_NOT_LAST]: `..` must be \
                                              the last item of a struct pattern"
                                        .to_string(),
                                    span: dotdot_span,
                                });
                            }
                            break;
                        }
                        let fstart = self.current_span();
                        // `Req { ref h, body }`: the shorthand field takes
                        // its binding mode, as in any struct pattern
                        // (design.md § Binding modes in patterns;
                        // B-2026-11-18-27).
                        if self.check(&Token::Ref)
                            || (self.check(&Token::Mut)
                                && matches!(self.peek_token_ref_at(1), Token::Ref))
                        {
                            let pattern = self.parse_single_pattern()?;
                            let name = match &pattern.kind {
                                PatternKind::Binding(name) => name.clone(),
                                _ => {
                                    self.error(
                                        "expected a field name after `ref` in a struct pattern",
                                    );
                                    String::new()
                                }
                            };
                            fields.push(FieldPattern {
                                name,
                                pattern: Some(pattern),
                                span: self.span_from(&fstart),
                            });
                            if !self.eat(&Token::Comma) {
                                break;
                            }
                            continue;
                        }
                        let field_name = self.expect_identifier()?;
                        let sub_pattern = if self.eat(&Token::Colon) {
                            Some(self.parse_param_pattern()?)
                        } else {
                            None
                        };
                        fields.push(FieldPattern {
                            name: field_name,
                            pattern: sub_pattern,
                            span: self.span_from(&fstart),
                        });
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                    }
                    self.expect(&Token::RightBrace)?;
                    Some(Pattern {
                        id: crate::ids::NodeId::DUMMY,
                        kind: PatternKind::Struct {
                            path: vec![name],
                            fields,
                            has_rest,
                        },
                        span: self.span_from(&start),
                    })
                } else if self.check(&Token::LeftParen) {
                    // `Some(x): Option[i64]` can fail and `Id(n): Id` over a
                    // distinct type cannot; the typechecker refuses the
                    // first against the declared type (design.md §
                    // Destructuring parameters; B-2026-11-04-69,
                    // B-2026-11-18-27).
                    self.advance();
                    let mut patterns = Vec::new();
                    while !self.check(&Token::RightParen) && !self.is_at_end() {
                        patterns.push(self.parse_param_pattern()?);
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                    }
                    self.expect(&Token::RightParen)?;
                    let span = self.span_from(&start);
                    // Rust's `|Reverse(s)| s` over a `BinaryHeap<Reverse<T>>`'s
                    // items, in a program that uses `std::cmp::Reverse`:
                    // Kāra's heap holds the value itself, so the parameter is
                    // the inner pattern (kata 1086, B-2026-11-09-42). Where a
                    // `Reverse` stays, every one does, as `std.cmp.Reverse`,
                    // and the parameter is its struct pattern
                    // (B-2026-11-10-41).
                    let unwrapped = match patterns.as_slice() {
                        [inner] if name == "Reverse" && self.uses_rust_reverse() => self
                            .source_at(inner.span.offset, inner.span.length)
                            .map(str::to_string),
                        _ => None,
                    };
                    // Any other `Name(..)` is the typechecker's to judge:
                    // `Some(x)` can fail, a distinct type's `Id(n)` cannot,
                    // and only the declared type tells (B-2026-11-18-27).
                    if let Some(inner) = unwrapped {
                        let stays = self.rust_reverse_stays();
                        let (message, replacement) = if stays {
                            (
                                format!(
                                    "`Reverse` is a struct, not a tuple: its fields have \
                                     names, so its pattern is `Reverse {{ value: {inner} }}`"
                                ),
                                format!("Reverse {{ value: {inner} }}"),
                            )
                        } else {
                            (
                                format!(
                                    "`Reverse({inner})` is Rust's `std::cmp::Reverse`, which \
                                     Kāra has no use for: its `PriorityQueue` holds the value \
                                     itself, so the parameter is `{inner}`"
                                ),
                                inner,
                            )
                        };
                        self.error_at(&message, span);
                        self.fix_edits.insert(
                            crate::resolver::SpanKey::from_span(&span),
                            crate::resolver::TextEdit {
                                offset: span.offset,
                                length: span.length,
                                replacement,
                            },
                        );
                    }
                    Some(Pattern {
                        id: crate::ids::NodeId::DUMMY,
                        kind: PatternKind::TupleVariant {
                            path: vec![name],
                            patterns,
                        },
                        span,
                    })
                } else {
                    // Simple binding
                    let name_span = self.span_from(&start);
                    // A `comptime T: Type` param binds a `Type` value, so its
                    // Type-class name is allowed (flag set by `parse_param`).
                    if !self.allow_type_class_param_name {
                        self.check_ident_class(&name, IdentClass::Value, "parameter", name_span);
                    }
                    Some(Pattern {
                        id: crate::ids::NodeId::DUMMY,
                        kind: PatternKind::Binding(name),
                        span: self.span_from(&start),
                    })
                }
            }
            Token::Amp | Token::AmpAmp => {
                self.skip_rust_amp_pattern();
                self.parse_param_pattern()
            }
            // `(mut a, b)` inside a parameter's pattern (B-2026-11-04-76):
            // Rust syntax, as in any pattern. A top-level `mut x` was
            // answered by the caller (the closure's or the `fn`'s own
            // report), so this is a nested one; the caller takes it from
            // `pattern_muts` and fixes it in the body.
            Token::Mut if matches!(self.peek_token_ref_at(1), Token::Identifier { .. }) => {
                self.report_param_pattern_mut(false);
                self.parse_param_pattern()
            }
            _ => {
                if self.recover_keyword_as_ident("parameter pattern") {
                    return self.parse_param_pattern();
                }
                self.error_unexpected_ident("parameter pattern");
                None
            }
        }
    }

    // ── Structs ──────────────────────────────────────────────────

    /// `struct Name(T);` is a Rust tuple struct, which Kāra does not have.
    /// The fix names its fields (`value` for one, `f0`, `f1`, .. for more)
    /// and keeps their types; a call `Name(x)` and a `.0` are then refused
    /// with the literal and the field as their fixes. Called at the `(`;
    /// consumes through the `;`.
    fn reject_tuple_struct(&mut self, name: &str) {
        let open = self.pos;
        let mut depth = 0usize;
        let mut close = None;
        // Each field's first and last token, split at top-level commas.
        let mut fields: Vec<(usize, usize)> = Vec::new();
        let mut start = open + 1;
        for (i, t) in self.tokens.iter().enumerate().skip(open) {
            match t.token {
                Token::LeftParen | Token::LeftBracket => depth += 1,
                Token::RightParen | Token::RightBracket => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        if start < i {
                            fields.push((start, i - 1));
                        }
                        close = Some(i);
                        break;
                    }
                }
                Token::Comma if depth == 1 => {
                    if start < i {
                        fields.push((start, i - 1));
                    }
                    start = i + 1;
                }
                Token::LeftBrace | Token::RightBrace | Token::Semicolon | Token::EOF => break,
                _ => {}
            }
        }
        let Some(close) = close else {
            self.error("Expected `{` after struct name; a struct with no fields is `{}`");
            return;
        };
        let at = self.current_span();
        let mut end = close + 1;
        if self.tokens.get(end).map(|t| &t.token) == Some(&Token::Semicolon) {
            end += 1;
        }
        let names: Vec<String> = if fields.len() == 1 {
            vec!["value".to_string()]
        } else {
            (0..fields.len()).map(|i| format!("f{i}")).collect()
        };
        let text = |p: &Self, (a, b): (usize, usize)| -> Option<(bool, String)> {
            let is_pub = p.tokens[a].token == Token::Pub;
            let a = if is_pub { a + 1 } else { a };
            if a > b {
                return None;
            }
            let (x, y) = (p.tokens[a].span, p.tokens[b].span);
            let (src, base) = p.source.as_ref()?;
            let t =
                src.get(x.offset.checked_sub(*base)?..(y.offset + y.length).checked_sub(*base)?)?;
            (!t.contains(['\n', '/'])).then(|| (is_pub, t.to_string()))
        };
        let typed: Option<Vec<String>> = fields
            .iter()
            .zip(&names)
            .map(|(&f, n)| {
                text(self, f)
                    .map(|(is_pub, t)| format!("{}{n}: {t}", if is_pub { "pub " } else { "" }))
            })
            .collect();
        let body = match &typed {
            Some(fs) if fs.is_empty() => " {}".to_string(),
            Some(fs) => format!(" {{ {} }}", fs.join(", ")),
            None => " { .. }".to_string(),
        };
        let first = names.first().map_or("value", String::as_str);
        self.error_at(
            &format!(
                "`struct {name}(..)` is a Rust tuple struct, which Kāra does not have: a \
                 struct names its fields, `struct {name}{body}`, built as `{name} {{ {first}: x \
                 }}` and read as `.{first}` (design.md §5 Structs; a wrapper that only tags a \
                 value can be a `distinct type`, § Distinct types)"
            ),
            at,
        );
        if typed.is_some() {
            let last = self.tokens[end - 1].span;
            let from = self.tokens[open - 1].span;
            let from = from.offset + from.length;
            self.fix_edits.insert(
                crate::resolver::SpanKey::from_span(&at),
                crate::resolver::TextEdit {
                    offset: from,
                    length: last.offset + last.length - from,
                    replacement: body,
                },
            );
        }
        self.pos = end;
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_struct_def(
        &mut self,
        attributes: Vec<Attribute>,
        is_pub: bool,
        is_private: bool,
        is_shared: bool,
        is_par: bool,
        kind_keyword_span: Option<Span>,
    ) -> Option<StructDef> {
        let depth = self.effect_var_stack.len();
        let def = self.parse_struct_def_scoped(
            attributes,
            is_pub,
            is_private,
            is_shared,
            is_par,
            kind_keyword_span,
        );
        self.effect_var_stack.truncate(depth);
        def
    }

    fn parse_struct_def_scoped(
        &mut self,
        attributes: Vec<Attribute>,
        is_pub: bool,
        is_private: bool,
        is_shared: bool,
        is_par: bool,
        kind_keyword_span: Option<Span>,
    ) -> Option<StructDef> {
        let start = self.current_span();
        let struct_keyword_span = self.current_span();
        self.expect(&Token::Struct)?;
        let name = self.expect_identifier()?;
        let name_span = self.span_from(&start);
        self.check_ident_class(&name, IdentClass::Type, "struct", name_span);
        if !is_pub {
            self.offer_type_rename(&name, name_span);
        }
        // Take the item-level doc *before* descending into the body —
        // field-level doc collection inside `parse_struct_body` would
        // otherwise overwrite it.
        let doc_comment = self.take_pending_doc();
        self.generic_defaults_ok = true;
        let generic_params = self.parse_optional_generic_params();
        self.generic_defaults_ok = false;
        self.push_effect_scope(generic_params.as_ref());
        let where_clause = self.parse_optional_where_clause();

        // design.md §5 Structs: "A struct with no fields is declared and
        // built with empty braces ... The form `struct Marker;` is not
        // valid" (B-2026-11-04-60). It was accepted as sugar while the spec's
        // typestate example used it (B-2026-08-23-10); it is refused now,
        // with the braces as the fix, and parsing goes on as `{}`.
        let (fields, invariants, impl_invariants) = if self.check(&Token::Semicolon) {
            let semi = self.current_span();
            self.advance();
            self.error_at(
                &format!(
                    "`struct {name};` is not valid: a struct with no fields is written \
                     with empty braces, `struct {name} {{}}` (design.md §5 Structs)"
                ),
                semi,
            );
            self.fix_edits.insert(
                crate::resolver::SpanKey::from_span(&semi),
                crate::resolver::TextEdit {
                    offset: semi.offset,
                    length: semi.length,
                    replacement: " {}".to_string(),
                },
            );
            (Vec::new(), Vec::new(), Vec::new())
        } else {
            if self.check(&Token::LeftParen) {
                self.reject_tuple_struct(&name);
                return None;
            }
            if !self.check(&Token::LeftBrace) {
                self.error("Expected `{` after struct name; a struct with no fields is `{}`");
                return None;
            }
            let open = self.current_span();
            self.expect(&Token::LeftBrace)?;
            let body = self.parse_struct_body()?;
            if !self.check(&Token::RightBrace) && self.at_next_item() {
                // The struct ends where the next item begins; that item
                // parses on as itself (B-2026-10-29-17).
                let line = self.current_span().line;
                self.error_at(
                    &format!(
                        "unclosed `{{` of struct `{name}`: its `}}` is missing before the \
                         item on line {line}"
                    ),
                    open,
                );
            } else {
                self.expect(&Token::RightBrace)?;
            }
            body
        };

        let no_rc = attributes.iter().any(|a| a.is_bare("no_rc"));
        // `#[non_exhaustive]` is a bare type-level attribute. Set the
        // flag at parse so the resolver / typechecker / exhaustiveness
        // pass can consult it without re-walking attributes. Placement
        // validation (must be on `pub`, rejected on traits / fns /
        // variants / impl blocks / type aliases) lives in the resolver
        // — mirrors the `#[compiler_builtin]` split between parser-
        // captures-flag and resolver-validates-placement.
        let is_non_exhaustive = attributes.iter().any(|a| a.is_bare("non_exhaustive"));
        let deprecation = self.scan_deprecated_attr(&attributes);
        let unstable = self.scan_unstable_attr(&attributes);
        let lint_overrides = self.scan_lint_level_attrs(&attributes);

        let head = self.item_head_on(&struct_keyword_span);
        Some(StructDef {
            span: self.span_from(&start),
            head,
            attributes,
            doc_comment,
            is_pub,
            is_private,
            is_shared,
            is_par,
            struct_keyword_span,
            kind_keyword_span,
            no_rc,
            name,
            generic_params,
            where_clause,
            fields,
            invariants,
            impl_invariants,
            stdlib_origin: false,
            deprecation,
            unstable,
            is_non_exhaustive,
            lint_overrides,
        })
    }

    // ── Unions ───────────────────────────────────────────────────

    fn parse_union_def(
        &mut self,
        attributes: Vec<Attribute>,
        is_pub: bool,
        is_private: bool,
    ) -> Option<UnionDef> {
        let start = self.current_span();
        self.expect_kw("union")?;
        let name = self.expect_identifier()?;
        let name_span = self.span_from(&start);
        self.check_ident_class(&name, IdentClass::Type, "union", name_span);
        let doc_comment = self.take_pending_doc();

        // Generic / tuple / where-clause forms are rejected at parse —
        // v1 FFI unions are non-generic and brace-bodied only.
        if self.check(&Token::LeftBracket) {
            self.error(&format!(
                "error[E_UNION_GENERICS_FORBIDDEN]: generic parameters are not \
                 allowed on union declarations; `union {name}[…]` is rejected — \
                 FFI unions are non-generic per design.md § FFI Unions",
            ));
            // Best-effort recovery: skip until we see `{` or run out.
            while !self.check(&Token::LeftBrace) && !self.is_at_end() {
                self.advance();
            }
        }
        if self.check(&Token::LeftParen) {
            self.error(&format!(
                "error[E_UNION_TUPLE_FORBIDDEN]: tuple-style union declarations \
                 are not allowed; write `union {name} {{ field_name: T, … }}` \
                 with named fields",
            ));
            while !self.check(&Token::LeftBrace) && !self.is_at_end() {
                self.advance();
            }
        }
        if self.at_kw("where") {
            let at = self.current_span();
            self.error(
                "error[E_UNION_WHERE_FORBIDDEN]: where-clauses are not allowed \
                 on union declarations; FFI unions are non-generic so there \
                 is nothing to bound",
            );
            self.advance();
            while !self.check(&Token::LeftBrace) && !self.is_at_end() {
                self.advance();
            }
            // The fix deletes the clause, through to the `{`: it bounds
            // nothing, so the union means the same without it.
            if self.check(&Token::LeftBrace) {
                self.fix_edits.insert(
                    crate::resolver::SpanKey::from_span(&at),
                    crate::resolver::TextEdit {
                        offset: at.offset,
                        length: self.current_span().offset - at.offset,
                        replacement: String::new(),
                    },
                );
            }
        }

        self.expect(&Token::LeftBrace)?;
        let fields = self.parse_union_fields()?;
        self.expect(&Token::RightBrace)?;

        if fields.is_empty() {
            self.error(&format!(
                "error[E_EMPTY_UNION]: union `{name}` declares no fields; empty \
                 unions have no storage and no use — declare at least one field"
            ));
        }

        let deprecation = self.scan_deprecated_attr(&attributes);
        let unstable = self.scan_unstable_attr(&attributes);
        let lint_overrides = self.scan_lint_level_attrs(&attributes);

        Some(UnionDef {
            span: self.span_from(&start),
            attributes,
            doc_comment,
            is_pub,
            is_private,
            name,
            fields,
            stdlib_origin: false,
            deprecation,
            unstable,
            lint_overrides,
        })
    }

    fn parse_union_fields(&mut self) -> Option<Vec<UnionField>> {
        let mut fields = Vec::new();
        while !self.check(&Token::RightBrace) && !self.is_at_end() {
            self.collect_leading_doc_comments();
            let start = self.current_span();
            let attributes = self.parse_attributes();
            let is_pub = self.eat_pub();
            // `mut` on a union field is rejected: every field shares
            // storage with every other field, so per-field mutability
            // is not a meaningful annotation. Assignment to a union
            // field is unconditionally safe regardless.
            if self.check(&Token::Mut) {
                let at = self.current_span();
                self.error(
                    "error[E_UNION_FIELD_MUT_FORBIDDEN]: `mut` is not allowed \
                     on union fields; all union fields share storage and \
                     writes are unconditionally permitted",
                );
                self.advance();
                // The fix deletes `mut` and the space after it: every field
                // is writable already.
                self.fix_edits.insert(
                    crate::resolver::SpanKey::from_span(&at),
                    crate::resolver::TextEdit {
                        offset: at.offset,
                        length: self.current_span().offset - at.offset,
                        replacement: String::new(),
                    },
                );
            }
            let name = self.expect_identifier()?;
            let name_span = self.span_from(&start);
            self.check_ident_class(&name, IdentClass::Value, "union field", name_span);
            self.expect(&Token::Colon)?;
            let ty = self.parse_type()?;
            let doc_comment = self.take_pending_doc();
            fields.push(UnionField {
                span: self.span_from(&start),
                attributes,
                doc_comment,
                is_pub,
                name,
                ty,
            });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Some(fields)
    }

    fn parse_struct_fields(&mut self) -> Option<Vec<StructField>> {
        let mut fields = Vec::new();
        while !self.check(&Token::RightBrace) && !self.is_at_end() {
            self.collect_leading_doc_comments();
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
            let ty = self.parse_type()?;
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
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Some(fields)
    }

    // ── Enums ────────────────────────────────────────────────────

    /// An enum's `[with E]` is in scope in its variants' payload types.
    fn parse_enum_def(
        &mut self,
        attributes: Vec<Attribute>,
        is_pub: bool,
        is_private: bool,
        is_shared: bool,
        is_par: bool,
    ) -> Option<EnumDef> {
        let depth = self.effect_var_stack.len();
        let def = self.parse_enum_def_scoped(attributes, is_pub, is_private, is_shared, is_par);
        self.effect_var_stack.truncate(depth);
        def
    }

    fn parse_enum_def_scoped(
        &mut self,
        attributes: Vec<Attribute>,
        is_pub: bool,
        is_private: bool,
        is_shared: bool,
        is_par: bool,
    ) -> Option<EnumDef> {
        let start = self.current_span();
        self.expect(&Token::Enum)?;
        let name = self.expect_identifier()?;
        let name_span = self.span_from(&start);
        self.check_ident_class(&name, IdentClass::Type, "enum", name_span);
        if !is_pub {
            self.offer_type_rename(&name, name_span);
        }
        // Take the item-level doc *before* descending into the variant list
        // — variant-level doc collection inside `parse_variant` would
        // otherwise overwrite it.
        let doc_comment = self.take_pending_doc();
        self.generic_defaults_ok = true;
        let generic_params = self.parse_optional_generic_params();
        self.generic_defaults_ok = false;
        self.push_effect_scope(generic_params.as_ref());
        let where_clause = self.parse_optional_where_clause();

        self.expect(&Token::LeftBrace)?;
        let mut variants = Vec::new();
        while !self.check(&Token::RightBrace) && !self.is_at_end() {
            let variant = self.parse_variant(!is_pub)?;
            variants.push(variant);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RightBrace)?;

        let is_non_exhaustive = attributes.iter().any(|a| a.is_bare("non_exhaustive"));
        let deprecation = self.scan_deprecated_attr(&attributes);
        let unstable = self.scan_unstable_attr(&attributes);
        let lint_overrides = self.scan_lint_level_attrs(&attributes);

        let head = self.item_head_on(&start);
        Some(EnumDef {
            span: self.span_from(&start),
            head,
            attributes,
            doc_comment,
            is_pub,
            is_private,
            is_shared,
            is_par,
            name,
            generic_params,
            where_clause,
            variants,
            stdlib_origin: false,
            deprecation,
            unstable,
            is_non_exhaustive,
            lint_overrides,
        })
    }

    /// `offer_rename`: the enum is private, so a variant's every use is in
    /// this file and a misclassed name can be renamed at each of them.
    fn parse_variant(&mut self, offer_rename: bool) -> Option<Variant> {
        // Collect any `///` doc comments preceding this variant. Mirrors
        // the item-level pattern in `parse_item` — collect first, then
        // consume via `take_pending_doc` at construction.
        self.collect_leading_doc_comments();
        let start = self.current_span();
        // Attributes attached to this variant — `#[deprecated]`,
        // `#[diagnostic::*]`, etc. Doc comments come first per the
        // existing `///`-then-`#[...]` ordering used at item-level.
        let attributes = self.parse_attributes();
        let name = self.expect_identifier()?;
        let name_span = self.span_from(&start);
        self.check_ident_class(&name, IdentClass::Type, "enum variant", name_span);
        if offer_rename {
            self.offer_variant_rename(&name, name_span);
        }
        // Take the variant-level doc *before* descending into a struct
        // payload — per-field doc collection inside `parse_struct_fields`
        // would otherwise overwrite it. Mirrors the same fix in
        // `parse_struct_def` / `parse_enum_def`.
        let doc_comment = self.take_pending_doc();

        let kind = if self.check(&Token::LeftBrace) {
            // Struct variant
            self.advance();
            let fields = self.parse_struct_fields()?;
            self.expect(&Token::RightBrace)?;
            VariantKind::Struct(fields)
        } else if self.check(&Token::LeftParen) {
            // Tuple variant
            self.advance();
            let mut types = Vec::new();
            while !self.check(&Token::RightParen) && !self.is_at_end() {
                types.push(self.parse_type()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RightParen)?;
            VariantKind::Tuple(types)
        } else {
            VariantKind::Unit
        };

        // Explicit discriminant: `= CONST_EXPR` after the payload (design.md §
        // Explicit Discriminants on Payload Variants). Accepted on all three
        // variant forms; the const-folding + all-or-nothing / range / duplicate
        // / repr checks run in the typechecker at the enum-decl site. The value
        // is a general expression here — the typechecker rejects non-constant
        // shapes — mirroring how module bindings parse their RHS.
        let discriminant = if self.eat(&Token::Equal) {
            Some(self.parse_expression()?)
        } else {
            None
        };

        let deprecation = self.scan_deprecated_attr(&attributes);
        let unstable = self.scan_unstable_attr(&attributes);
        Some(Variant {
            span: self.span_from(&start),
            attributes,
            deprecation,
            unstable,
            doc_comment,
            name,
            kind,
            discriminant,
        })
    }

    // ── Layout ───────────────────────────────────────────────────

    fn parse_layout_def(&mut self, attributes: Vec<Attribute>, is_pub: bool) -> Option<LayoutDef> {
        let start = self.current_span();
        self.expect_kw("layout")?;
        let name = self.expect_identifier()?;
        // Layout names are Value-class — they bind to a logical collection
        // (e.g., `layout entities: Collection[Entity]`). The Type-class
        // identifier is the *element* type, not the layout itself.
        let name_span = self.span_from(&start);
        self.check_ident_class(&name, IdentClass::Value, "layout", name_span);
        self.expect(&Token::Colon)?;
        let collection_type = self.parse_type()?;

        self.expect(&Token::LeftBrace)?;
        let mut items = Vec::new();
        while !self.check(&Token::RightBrace) && !self.is_at_end() {
            if self.at_kw("group") {
                let gs = self.current_span();
                self.advance();
                let group_name = self.expect_identifier()?;
                self.expect(&Token::LeftBrace)?;
                let fields = self.parse_layout_field_list()?;
                self.expect(&Token::RightBrace)?;
                // Optional `align(N)` modifier after the closing brace.
                let align = if matches!(self.peek_token_ref(), Token::Identifier { ref name, .. } if name == "align")
                {
                    self.advance(); // consume `align`
                    self.expect(&Token::LeftParen)?;
                    let n = match self.peek_token_ref() {
                        &Token::Integer(n, _) => {
                            let v = n as u32;
                            self.advance();
                            v
                        }
                        _ => {
                            self.error("align(N) requires an integer literal");
                            0
                        }
                    };
                    self.expect(&Token::RightParen)?;
                    Some(n)
                } else {
                    None
                };
                items.push(LayoutItem::Group {
                    name: group_name,
                    fields,
                    align,
                    span: self.span_from(&gs),
                });
            } else {
                match self.peek_token_ref() {
                    Token::Identifier { ref name, .. } if name == "cold" => {
                        let cs = self.current_span();
                        self.advance(); // consume `cold`
                        self.expect(&Token::LeftBrace)?;
                        let fields = self.parse_layout_field_list()?;
                        self.expect(&Token::RightBrace)?;
                        items.push(LayoutItem::Cold {
                            fields,
                            span: self.span_from(&cs),
                        });
                    }
                    Token::Identifier { ref name, .. } if name == "split_by_variant" => {
                        let s = self.current_span();
                        self.advance();
                        items.push(LayoutItem::SplitByVariant(s));
                    }
                    _ => {
                        self.error(
                            "Expected 'group', 'cold', or 'split_by_variant' in layout block",
                        );
                        self.advance();
                    }
                }
            }
        }
        self.expect(&Token::RightBrace)?;

        let doc_comment = self.take_pending_doc();
        Some(LayoutDef {
            span: self.span_from(&start),
            attributes,
            doc_comment,
            is_pub,
            name,
            collection_type,
            items,
        })
    }

    /// Parse a comma-separated list of identifiers (field names) inside a layout group or cold body.
    /// Caller must consume the opening `{` before calling and the closing `}` after.
    fn parse_layout_field_list(&mut self) -> Option<Vec<String>> {
        let mut fields = Vec::new();
        while !self.check(&Token::RightBrace) && !self.is_at_end() {
            fields.push(self.expect_identifier()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Some(fields)
    }

    // ── Module-Level Bindings ────────────────────────────────────

    /// `[ATTRIBUTES] [VIS] let [mut] NAME[: TYPE] = INIT;` — module-level
    /// binding parser arm. Slice 1 of the design.md § Module-Level
    /// Bindings work surfaces the parser; downstream phases (slices 3-9)
    /// emit `E_MODULE_BINDING_NOT_YET_IMPLEMENTED` at the declaration
    /// site until they wire real semantics.
    ///
    /// Shape mirrors `parse_const_decl` with two structural differences:
    /// `mut` is optionally accepted between `let` and the identifier, and
    /// the `: TYPE` annotation is optional (when the initializer's type
    /// is unambiguous, the annotation may be elided — final-form
    /// inference rule lands in slice 5).
    fn parse_module_binding(
        &mut self,
        attributes: Vec<Attribute>,
        is_pub: bool,
        is_private: bool,
    ) -> Option<ModuleBinding> {
        let start = self.current_span();
        self.expect(&Token::Let)?;
        let is_mut = self.eat(&Token::Mut);
        // Capture the identifier's own span before `expect_identifier`
        // advances past it — `current_span()` points at the peeked token.
        // The resolver's Const-class naming fix (B-2026-07-06-3) needs the
        // name-only span to emit a machine-applicable rename edit.
        let name_span = self.current_span();
        let name = self.expect_identifier()?;
        // Slice 1 accepts the syntactic surface for downstream consumers.
        // The Const-class naming rule (all-caps with optional digits /
        // underscores) is the responsibility of slice 3's resolver step
        // per the tracker — emitting `E_MODULE_BINDING_NAMING` from there
        // keeps the parser slice purely syntactic.
        let ty = if self.eat(&Token::Colon) {
            Some(self.parse_type()?)
        } else {
            None
        };
        self.expect(&Token::Equal)?;
        let value = self.parse_expression()?;
        self.expect(&Token::Semicolon)?;
        let doc_comment = self.take_pending_doc();
        let deprecation = self.scan_deprecated_attr(&attributes);
        let unstable = self.scan_unstable_attr(&attributes);
        let lint_overrides = self.scan_lint_level_attrs(&attributes);
        Some(ModuleBinding {
            span: self.span_from(&start),
            attributes,
            doc_comment,
            is_pub,
            is_private,
            is_mut,
            name,
            name_span,
            ty,
            value,
            deprecation,
            unstable,
            lint_overrides,
        })
    }

    // ── Test cases ───────────────────────────────────────────────

    /// Parse a `test "name" { body }` top-level declaration. The
    /// 3-token lookahead at the dispatch site in `parse_item` has
    /// already verified the shape; this method is only entered when
    /// `test STRING_LITERAL {` is at the head of the stream, so the
    /// branches below are infallible relative to that contract (the
    /// `parse_block` call may still produce a parse error, which is
    /// propagated normally).
    pub(super) fn parse_test_case(&mut self, attributes: Vec<Attribute>) -> Option<TestCase> {
        let start = self.current_span();
        let doc_comment = self.take_pending_doc();
        // Consume the `test` contextual identifier — dispatched here
        // because the 3-token lookahead at the call site matched.
        self.advance();
        // Capture the case-name string literal + its span.
        let name_span = self.current_span();
        let name = match self.peek_token_ref() {
            Token::StringLiteral(s) => {
                let s = s.clone();
                self.advance();
                s
            }
            // Unreachable per the 3-token lookahead contract — guarded
            // here so a future refactor of the dispatch site can't
            // silently produce a malformed `TestCase`.
            _ => {
                self.error("expected case-name string literal after `test`");
                return None;
            }
        };
        let body = self.parse_block()?;
        Some(TestCase {
            span: self.span_from(&start),
            attributes,
            doc_comment,
            name,
            name_span,
            body,
        })
    }

    // ── Module & Import ──────────────────────────────────────────

    fn reject_mod_decl(&mut self) {
        let start = self.current_span();
        // Rust's inline `mod name { items }` in a one-file program: the fix
        // unwraps the items into the file, and `name::item` paths lose the
        // `name::` (B-2026-11-20-22). The braces are dropped from the tokens
        // too, so the items parse on as the file's own.
        if let (Token::Identifier { name, .. }, Token::LeftBrace) = (
            self.peek_token_ref_at(1).clone(),
            self.peek_token_ref_at(2).clone(),
        ) {
            let open = self.pos + 2;
            let mut depth = 0usize;
            let mut close = None;
            for (k, t) in self.tokens.iter().enumerate().skip(open) {
                match t.token {
                    Token::LeftBrace => depth += 1,
                    Token::RightBrace => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(k);
                            break;
                        }
                    }
                    Token::EOF => break,
                    _ => {}
                }
            }
            if let Some(close) = close {
                let brace = self.tokens[open].span;
                let head = Span {
                    length: brace.offset + brace.length - start.offset,
                    ..start
                };
                let shut = self.tokens[close].span;
                self.error_at(
                    &format!(
                        "`mod {name} {{ .. }}` is Rust's inline module -- in Kāra each \
                         `.kara` file is a module (design.md § Module System): the fix moves \
                         the items into this file and writes `{name}::item` as `item`"
                    ),
                    head,
                );
                self.fix_diffs.insert(
                    crate::resolver::SpanKey::from_span(&head),
                    vec![
                        crate::resolver::TextEdit {
                            offset: head.offset,
                            length: head.length,
                            replacement: String::new(),
                        },
                        crate::resolver::TextEdit {
                            offset: shut.offset,
                            length: shut.length,
                            replacement: String::new(),
                        },
                    ],
                );
                self.inline_mods.push(name);
                self.tokens.remove(close);
                self.pos = open + 1;
                return;
            }
        }
        self.advance(); // consume `mod`
                        // Consume an optional identifier and the rest of the declaration up
                        // to the next semicolon, so the parser resumes cleanly on the next
                        // item. If the user wrote `mod` followed by something other than the
                        // canonical `name ;` form (e.g. `mod foo { ... }`), the resync below
                        // will stop at the next item-starting token via the outer
                        // `synchronize_to_item` pass.
        let named = match self.peek_token_ref() {
            Token::Identifier { name, .. } => Some(name.clone()),
            _ => None,
        };
        if named.is_some() {
            self.advance();
        }
        let closed = named.is_some() && self.eat(&Token::Semicolon);
        let span = self.span_from(&start);
        self.errors.push(ParseError {
            kind: crate::parser::ParseErrorKind::Syntax,
            message: "`mod` declarations are not used in Kāra — module structure is derived from the directory tree. Each `.kara` file is its own module; put this file in the appropriate directory to define its module path. See `docs/design.md § Module System`."
                .to_string(),
            span,
        });
        // `mod wal;` names a file that is already a module, so the fix
        // deletes the line, with its `pub` and attributes (B-2026-11-27-91).
        // Rust's `mod` also brings the module's name into scope, so a file
        // that names `guests::X` outside its `use` lines gets the import
        // in the line's place (example:rv32).
        if closed {
            let replacement = match named.as_deref() {
                Some(name) if self.names_module_in_a_path(name) => format!("import {name};"),
                _ => String::new(),
            };
            let from = self.item_start.unwrap_or(start.offset).min(start.offset);
            let whole = Span {
                offset: from,
                length: span.offset + span.length - from,
                ..span
            };
            let length = if replacement.is_empty() {
                self.rust_use_line_length(whole)
            } else {
                whole.length
            };
            self.fix_edits.insert(
                crate::resolver::SpanKey::from_span(&span),
                crate::resolver::TextEdit {
                    offset: from,
                    length,
                    replacement,
                },
            );
        }
    }

    /// Whether the file names `name::item` or `name.item` outside a `use`
    /// line: a path through the module a Rust `mod name;` brought into scope.
    /// A `use` line that already binds the module itself (`use crate::name;`,
    /// `use crate::name::{self, X};`) answers no: its own fix imports it.
    fn names_module_in_a_path(&self, name: &str) -> bool {
        let mut in_use = false;
        let mut used = false;
        let mut imported = false;
        // In the current `use` line: the module named before a group, and a
        // `self` in it.
        let (mut grouped, mut self_in_line) = (false, false);
        let mut prev: Option<&Token> = None;
        for (k, t) in self.tokens.iter().enumerate() {
            let next = |d: usize| self.tokens.get(k + d).map(|n| &n.token);
            match &t.token {
                Token::Identifier { name: w, .. }
                    if w == "use"
                        && matches!(
                            prev,
                            None | Some(
                                Token::Semicolon
                                    | Token::RightBrace
                                    | Token::RightBracket
                                    | Token::Pub
                                    | Token::RightParen
                            )
                        ) =>
                {
                    in_use = true;
                }
                Token::Import => in_use = true,
                Token::Semicolon => {
                    imported |= in_use && grouped && self_in_line;
                    in_use = false;
                    grouped = false;
                    self_in_line = false;
                }
                Token::SelfValue if in_use => self_in_line = true,
                Token::Identifier { name: w, .. } if w == name && in_use => match next(1) {
                    Some(Token::Semicolon) => imported = true,
                    Some(Token::Identifier { name: a, .. }) if a == "as" => imported = true,
                    Some(Token::ColonColon | Token::Dot)
                        if matches!(next(2), Some(Token::LeftBrace)) =>
                    {
                        grouped = true
                    }
                    _ => {}
                },
                Token::Identifier { name: w, .. }
                    if w == name
                        && !matches!(prev, Some(Token::ColonColon | Token::Dot))
                        && matches!(next(1), Some(Token::ColonColon | Token::Dot)) =>
                {
                    used = true;
                }
                _ => {}
            }
            prev = Some(&t.token);
        }
        used && !imported
    }

    /// An `import` declaration as an item. The cursor sits on `import` (or on
    /// the `use` the caller has already diagnosed).
    fn import_item(&mut self, is_pub: bool) -> Option<Item> {
        let mut decls = self.parse_import_decl(is_pub)?;
        if decls.is_empty() {
            return None;
        }
        // Nested grouping can expand one statement into several
        // decls. The item loop takes one `Item` per call, so the
        // extras queue up and are drained there.
        let first = decls.remove(0);
        self.pending_extra_items
            .extend(decls.into_iter().map(Item::Import));
        Some(Item::Import(first))
    }

    /// Parse `import` declarations per design.md § Module System:
    ///
    /// ```text
    /// import a.b.Item;
    /// import a.b.Item as X;
    /// import a.b.{A, B as X};
    /// import a.b;              // binds the last segment (module or item)
    /// import a.b.*;            // wildcard — every accessible item of `a.b`
    /// import a.{b.{c, d}, e};  // nested grouping
    /// pub import a.b.Item;     // re-export (slice 7 consumer)
    /// ```
    ///
    /// `ImportDecl.path` is the module prefix (everything before the item /
    /// last-segment binding) and `ImportDecl.items` lists the names bound in
    /// the current scope.
    ///
    /// **Nested grouping desugars here.** design.md specifies
    /// `import a.{b.{c, d}, e}` as *equivalent to* `import a.b.c; import a.b.d;
    /// import a.e` — an expansion "before resolution". One source statement can
    /// therefore name leaves under several distinct prefixes, which a single
    /// `ImportDecl` (one `path`, many `items`) cannot represent, so the parse
    /// returns one decl per distinct prefix and the caller emits them all. A
    /// flat group (`a.b.{c, d}`) still yields exactly ONE decl with two items,
    /// as it always did — the split is driven by the prefixes actually present,
    /// not by the syntax used.
    fn parse_import_decl(&mut self, is_pub: bool) -> Option<Vec<ImportDecl>> {
        let start = self.current_span();
        self.advance(); // `import` (or a diagnosed `use`)
        self.import_is_pub = is_pub;
        self.rewrite_rust_import_path();
        self.reject_crate_import_root();

        let first_span = self.current_span();
        let first_name = self.expect_identifier()?;
        let mut leaves: Vec<ImportLeaf> = Vec::new();
        self.parse_import_subtree(vec![(first_name, first_span)], &mut leaves)?;
        self.expect(&Token::Semicolon)?;

        let span = self.span_from(&start);
        let mut decls = Self::group_import_leaves(leaves, span, is_pub);
        if !self.rust_only_import_leaves.is_empty() {
            for d in &mut decls {
                d.items
                    .retain(|it| !self.rust_only_import_leaves.contains(&it.span.offset));
            }
        }
        Some(decls)
    }

    /// Parse one dotted path and everything that hangs off it, appending a
    /// leaf per bound name. `prefix` is the path parsed so far (at least one
    /// segment); on entry the cursor sits just past its last segment.
    ///
    /// Recurses only through `{ ... }` groups, so depth is bounded by the
    /// source's brace nesting; the shared [`Parser::recursion_depth`] budget
    /// guards it exactly as it guards types and patterns.
    fn parse_import_subtree(
        &mut self,
        mut prefix: Vec<(String, Span)>,
        out: &mut Vec<ImportLeaf>,
    ) -> Option<()> {
        loop {
            if !self.eat(&Token::Dot) {
                // Dot-free path ended. The last segment is the bound name.
                let (name, name_span) = prefix.pop().expect("at least one segment parsed");
                let alias = if self.eat(&Token::As) {
                    Some(self.expect_identifier()?)
                } else {
                    None
                };
                out.push(ImportLeaf::Item {
                    path: prefix,
                    item: ImportItem {
                        span: name_span,
                        name,
                        alias,
                    },
                });
                return Some(());
            }
            // After a `.`: an identifier continues the path, `*` closes it as
            // a wildcard, `{` opens a group.
            if self.check(&Token::Star) {
                self.advance();
                if self.check(&Token::As) {
                    self.error(
                        "a wildcard import cannot be renamed — `import path.* as X;` is not a \
                         form; import the items you want to rename explicitly \
                         (`import path.{Item as X};`)",
                    );
                    return None;
                }
                if self.check(&Token::Dot) {
                    self.error(
                        "`*` must be the last segment of an import path — `import path.*.more;` \
                         is not a form",
                    );
                    return None;
                }
                out.push(ImportLeaf::Wildcard { path: prefix });
                return Some(());
            }
            if self.check(&Token::LeftBrace) {
                self.advance();
                let before = out.len();
                loop {
                    if self.check(&Token::RightBrace) {
                        break;
                    }
                    if self.check(&Token::Star) {
                        self.advance();
                        out.push(ImportLeaf::Wildcard {
                            path: prefix.clone(),
                        });
                    } else if self.check(&Token::SelfValue) {
                        // Rust's `{self, ..}`: the module itself. It binds
                        // the prefix's last segment, and the fix gives it an
                        // import of its own.
                        self.reject_self_in_import_group(&prefix);
                        self.advance();
                        let mut path = prefix.clone();
                        let (name, span) = path.pop().expect("a group follows a segment");
                        out.push(ImportLeaf::Item {
                            path,
                            item: ImportItem {
                                span,
                                name,
                                alias: None,
                            },
                        });
                    } else {
                        let seg_span = self.current_span();
                        let seg = self.expect_identifier()?;
                        let mut nested = prefix.clone();
                        nested.push((seg, seg_span));
                        if !self.enter_recursion() {
                            return None;
                        }
                        let inner = self.parse_import_subtree(nested, out);
                        self.exit_recursion();
                        inner?;
                    }
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RightBrace)?;
                if out.len() == before {
                    self.error("empty import group — `import path.{}` is not allowed");
                    return None;
                }
                return Some(());
            }
            let seg_span = self.current_span();
            let seg = self.expect_identifier()?;
            prefix.push((seg, seg_span));
        }
    }

    /// `a.b.{self, C}` is Rust's way to import the module `b` alongside its
    /// items; Kāra imports the module on its own line, `import a.b;`
    /// (B-2026-11-27-91). The cursor sits on the `self`.
    fn reject_self_in_import_group(&mut self, prefix: &[(String, Span)]) {
        let at = self.pos;
        let span = self.tokens[at].span;
        let tok = |i: usize| self.tokens.get(i).map(|t| &t.token);
        let path: Vec<&str> = prefix.iter().map(|(n, _)| n.as_str()).collect();
        let path = path.join(".");
        let message = format!(
            "`self` in an import group is Rust's -- Kāra imports the module on its own line: \
             `import {path};`"
        );
        // The group's `{` is the token before the `self`, or before a
        // `, self` at the end.
        let alone = matches!(tok(at.wrapping_sub(1)), Some(Token::LeftBrace))
            && matches!(tok(at + 1), Some(Token::RightBrace));
        let semi = (at..self.tokens.len())
            .find(|&i| matches!(self.tokens[i].token, Token::Semicolon | Token::EOF));
        let mut edits = Vec::new();
        if alone {
            // `a.b.{self}` is `a.b`.
            let dot = self.tokens[at - 2].span;
            let close = self.tokens[at + 1].span;
            edits.push(crate::resolver::TextEdit {
                offset: dot.offset,
                length: close.offset + close.length - dot.offset,
                replacement: String::new(),
            });
        } else if let Some(semi) = semi.filter(|&i| self.tokens[i].token == Token::Semicolon) {
            if matches!(tok(at + 1), Some(Token::Comma)) {
                edits.push(crate::resolver::TextEdit {
                    offset: span.offset,
                    length: self.tokens[at + 2].span.offset - span.offset,
                    replacement: String::new(),
                });
            } else if matches!(tok(at - 1), Some(Token::Comma)) {
                let comma = self.tokens[at - 1].span;
                edits.push(crate::resolver::TextEdit {
                    offset: comma.offset,
                    length: span.offset + span.length - comma.offset,
                    replacement: String::new(),
                });
            }
            // The line's own indent, for the new line after it.
            let semi_span = self.tokens[semi].span;
            let indent = self
                .source
                .as_ref()
                .and_then(|(source, base)| {
                    let line = source.get(..semi_span.offset.checked_sub(*base)?)?;
                    let line = &line[line.rfind('\n').map_or(0, |p| p + 1)..];
                    Some(line[..line.len() - line.trim_start().len()].to_string())
                })
                .unwrap_or_default();
            // `std::fs` / `std::io` alone is no import in Kāra (see
            // `reject_rust_fs_io_import`): the `self` just goes.
            if !edits.is_empty() && !matches!(path.as_str(), "std.fs" | "std.io") {
                let vis = if self.import_is_pub { "pub " } else { "" };
                edits.push(crate::resolver::TextEdit {
                    offset: semi_span.offset + semi_span.length,
                    length: 0,
                    replacement: format!("\n{indent}{vis}import {path};"),
                });
            }
        }
        self.error_at(&message, span);
        if !edits.is_empty() {
            self.fix_diffs
                .insert(crate::resolver::SpanKey::from_span(&span), edits);
        }
    }

    /// Fold the parsed leaves into `ImportDecl`s: consecutive item leaves that
    /// share a prefix collapse into one decl (so the common flat forms keep the
    /// exact AST shape they had before nested grouping existed), and every
    /// wildcard leaf becomes its own decl.
    fn group_import_leaves(leaves: Vec<ImportLeaf>, span: Span, is_pub: bool) -> Vec<ImportDecl> {
        let mut decls: Vec<ImportDecl> = Vec::new();
        for leaf in leaves {
            match leaf {
                ImportLeaf::Wildcard { path } => {
                    let (path, path_spans): (Vec<String>, Vec<Span>) = path.into_iter().unzip();
                    decls.push(ImportDecl {
                        span,
                        is_pub,
                        path,
                        path_spans,
                        items: Vec::new(),
                        is_wildcard: true,
                    });
                }
                ImportLeaf::Item { path, item } => {
                    let (path, path_spans): (Vec<String>, Vec<Span>) = path.into_iter().unzip();
                    match decls.last_mut() {
                        Some(last) if !last.is_wildcard && last.path == path => {
                            last.items.push(item);
                        }
                        _ => decls.push(ImportDecl {
                            span,
                            is_pub,
                            path,
                            path_spans,
                            items: vec![item],
                            is_wildcard: false,
                        }),
                    }
                }
            }
        }
        decls
    }

    // ── Constants ────────────────────────────────────────────────

    fn parse_const_decl(
        &mut self,
        attributes: Vec<Attribute>,
        is_pub: bool,
        is_private: bool,
    ) -> Option<ConstDecl> {
        let start = self.current_span();
        self.expect(&Token::Const)?;
        let name = self.expect_identifier()?;
        let name_span = self.span_from(&start);
        // A one-letter `const N` is Const class (CN-7).
        if !crate::lexer::is_one_letter_const(&name) {
            self.check_ident_class(&name, IdentClass::Const, "const", name_span);
        }
        self.expect(&Token::Colon)?;
        let ty = self.parse_type()?;
        self.expect(&Token::Equal)?;
        let value = self.parse_expression()?;
        self.expect(&Token::Semicolon)?;
        let doc_comment = self.take_pending_doc();
        let deprecation = self.scan_deprecated_attr(&attributes);
        let unstable = self.scan_unstable_attr(&attributes);
        let lint_overrides = self.scan_lint_level_attrs(&attributes);
        Some(ConstDecl {
            span: self.span_from(&start),
            attributes,
            doc_comment,
            is_pub,
            is_private,
            name,
            ty,
            value,
            deprecation,
            unstable,
            lint_overrides,
        })
    }

    // ── Alias & Independent ──────────────────────────────────────

    fn parse_alias_decl(&mut self) -> Option<AliasDecl> {
        let start = self.current_span();
        self.expect_kw("alias")?;
        let left = self.parse_path_segments()?;
        self.expect(&Token::Equal)?;
        let right = self.parse_path_segments()?;
        self.expect(&Token::Semicolon)?;
        Some(AliasDecl {
            span: self.span_from(&start),
            left,
            right,
        })
    }

    fn parse_independent_decl(&mut self) -> Option<IndependentDecl> {
        let start = self.current_span();
        self.expect_kw("independent")?;
        let left = self.parse_path_segments()?;
        self.expect(&Token::Comma)?;
        let right = self.parse_path_segments()?;
        self.expect(&Token::Semicolon)?;
        Some(IndependentDecl {
            span: self.span_from(&start),
            left,
            right,
        })
    }

    // ── Type Aliases ─────────────────────────────────────────────

    fn parse_type_alias(
        &mut self,
        attributes: Vec<Attribute>,
        is_pub: bool,
        is_private: bool,
    ) -> Option<TypeAliasDef> {
        let start = self.current_span();
        self.expect(&Token::Type)?;
        let name = self.expect_identifier()?;
        let name_span = self.span_from(&start);
        self.check_ident_class(&name, IdentClass::Type, "type alias", name_span);
        let generic_params = self.parse_optional_generic_params();
        self.expect(&Token::Equal)?;
        let ty = self.parse_type()?;
        let refinement = if self.eat_kw("where") {
            Some(self.parse_expression()?)
        } else {
            None
        };
        self.expect(&Token::Semicolon)?;
        let doc_comment = self.take_pending_doc();
        let deprecation = self.scan_deprecated_attr(&attributes);
        let unstable = self.scan_unstable_attr(&attributes);
        let lint_overrides = self.scan_lint_level_attrs(&attributes);
        Some(TypeAliasDef {
            span: self.span_from(&start),
            attributes,
            doc_comment,
            is_pub,
            is_private,
            name,
            generic_params,
            ty,
            refinement,
            deprecation,
            unstable,
            lint_overrides,
        })
    }

    // ── Distinct Types ─────────────────────────────────────────────

    fn parse_distinct_type(
        &mut self,
        attributes: Vec<Attribute>,
        is_pub: bool,
        is_private: bool,
    ) -> Option<DistinctTypeDef> {
        let start = self.current_span();
        self.expect_kw("distinct")?;
        if !self.eat(&Token::Type) {
            self.error("Expected 'type' after 'distinct'");
            return None;
        }
        let name = self.expect_identifier()?;
        let name_span = self.span_from(&start);
        self.check_ident_class(&name, IdentClass::Type, "distinct type", name_span);
        let generic_params = self.parse_optional_generic_params();
        self.expect(&Token::Equal)?;
        let base_type = self.parse_type()?;
        let refinement = if self.eat_kw("where") {
            Some(self.parse_expression()?)
        } else {
            None
        };
        self.expect(&Token::Semicolon)?;
        let doc_comment = self.take_pending_doc();
        let deprecation = self.scan_deprecated_attr(&attributes);
        let unstable = self.scan_unstable_attr(&attributes);
        let lint_overrides = self.scan_lint_level_attrs(&attributes);
        Some(DistinctTypeDef {
            span: self.span_from(&start),
            attributes,
            doc_comment,
            is_pub,
            is_private,
            name,
            generic_params,
            base_type,
            refinement,
            deprecation,
            unstable,
            lint_overrides,
        })
    }
}

/// One bound name (or one wildcard) parsed out of an `import` statement, with
/// the dotted prefix it hangs off. Nested grouping means a single statement can
/// produce leaves under several distinct prefixes;
/// [`Parser::group_import_leaves`] folds them back into `ImportDecl`s.
enum ImportLeaf {
    Item {
        path: Vec<(String, Span)>,
        item: ImportItem,
    },
    Wildcard {
        path: Vec<(String, Span)>,
    },
}

/// `text` as a list of bare names, `a, b`, when every comma-separated piece
/// is an identifier: the attribute arguments a string held (`#[profile =
/// "embedded"]`), written as the names the attribute takes.
pub(super) fn bare_names(text: &str) -> Option<String> {
    let names: Vec<&str> = text.split(',').map(str::trim).collect();
    let ident = |n: &&str| {
        n.chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
            && n.chars().all(|c| c.is_alphanumeric() || c == '_')
    };
    names.iter().all(ident).then(|| names.join(", "))
}
