//! Item printing for the canonical formatter — functions, structs, enums,
//! traits, impl blocks, effect declarations, layouts, consts, extern, and
//! type aliases.

use crate::ast::*;
use std::fmt::Write;

use super::{format_effect_verb_kind, ident_str, path_str};

impl super::Formatter {
    // ── Items ───────────────────────────────────────────────────

    pub(super) fn format_item(&mut self, item: &Item) {
        match item {
            Item::Function(f) => self.format_function(f),
            Item::StructDef(s) => self.format_struct(s),
            Item::UnionDef(u) => self.format_union(u),
            Item::EnumDef(e) => self.format_enum(e),
            Item::TraitDef(t) => self.format_trait(t),
            Item::TraitAlias(t) => self.format_trait_alias(t),
            Item::MarkerTrait(t) => self.format_marker_trait(t),
            Item::ImplBlock(i) => self.format_impl(i),
            Item::EffectResource(e) => self.format_effect_resource(e),
            Item::EffectGroup(e) => self.format_effect_group(e),
            Item::EffectVerbDecl(e) => self.format_effect_verb_decl(e),
            Item::LayoutDef(l) => self.format_layout(l),
            Item::Import(i) => {
                let vis = if i.is_pub { "pub " } else { "" };
                let prefix = path_str(&i.path);
                let rendered = if i.is_wildcard {
                    // A wildcard's `items` is filled in later by the tree pass;
                    // the formatter sees the parsed AST, so it always renders
                    // the source form. Nested grouping is NOT re-nested — the
                    // parser already flattened it into one decl per prefix, and
                    // design.md defines the two spellings as equivalent, so
                    // `fmt` normalizes to the flat form.
                    if prefix.is_empty() {
                        "*".to_string()
                    } else {
                        format!("{prefix}.*")
                    }
                } else if i.items.len() == 1 {
                    let only = &i.items[0];
                    let base = if prefix.is_empty() {
                        ident_str(&only.name)
                    } else {
                        format!("{prefix}.{}", ident_str(&only.name))
                    };
                    match &only.alias {
                        Some(a) => format!("{base} as {}", ident_str(a)),
                        None => base,
                    }
                } else {
                    let parts: Vec<String> = i
                        .items
                        .iter()
                        .map(|it| match &it.alias {
                            Some(a) => format!("{} as {}", ident_str(&it.name), ident_str(a)),
                            None => ident_str(&it.name),
                        })
                        .collect();
                    if prefix.is_empty() {
                        format!("{{{}}}", parts.join(", "))
                    } else {
                        format!("{prefix}.{{{}}}", parts.join(", "))
                    }
                };
                self.writeln(&format!("{vis}import {rendered};"));
            }
            Item::ConstDecl(c) => self.format_const(c),
            Item::ModuleBinding(b) => self.format_module_binding(b),
            Item::TestCase(t) => self.format_test_case(t),
            Item::AliasDecl(a) => {
                self.writeln(&format!(
                    "alias {} = {};",
                    path_str(&a.left),
                    path_str(&a.right)
                ));
            }
            Item::IndependentDecl(i) => {
                self.writeln(&format!(
                    "independent {}, {};",
                    path_str(&i.left),
                    path_str(&i.right)
                ));
            }
            Item::ExternFunction(e) => self.format_extern_fn(e),
            Item::ExternBlock(b) => self.format_extern_block(b),
            Item::TypeAlias(t) => self.format_type_alias(t),
            Item::DistinctType(d) => self.format_distinct_type(d),
        }
    }

    // ── Attributes ──────────────────────────────────────────────

    pub(super) fn format_attributes(&mut self, attrs: &[Attribute]) {
        for attr in attrs {
            self.format_attribute(attr, false);
        }
    }

    /// One attribute on its own line; `inner` writes the module-level
    /// `#![..]` form.
    pub(super) fn format_attribute(&mut self, attr: &Attribute, inner: bool) {
        {
            self.write_indent();
            // Linker attributes that carry trust-boundary obligations
            // re-emit with their `#[unsafe(...)]` wrap (per design.md
            // § Linker Control Attributes). Internal storage strips the
            // wrap so downstream consumers stay simple; the formatter
            // restores it for round-trip idempotence and for the visual
            // grep-for-`#[unsafe(` review pattern the spec describes.
            // Linker attributes are bare-name only — namespaced paths
            // (`#[diagnostic::*]`, `#[TOOL::*]`) never carry the wrap.
            let unsafe_wrapped = attr.path.len() == 1
                && matches!(attr.path[0].as_str(), "no_mangle" | "link_section");
            if unsafe_wrapped {
                self.write_str("#[unsafe(");
                self.write_ident(&attr.path[0]);
                if let Some(ref s) = attr.string_value {
                    self.write_str("(\"");
                    self.write_str(s);
                    self.write_str("\")");
                }
                self.write_str(")]\n");
                return;
            }

            self.write_str(if inner { "#![" } else { "#[" });
            // Multi-segment paths (`#[diagnostic::on_unimplemented]`,
            // `#[karafmt::skip]`) round-trip with `::` between segments
            // per syntax.md §8. Single-segment paths emit unchanged.
            for (i, seg) in attr.path.iter().enumerate() {
                if i > 0 {
                    self.write_str("::");
                }
                self.write_ident(seg);
            }
            if !attr.args.is_empty() {
                self.write_str("(");
                for (i, arg) in attr.args.iter().enumerate() {
                    if i > 0 {
                        self.write_str(", ");
                    }
                    match (&arg.name, &arg.value) {
                        (Some(n), Some(v)) => {
                            self.write_ident(n);
                            self.write_str(": ");
                            self.format_expr(v);
                        }
                        (Some(n), None) => self.write_ident(n),
                        (None, Some(v)) => self.format_expr(v),
                        (None, None) => {}
                    }
                }
                self.write_str(")");
            }
            // `#[no_effect(...)]` keeps its verbs in `effect_args`, not `args`
            // (they are keywords and cannot be `Expr`s). Rendering only `args`
            // emitted a bare `#[no_effect]`, which SILENTLY DROPPED the
            // guarantee — and the result did not even re-parse, since an empty
            // list is `E_NO_EFFECT_EMPTY`. Formatting must never be able to
            // weaken a safety declaration.
            //
            // Parens are conditional here, unlike `format_effects`: a
            // resource-less verb must render as `panics`, not `panics()` —
            // `try_parse_effect_verb` returns immediately for those, so the
            // trailing `()` would be left unconsumed and fail to re-parse.
            if !attr.effect_args.is_empty() {
                self.write_str("(");
                for (i, verb) in attr.effect_args.iter().enumerate() {
                    if i > 0 {
                        self.write_str(", ");
                    }
                    self.format_effect_verb(verb);
                }
                self.write_str(")");
            }
            if let Some(ref s) = attr.string_value {
                // The rejected `#[name = "s"]` spelling, written back in the
                // call form its fix produces.
                if attr.is_bare("deprecated") || attr.is_bare("unstable") {
                    self.write_str("(note: \"");
                } else {
                    self.write_str("(\"");
                }
                self.write_str(&super::escape_string(s));
                self.write_str("\")");
            }
            self.write_str("]\n");
        }
    }

    // ── Functions ───────────────────────────────────────────────

    pub(super) fn format_function(&mut self, f: &Function) {
        self.format_function_as(f, false);
    }

    /// `member`: an `impl` method or associated function, whose name may be
    /// any keyword without `r#` (design.md §3).
    pub(super) fn format_function_as(&mut self, f: &Function, member: bool) {
        self.format_attributes(&f.attributes);
        self.write_indent();
        self.write_visibility(f.visibility());
        // An FFI export (`extern "C" fn`): dropping the ABI turned it into a
        // plain function with no external symbol.
        if let Some(abi) = &f.abi {
            write!(self.output, "extern \"{abi}\" ").unwrap();
        }
        // Declaration modifiers, in the order the parser accepts them
        // (`pub comptime unsafe fn`). Dropping either one rewrites the user's
        // declaration into a different one — `karac fmt` must never do that,
        // whether or not the rule behind the modifier is enforced yet.
        if f.is_comptime {
            self.write_str("comptime ");
        }
        if f.is_unsafe {
            self.write_str("unsafe ");
        }
        self.write_str("fn ");
        if member {
            self.write_str(&f.name);
        } else {
            self.write_ident(&f.name);
        }
        self.format_generic_params(&f.generic_params);
        self.write_str("(");
        // The `)`: no later than the return type or the body.
        let close = f.return_type.as_ref().map_or(f.body.span.offset, |rt| {
            rt.span.offset.min(f.body.span.offset)
        });
        self.format_fn_params_in(
            &f.self_param,
            f.self_span,
            f.self_is_frozen,
            f.self_is_own,
            &f.params,
            Some(close),
        );
        self.write_str(")");
        if let Some(ref rt) = f.return_type {
            self.write_str(" -> ");
            self.format_return_type(rt);
        }
        self.format_effects(&f.effects);
        // Contracts come before the `where` clause, which is what the
        // parser reads.
        self.format_requires(&f.requires);
        self.format_ensures(&f.ensures);
        self.format_where_clause(&f.where_clause);
        self.write_str(" ");
        self.format_block(&f.body);
        self.output.push('\n');
    }

    pub(super) fn format_fn_params(
        &mut self,
        self_param: &Option<SelfParam>,
        self_is_own: bool,
        params: &[Param],
    ) {
        self.format_fn_params_with_receiver(self_param, false, self_is_own, params)
    }

    /// [`Self::format_fn_params_with_receiver`], laid out one parameter per
    /// line when a comment sits before the receiver or a parameter, between
    /// two of them, or after the last one, before `close` (the source offset
    /// of the `)` or later), so each comment stays beside the parameter it
    /// documents or follows (B-2026-11-07-44). A `///` before a parameter
    /// stays before it rather than moving into the body, where it documents
    /// nothing (B-2026-11-15-26).
    pub(super) fn format_fn_params_in(
        &mut self,
        self_param: &Option<SelfParam>,
        self_span: Option<crate::token::Span>,
        self_is_frozen: bool,
        self_is_own: bool,
        params: &[Param],
        close: Option<usize>,
    ) {
        let mut spans: Vec<(usize, usize)> = params
            .iter()
            .map(|p| (p.span.offset, p.span.offset + p.span.length))
            .collect();
        let receiver = self_param
            .as_ref()
            .and(self_span)
            .map(|s| (s.offset, s.offset + s.length));
        if let Some(r) = receiver {
            spans.insert(0, r);
        }
        let first = spans.first().map(|s| s.0);
        let Some(close) = close.filter(|&c| {
            self.comment_between(&spans, c) || self.has_comment_in(0, first.unwrap_or(c))
        }) else {
            self.format_fn_params_with_receiver(self_param, self_is_frozen, self_is_own, params);
            return;
        };
        let spans = if receiver.is_some() {
            &spans[1..]
        } else {
            &spans[..]
        };
        self.output.push('\n');
        self.push_indent();
        if self_param.is_some() {
            if let Some(r) = receiver {
                self.flush_comments_before(r.0);
            }
            self.write_indent();
            self.format_fn_params_with_receiver(self_param, self_is_frozen, self_is_own, &[]);
            self.output
                .push_str(if params.first().is_some_and(|p| p.is_named) {
                    ";\n"
                } else {
                    ",\n"
                });
        }
        for (i, p) in params.iter().enumerate() {
            self.flush_comments_before(spans[i].0);
            self.write_indent();
            // A lone parameter prints without its `;`; the separator after
            // it says whether the next one opens the named parameters.
            let mut lone = p.clone();
            lone.is_named = false;
            self.format_fn_params_with_receiver(&None, false, false, std::slice::from_ref(&lone));
            let next_named = params.get(i + 1).is_some_and(|n| n.is_named && !p.is_named);
            self.output.push_str(if next_named { ";\n" } else { ",\n" });
            self.flush_comments_before(spans.get(i + 1).map_or(close, |s| s.0));
        }
        self.pop_indent();
        self.write_indent();
    }

    /// `self_is_frozen` carries `frozen self` (B-2026-08-01-33 stage 2.7),
    /// which the parser lowers to `SelfParam::Ref` — so, exactly like
    /// `Param::is_frozen` below, the keyword lives beside the receiver rather
    /// than inside it and has to be written back here or `karac fmt` silently
    /// rewrites `frozen self` to `ref self`.
    pub(super) fn format_fn_params_with_receiver(
        &mut self,
        self_param: &Option<SelfParam>,
        self_is_frozen: bool,
        self_is_own: bool,
        params: &[Param],
    ) {
        let mut first = true;
        if let Some(ref sp) = self_param {
            first = false;
            match sp {
                SelfParam::Owned if self_is_own => self.write_str("own self"),
                SelfParam::Owned => self.write_str("self"),
                SelfParam::Ref if self_is_frozen => self.write_str("frozen self"),
                SelfParam::Ref => self.write_str("ref self"),
                SelfParam::MutRef => self.write_str("mut ref self"),
            }
        }
        let mut named = false;
        for p in params {
            if p.is_named && !named {
                // `;` opens the named parameters.
                named = true;
                self.write_str("; ");
            } else if !first {
                self.write_str(", ");
            }
            first = false;
            if p.is_comptime {
                self.write_str("comptime ");
            }
            self.format_pattern(&p.pattern);
            self.write_str(": ");
            if p.is_own {
                self.write_str("own ");
            }
            // `frozen` is recorded on the param, not inside its type
            // (see `Param::is_frozen`), so it has to be written back here —
            // `format_type_expr` will never see it. Without this, `karac fmt`
            // would silently drop the keyword.
            if p.is_frozen {
                // `frozen T` is stored as `Ref(T)` (the parser lowers the mode
                // to a borrow so codegen emits no refcount traffic), so print
                // the keyword and then the INNER type — otherwise the round
                // trip would read `frozen ref T`.
                self.write_str("frozen ");
                match &p.ty.kind {
                    TypeKind::Ref(inner) => self.format_type_expr(inner),
                    _ => self.format_type_expr(&p.ty),
                }
            } else {
                self.format_type_expr(&p.ty);
            }
            if let Some(ref dv) = p.default_value {
                self.write_str(" = ");
                self.format_expr(dv);
            }
        }
    }

    pub(super) fn format_effects(&mut self, effects: &Option<EffectList>) {
        let effects = match effects {
            Some(e) => e,
            None => return,
        };
        // An empty clause, `with ()`, says "no effects": written as nothing
        // after `with` it no longer parses (B-2026-12-03-4).
        if effects.items.is_empty() {
            self.write_str(" with ()");
            return;
        }
        self.write_str(" with ");
        for (i, item) in effects.items.iter().enumerate() {
            if i > 0 {
                self.write_str(" ");
            }
            match item {
                EffectItem::Verb(v) => self.format_effect_verb(v),
                EffectItem::Group(g) => self.write_ident(g),
                EffectItem::Polymorphic => self.write_str("_"),
                EffectItem::Variable(v) => self.write_ident(v),
            }
        }
    }

    /// `reads(Db)`, or a bare `suspends` / `panics` for a verb that names no
    /// resource: `suspends()` does not parse.
    pub(super) fn format_effect_verb(&mut self, v: &EffectVerb) {
        self.write_str(&format_effect_verb_kind(&v.kind));
        if v.resources.is_empty() {
            return;
        }
        self.write_str("(");
        for (j, r) in v.resources.iter().enumerate() {
            if j > 0 {
                self.write_str(", ");
            }
            self.write_path(&r.path);
            // A partition key (`writes(Db[id])`, design.md §12): dropping it
            // widened the effect to the whole resource.
            if let Some(key) = &r.param {
                self.write_str("[");
                self.format_expr(key);
                self.write_str("]");
            }
        }
        self.write_str(")");
    }

    pub(super) fn format_requires(&mut self, requires: &[Expr]) {
        for r in requires {
            self.write_str("\n");
            self.write_indent();
            self.write_str("    requires ");
            self.format_expr(r);
        }
    }

    pub(super) fn format_ensures(&mut self, ensures: &[EnsuresClause]) {
        for e in ensures {
            self.write_str("\n");
            self.write_indent();
            self.write_str("    ensures ");
            if let Some(ref p) = e.param {
                self.write_str("(");
                self.write_ident(p);
                self.write_str(") ");
            }
            self.format_expr(&e.body);
        }
    }

    pub(super) fn format_where_clause(&mut self, wc: &Option<WhereClause>) {
        let wc = match wc {
            Some(w) => w,
            None => return,
        };
        self.write_str("\n");
        self.write_indent();
        self.write_str("where ");
        for (i, c) in wc.constraints.iter().enumerate() {
            if i > 0 {
                self.write_str(", ");
            }
            match c {
                WhereConstraint::TypeBound {
                    type_name, bounds, ..
                } => {
                    self.write_ident(type_name);
                    self.write_str(": ");
                    for (j, b) in bounds.iter().enumerate() {
                        if j > 0 {
                            self.write_str(" + ");
                        }
                        self.format_trait_bound(b);
                    }
                }
                WhereConstraint::AssocTypeEq {
                    type_name,
                    assoc_name,
                    ty,
                    ..
                } => {
                    self.write_ident(type_name);
                    self.write_str(".");
                    self.write_ident(assoc_name);
                    self.write_str(" = ");
                    self.format_type_expr(ty);
                }
                WhereConstraint::ProjectionBound {
                    projection, bounds, ..
                } => {
                    self.format_type_expr(projection);
                    self.write_str(": ");
                    for (j, b) in bounds.iter().enumerate() {
                        if j > 0 {
                            self.write_str(" + ");
                        }
                        self.format_trait_bound(b);
                    }
                }
                WhereConstraint::ConstPredicate { expr, .. } => {
                    self.format_expr(expr);
                }
            }
        }
    }

    // ── Structs ─────────────────────────────────────────────────

    pub(super) fn format_struct(&mut self, s: &StructDef) {
        self.format_attributes(&s.attributes);
        self.write_indent();
        self.write_visibility(s.visibility());
        if s.is_shared {
            self.write_str("shared ");
        } else if s.is_par {
            self.write_str("sync ");
        }
        self.write_str("struct ");
        self.write_ident(&s.name);
        self.format_generic_params(&s.generic_params);
        self.format_where_clause(&s.where_clause);
        if s.fields.is_empty()
            && s.invariants.is_empty()
            && s.impl_invariants.is_empty()
            && !self.has_comment_in(s.span.offset, s.span.offset + s.span.length)
        {
            self.write_str(" {}\n");
            return;
        }
        self.write_str(" {\n");
        self.push_indent();
        for field in &s.fields {
            self.flush_comments_before(field.span.offset);
            self.format_attributes(&field.attributes);
            self.write_indent();
            if field.is_pub {
                self.write_str("pub ");
            }
            if field.is_mut {
                self.write_str("mut ");
            }
            self.write_ident(&field.name);
            self.write_str(": ");
            self.format_type_expr(&field.ty);
            self.write_str(",\n");
        }
        for inv in &s.invariants {
            self.write_indent();
            self.write_str("invariant ");
            self.format_expr(inv);
            self.write_str("\n");
        }
        for inv in &s.impl_invariants {
            self.write_indent();
            self.write_str("impl invariant ");
            self.format_expr(inv);
            self.write_str("\n");
        }
        self.flush_comments_before(s.span.offset + s.span.length);
        self.pop_indent();
        self.writeln("}");
    }

    // ── Unions ──────────────────────────────────────────────────

    pub(super) fn format_union(&mut self, u: &UnionDef) {
        self.format_attributes(&u.attributes);
        self.write_indent();
        self.write_visibility(u.visibility());
        self.write_str("union ");
        self.write_ident(&u.name);
        self.write_str(" {\n");
        self.push_indent();
        for field in &u.fields {
            self.flush_comments_before(field.span.offset);
            self.format_attributes(&field.attributes);
            self.write_indent();
            if field.is_pub {
                self.write_str("pub ");
            }
            self.write_ident(&field.name);
            self.write_str(": ");
            self.format_type_expr(&field.ty);
            self.write_str(",\n");
        }
        self.flush_comments_before(u.span.offset + u.span.length);
        self.pop_indent();
        self.writeln("}");
    }

    // ── Enums ───────────────────────────────────────────────────

    pub(super) fn format_enum(&mut self, e: &EnumDef) {
        self.format_attributes(&e.attributes);
        self.write_indent();
        self.write_visibility(e.visibility());
        if e.is_shared {
            self.write_str("shared ");
        } else if e.is_par {
            self.write_str("sync ");
        }
        self.write_str("enum ");
        self.write_ident(&e.name);
        self.format_generic_params(&e.generic_params);
        self.format_where_clause(&e.where_clause);
        self.write_str(" {\n");
        self.push_indent();
        for variant in &e.variants {
            self.flush_comments_before(variant.span.offset);
            self.format_attributes(&variant.attributes);
            self.write_indent();
            self.write_ident(&variant.name);
            match &variant.kind {
                VariantKind::Unit => {}
                VariantKind::Tuple(types) => {
                    self.write_str("(");
                    for (i, ty) in types.iter().enumerate() {
                        if i > 0 {
                            self.write_str(", ");
                        }
                        self.format_type_expr(ty);
                    }
                    self.write_str(")");
                }
                VariantKind::Struct(fields) => {
                    self.write_str(" {\n");
                    self.push_indent();
                    for field in fields {
                        self.flush_comments_before(field.span.offset);
                        self.format_attributes(&field.attributes);
                        self.write_indent();
                        self.write_ident(&field.name);
                        self.write_str(": ");
                        self.format_type_expr(&field.ty);
                        self.write_str(",\n");
                    }
                    self.flush_comments_before(variant.span.offset + variant.span.length);
                    self.pop_indent();
                    self.write_indent();
                    self.write_str("}");
                }
            }
            // Explicit discriminant: `= VALUE` after the payload, one space on
            // either side of `=` (design.md § Explicit Discriminants on Payload
            // Variants).
            if let Some(disc) = &variant.discriminant {
                self.write_str(" = ");
                self.format_expr(disc);
            }
            self.write_str(",\n");
        }
        self.flush_comments_before(e.span.offset + e.span.length);
        self.pop_indent();
        self.writeln("}");
    }

    // ── Traits ──────────────────────────────────────────────────

    pub(super) fn format_marker_trait(&mut self, t: &MarkerTraitDef) {
        self.format_attributes(&t.attributes);
        self.write_indent();
        if t.is_pub {
            self.write_str("pub ");
        } else if t.is_private {
            self.write_str("private ");
        }
        self.write_str("marker trait ");
        self.write_ident(&t.name);
        self.format_generic_params(&t.generic_params);
        if !t.supertraits.is_empty() {
            self.write_str(": ");
            for (i, bound) in t.supertraits.iter().enumerate() {
                if i > 0 {
                    self.write_str(" + ");
                }
                self.format_trait_bound(bound);
            }
        }
        self.format_where_clause(&t.where_clause);
        if t.body_brace {
            self.write_str(" { }\n");
        } else {
            self.write_str(";\n");
        }
    }

    pub(super) fn format_trait_alias(&mut self, t: &TraitAliasDef) {
        self.format_attributes(&t.attributes);
        self.write_indent();
        if t.is_pub {
            self.write_str("pub ");
        } else if t.is_private {
            self.write_str("private ");
        }
        self.write_str("trait ");
        self.write_ident(&t.name);
        self.format_generic_params(&t.generic_params);
        self.write_str(" = ");
        for (i, bound) in t.bounds.iter().enumerate() {
            if i > 0 {
                self.write_str(" + ");
            }
            self.format_trait_bound(bound);
        }
        self.format_where_clause(&t.where_clause);
        self.write_str(";\n");
    }

    pub(super) fn format_trait(&mut self, t: &TraitDef) {
        self.format_attributes(&t.attributes);
        self.write_indent();
        self.write_visibility(t.visibility());
        self.write_str("trait ");
        self.write_ident(&t.name);
        self.format_generic_params(&t.generic_params);
        if !t.supertraits.is_empty() {
            self.write_str(": ");
            for (i, bound) in t.supertraits.iter().enumerate() {
                if i > 0 {
                    self.write_str(" + ");
                }
                self.format_trait_bound(bound);
            }
        }
        self.format_effects(&t.trait_effects);
        self.format_where_clause(&t.where_clause);
        self.write_str(" {\n");
        self.push_indent();
        let members: Vec<Member> = t.items.iter().map(Member::Trait).collect();
        let end = t.span.offset + t.span.length;
        self.format_members(&members, end, false);
        self.flush_comments_before(end);
        self.pop_indent();
        self.writeln("}");
    }

    /// One `trait` body item.
    fn format_trait_item(&mut self, item: &TraitItem) {
        match item {
            TraitItem::Method(m) => self.format_trait_method(m),
            TraitItem::AssocType(a) => {
                self.write_indent();
                self.write_str("type ");
                self.write_ident(&a.name);
                self.format_generic_params(&a.generic_params);
                if !a.bounds.is_empty() {
                    self.write_str(": ");
                    for (i, b) in a.bounds.iter().enumerate() {
                        if i > 0 {
                            self.write_str(" + ");
                        }
                        self.format_trait_bound(b);
                    }
                }
                self.format_where_clause(&a.where_clause);
                self.write_str(";\n");
            }
        }
    }

    pub(super) fn format_trait_method(&mut self, m: &TraitMethod) {
        self.format_attributes(&m.attributes);
        self.write_indent();
        if m.is_unsafe {
            self.write_str("unsafe ");
        }
        self.write_str("fn ");
        self.write_str(&m.name);
        self.format_generic_params(&m.generic_params);
        self.write_str("(");
        self.format_fn_params(&m.self_param, m.self_is_own, &m.params);
        self.write_str(")");
        if let Some(ref rt) = m.return_type {
            self.write_str(" -> ");
            self.format_return_type(rt);
        }
        self.format_effects(&m.effects);
        self.format_where_clause(&m.where_clause);
        match &m.body {
            Some(body) => {
                self.write_str(" ");
                self.format_block(body);
                self.output.push('\n');
            }
            None => self.write_str(";\n"),
        }
    }

    // ── Impl Blocks ─────────────────────────────────────────────

    pub(super) fn format_impl(&mut self, imp: &ImplBlock) {
        self.format_attributes(&imp.attributes);
        self.write_indent();
        self.write_str("impl");
        self.format_generic_params(&imp.generic_params);
        if let Some(ref trait_name) = imp.trait_name {
            self.write_str(" ");
            self.write_path(&trait_name.segments);
            self.format_generic_args_opt(&trait_name.generic_args);
            self.write_str(" for");
        }
        self.write_str(" ");
        self.format_type_expr(&imp.target_type);
        self.format_where_clause(&imp.where_clause);
        self.write_str(" {\n");
        self.push_indent();

        let end = imp.span.offset + imp.span.length;
        let members: Vec<Member> = imp.items.iter().map(Member::Impl).collect();
        self.format_members(&members, end, true);
        self.flush_comments_before(end);
        self.pop_indent();
        self.writeln("}");
    }

    /// An `impl` or `trait` body in canonical order (design.md § Canonical
    /// formatting): associated types, then functions without `self`
    /// (constructors such as `new`), then methods, each group alphabetical.
    /// Each item takes its comments with it: those between the previous item
    /// (in source order) and its own end, and a comment that ends its last
    /// line. `body_end` is the end of the body (its `}`): a comment after it
    /// is not the body's. `blank_between` separates the items with a blank
    /// line.
    fn format_members(&mut self, members: &[Member], body_end: usize, blank_between: bool) {
        // The unwritten comments inside the body, split by the item whose
        // region holds them; those after the body are left as they were.
        let mut unwritten = self.comments.split_off(self.next_comment);
        let inside = unwritten.partition_point(|c| c.start < body_end);
        let after = unwritten.split_off(inside);
        let mut pending = unwritten.into_iter().peekable();
        let mut groups: Vec<Vec<super::comments::Comment>> = Vec::new();
        for m in members {
            let end = m.end();
            let mut group = Vec::new();
            while let Some(c) = pending.next_if(|c| c.start < end) {
                // A comment after the previous item's last code on its line,
                // before this item begins, ends that item's line.
                if !c.own_line && group.is_empty() && c.start < m.start() {
                    if let Some(prev) = groups.last_mut() {
                        prev.push(c);
                        continue;
                    }
                }
                group.push(c);
            }
            groups.push(group);
        }
        let mut rest: Vec<_> = pending.collect();
        // A comment ending the last item's line is that item's: inside the
        // body, the last item is the only code it can follow.
        if let (Some(last), Some(c)) = (groups.last_mut(), rest.first()) {
            if !c.own_line {
                last.push(rest.remove(0));
            }
        }
        let mut order: Vec<usize> = (0..members.len()).collect();
        order.sort_by(|&a, &b| members[a].sort_key().cmp(&members[b].sort_key()));
        for (n, &i) in order.iter().enumerate() {
            self.comments = std::mem::take(&mut groups[i]);
            self.next_comment = 0;
            if n > 0 && blank_between {
                self.output.push('\n');
            }
            self.flush_comments_before(members[i].start());
            match members[i] {
                Member::Impl(item) => self.format_impl_item(item),
                Member::Trait(item) => self.format_trait_item(item),
            }
            self.flush_trailing_comments(usize::MAX);
            self.flush_comments_before(usize::MAX);
        }
        rest.extend(after);
        self.comments = rest;
        self.next_comment = 0;
    }

    /// One `impl` body item.
    fn format_impl_item(&mut self, item: &ImplItem) {
        match item {
            ImplItem::Method(m) => self.format_function_as(m, true),
            ImplItem::AssocType(a) => {
                self.write_indent();
                self.write_str("type ");
                self.write_ident(&a.name);
                self.format_generic_params(&a.generic_params);
                self.write_str(" = ");
                self.format_type_expr(&a.ty);
                self.format_where_clause(&a.where_clause);
                self.write_str(";\n");
            }
        }
    }

    // ── Effect Declarations ─────────────────────────────────────

    pub(super) fn format_effect_resource(&mut self, e: &EffectResourceDecl) {
        self.write_indent();
        self.write_str("effect resource ");
        self.write_ident(&e.name);
        if let Some(ref k) = e.key_param {
            self.write_str("[");
            self.write_ident(&k.name);
            self.write_str(": ");
            self.format_type_expr(&k.ty);
            self.write_str("]");
        }
        for (i, bound) in e.provider_bounds.iter().enumerate() {
            // `: A + B` — every bound is rendered, joined by ` + `
            // (design.md:7216, B-2026-08-19-3). Dropping the trailing ones
            // would rewrite the declaration into a weaker contract, the same
            // class of silent meaning-change as the dropped generic arguments
            // below.
            self.write_str(if i == 0 { ": " } else { " + " });
            self.write_ident(&bound.name);
            // `: Provider[Request]` — without this the formatter silently
            // DROPPED the bound's generic arguments, rewriting a declaration
            // into a different (and, for a generic trait, ill-typed) one
            // (B-2026-08-18-41).
            self.format_generic_args_opt(&bound.args);
        }
        if let Some(ref d) = e.default {
            self.write_str(" = ");
            self.format_expr(d);
        }
        self.write_str(";\n");
    }

    pub(super) fn format_effect_group(&mut self, e: &EffectGroupDecl) {
        self.write_indent();
        if e.is_pub {
            self.write_str("pub ");
        }
        if e.is_stable {
            self.write_str("stable ");
        }
        // The parser reads `effect group <name> = a + b;`: printing `effect
        // <name> = a b;` lost the keyword and the `+`, so the output did not
        // parse.
        self.write_str("effect group ");
        self.write_ident(&e.name);
        self.write_str(" = ");
        for (i, term) in e.body.iter().enumerate() {
            if i > 0 {
                self.write_str(" + ");
            }
            match term {
                EffectGroupTerm::Verb(v) => self.format_effect_verb(v),
                EffectGroupTerm::GroupRef(g) => self.write_ident(g),
            }
        }
        self.write_str(";\n");
    }

    pub(super) fn format_effect_verb_decl(&mut self, e: &EffectVerbDecl) {
        self.write_indent();
        if e.is_pub {
            self.write_str("pub ");
        }
        if e.is_transparent {
            self.write_str("transparent ");
        }
        self.write_str("effect verb ");
        self.write_ident(&e.verb_name);
        self.write_str(";\n");
    }

    // ── Layout ──────────────────────────────────────────────────

    pub(super) fn format_layout(&mut self, l: &LayoutDef) {
        self.format_attributes(&l.attributes);
        self.write_indent();
        if l.is_pub {
            self.write_str("pub ");
        }
        self.write_str("layout ");
        self.write_ident(&l.name);
        self.write_str(": ");
        self.format_type_expr(&l.collection_type);
        self.write_str(" {\n");
        self.push_indent();
        for item in &l.items {
            match item {
                LayoutItem::Group {
                    name,
                    fields,
                    align,
                    ..
                } => {
                    self.write_indent();
                    self.write_str("group ");
                    self.write_ident(name);
                    self.write_str(" { ");
                    self.write_ident_list(fields);
                    self.write_str(" }");
                    if let Some(n) = align {
                        self.write_str(&format!(" align({})", n));
                    }
                    self.write_str("\n");
                }
                LayoutItem::Cold { fields, .. } => {
                    self.write_indent();
                    self.write_str("cold { ");
                    self.write_ident_list(fields);
                    self.write_str(" }\n");
                }
                LayoutItem::SplitByVariant(_) => {
                    self.writeln("split_by_variant");
                }
            }
        }
        self.pop_indent();
        self.writeln("}");
    }

    // ── Const ───────────────────────────────────────────────────

    pub(super) fn format_const(&mut self, c: &ConstDecl) {
        self.format_attributes(&c.attributes);
        self.write_indent();
        self.write_visibility(c.visibility());
        self.write_str("const ");
        self.write_ident(&c.name);
        self.write_str(": ");
        self.format_type_expr(&c.ty);
        self.write_str(" = ");
        self.format_expr(&c.value);
        self.write_str(";\n");
    }

    // ── Module-Level Bindings ───────────────────────────────────

    pub(super) fn format_module_binding(&mut self, b: &ModuleBinding) {
        self.format_attributes(&b.attributes);
        self.write_indent();
        self.write_visibility(b.visibility());
        self.write_str(if b.is_mut { "let mut " } else { "let " });
        self.write_ident(&b.name);
        if let Some(ref ty) = b.ty {
            self.write_str(": ");
            self.format_type_expr(ty);
        }
        self.write_str(" = ");
        self.format_expr(&b.value);
        self.write_str(";\n");
    }

    // ── Test cases ──────────────────────────────────────────────

    pub(super) fn format_test_case(&mut self, t: &TestCase) {
        self.format_attributes(&t.attributes);
        self.write_indent();
        self.write_str("test \"");
        self.write_str(&super::escape_string(&t.name));
        self.write_str("\" ");
        self.format_block(&t.body);
        self.output.push('\n');
    }

    // ── Extern ──────────────────────────────────────────────────

    pub(super) fn format_extern_fn(&mut self, e: &ExternFunction) {
        self.format_attributes(&e.attributes);
        self.write_indent();
        self.write_visibility(e.visibility());
        // A top-level foreign function is a `host fn` (the wasm host
        // import); a bare `extern "C" fn` is refused at module scope, so
        // C imports only reach the printer inside their block.
        if e.abi == "host" {
            self.write_str("host fn ");
        } else {
            write!(self.output, "extern \"{}\" fn ", e.abi).unwrap();
        }
        self.write_ident(&e.name);
        self.write_str("(");
        for (i, p) in e.params.iter().enumerate() {
            if i > 0 {
                self.write_str(", ");
            }
            self.format_pattern(&p.pattern);
            self.write_str(": ");
            self.format_type_expr(&p.ty);
        }
        self.write_str(")");
        if let Some(ref rt) = e.return_type {
            self.write_str(" -> ");
            self.format_return_type(rt);
        }
        self.format_effects(&e.effects);
        self.write_str(";\n");
    }

    pub(super) fn format_extern_block(&mut self, b: &ExternBlock) {
        // Block-level attributes are stored on the block (not pre-merged
        // into per-item attributes) so the formatter renders them at the
        // block-header position, preserving round-trip idempotence:
        // `#[used] unsafe extern "C" { fn a; }` formats back to itself.
        self.format_attributes(&b.attributes);
        self.write_indent();
        writeln!(self.output, "unsafe extern \"{}\" {{", b.abi).unwrap();
        self.indent += 1;
        for item in &b.items {
            match item {
                ExternItem::Function(f) => self.format_extern_block_item_fn(f),
                ExternItem::OpaqueType(o) => self.format_extern_block_item_opaque_type(o),
            }
        }
        self.indent -= 1;
        self.write_indent();
        self.write_str("}\n");
    }

    pub(super) fn format_extern_block_item_fn(&mut self, e: &ExternFunction) {
        self.format_attributes(&e.attributes);
        self.write_indent();
        self.write_visibility(e.visibility());
        if e.is_pure {
            self.write_str("pure ");
        }
        self.write_str("fn ");
        self.write_ident(&e.name);
        self.write_str("(");
        for (i, p) in e.params.iter().enumerate() {
            if i > 0 {
                self.write_str(", ");
            }
            self.format_pattern(&p.pattern);
            self.write_str(": ");
            self.format_type_expr(&p.ty);
        }
        self.write_str(")");
        if let Some(ref rt) = e.return_type {
            self.write_str(" -> ");
            self.format_return_type(rt);
        }
        self.format_effects(&e.effects);
        self.write_str(";\n");
    }

    pub(super) fn format_extern_block_item_opaque_type(&mut self, o: &OpaqueTypeDecl) {
        self.format_attributes(&o.attributes);
        self.write_indent();
        self.write_visibility(o.visibility());
        self.write_str("type ");
        self.write_ident(o.foreign_name.as_ref().unwrap_or(&o.name));
        self.write_str(";\n");
    }

    // ── Type Alias / Distinct ───────────────────────────────────

    pub(super) fn format_type_alias(&mut self, t: &TypeAliasDef) {
        self.format_attributes(&t.attributes);
        self.write_indent();
        self.write_visibility(t.visibility());
        self.write_str("type ");
        self.write_ident(&t.name);
        self.format_generic_params(&t.generic_params);
        self.write_str(" = ");
        self.format_type_expr(&t.ty);
        self.format_refinement(&t.refinement);
        self.write_str(";\n");
    }

    pub(super) fn format_distinct_type(&mut self, d: &DistinctTypeDef) {
        self.format_attributes(&d.attributes);
        self.write_indent();
        self.write_visibility(d.visibility());
        self.write_str("distinct type ");
        self.write_ident(&d.name);
        self.format_generic_params(&d.generic_params);
        self.write_str(" = ");
        self.format_type_expr(&d.base_type);
        self.format_refinement(&d.refinement);
        self.write_str(";\n");
    }

    /// The `where <predicate>` of a refinement type (design.md § Refinement
    /// Types).
    fn format_refinement(&mut self, refinement: &Option<Expr>) {
        if let Some(pred) = refinement {
            self.write_str(" where ");
            self.format_expr(pred);
        }
    }
}

/// An item of an `impl` or `trait` body, for [`super::Formatter::format_members`].
#[derive(Clone, Copy)]
enum Member<'a> {
    Impl(&'a ImplItem),
    Trait(&'a TraitItem),
}

impl Member<'_> {
    fn span(&self) -> crate::token::Span {
        match self {
            Member::Impl(ImplItem::Method(m)) => m.span,
            Member::Impl(ImplItem::AssocType(a)) => a.span,
            Member::Trait(TraitItem::Method(m)) => m.span,
            Member::Trait(TraitItem::AssocType(a)) => a.span,
        }
    }

    fn start(&self) -> usize {
        self.span().offset
    }

    fn end(&self) -> usize {
        let s = self.span();
        s.offset + s.length
    }

    /// Associated types, then functions without `self`, then methods; by
    /// name within each group.
    fn sort_key(&self) -> (u8, &str) {
        match self {
            Member::Impl(ImplItem::AssocType(a)) => (0, &a.name),
            Member::Trait(TraitItem::AssocType(a)) => (0, &a.name),
            Member::Impl(ImplItem::Method(m)) => (1 + m.self_param.is_some() as u8, &m.name),
            Member::Trait(TraitItem::Method(m)) => (1 + m.self_param.is_some() as u8, &m.name),
        }
    }
}
