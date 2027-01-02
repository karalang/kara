//! Pass-2 item checking: walk the program with the populated TypeEnv
//! and check function bodies, trait declarations, impl blocks, const
//! declarations, plus the visibility audit on public signatures.
//!
//! Houses `check_items` (the driver), `check_trait_def`, the
//! visibility-audit triad (`collect_type_visibility`,
//! `check_type_expr_visibility`, `check_signature_visibility`),
//! `check_function`, `check_impl_block`, `check_const_decl`, and the
//! statement/block-level inference primitives (`check_block_against`,
//! `infer_block`, `check_stmt`, `check_unsolved_type_param`).

use crate::ast::*;
use crate::resolver::SpanKey;
use crate::token::{IntSuffix, Span};
use std::collections::{HashMap, HashSet};

use super::const_eval::{
    apply_binary, apply_unary, const_value_type, infer_operand_target_ty, integer_to_const_value,
};
use super::inference::{
    find_unbound_const_param, find_unbound_type_param, map_existential, resolve_type_var_top,
    substitute_type_params,
};
use super::types::{
    substitute_existential_assoc_bindings, type_display, type_is_fully_concrete, IntSize,
    ScrutineeMode, SubstValue, Type, UIntSize, VariantTypeInfo,
};
use super::{ConstEvalError, CoreLent, FixIt, LocalTypeScope, TypeErrorKind};

/// The library types whose value is a place to write (B-2026-10-22-8). A
/// module `let` of one is mutable global state, which `const` cannot keep:
/// a constant builds a fresh value at every use.
const MODULE_CELL_TYPES: [&str; 10] = [
    "Atomic",
    "Mutex",
    "RwLock",
    "LazyLock",
    "OnceLock",
    "OnceCell",
    "VolatileCell",
    "Channel",
    "Sender",
    "Receiver",
];

/// The types library/README.md § The prelude lists (its Types, Error types
/// and Other types lines): in scope in every module without an import. The
/// primitive types are keywords.
const DOCUMENTED_PRELUDE_TYPES: &[&str] = &[
    "Option",
    "Result",
    "Ordering",
    "String",
    "Str",
    "Array",
    "Vec",
    "Slice",
    "Map",
    "Set",
    "SortedMap",
    "SortedSet",
    "VecDeque",
    "PriorityQueue",
    "Entry",
    "Never",
    "ExitCode",
    "CStr",
    "CString",
    // § The prelude's error types, and the other type the core methods take.
    "AnyError",
    "IoError",
    "VarError",
    "AllocError",
    "ParseError",
    "Utf8Error",
    "DiscriminantError",
    "NulError",
    "NormalizationForm",
];

impl<'a> super::TypeChecker<'a> {
    /// `prelude_shadow` (B-2026-08-27-15) — warn when a user declaration takes
    /// a prelude type's name.
    ///
    /// design.md § Module System states this as shipped behaviour: prelude
    /// names are NOT reserved — "Users can shadow prelude names in their own
    /// code (the language does not reserve them), though A LINT WARNING FLAGS
    /// THE MOST-LIKELY-UNINTENDED CASES" — and § Raw Pointer Construction
    /// leans on the lint's existence to justify making `ptr` a shadowable
    /// prelude module name ("the lint flagged at § Module System — Prelude
    /// catches accidental shadowing of prelude items"). It was referred to in
    /// three places and never built.
    ///
    /// A WARNING, not an error, because the declaration is legal and stays so.
    /// What it buys is a signal AT THE DECLARATION for a class of surprise
    /// that has otherwise only ever been found by tripping over it: a built-in
    /// path keyed on the name silently claiming the user's type —
    /// B-2026-08-02-13 (an HTTP `Response` freed a `String` twice),
    /// B-2026-08-15-12 (a shadowed enum), B-2026-08-27-11 (the total-order
    /// float wrappers). Each is fixed at its own site; this is the general
    /// notice that the class exists.
    ///
    /// Skips `stdlib_origin` declarations and stdlib self-compiles, or every
    /// spliced prelude source would flag itself.
    ///
    /// The declaration's own `lint_overrides` are pushed as the innermost
    /// cascade frame for the emit and popped immediately — the shape
    /// `warn_module_mut_binding` uses, and what makes `#[allow(prelude_shadow)]`
    /// suppress PER DECLARATION rather than module-wide. Without the push the
    /// attribute parses and is simply ignored, which is worse than no lint: the
    /// author writes the documented suppression and still gets the warning.
    fn warn_prelude_shadow(
        &mut self,
        name: &str,
        stdlib_origin: bool,
        span: crate::token::Span,
        lint_overrides: &[crate::lints::LintLevelOverride],
    ) {
        // A program's own `Option` reaches here renamed apart (`Optio_`, see
        // `rename_compiler_name_shadows`), so it is judged, and named, by the
        // name it was written with (B-2026-11-25-38).
        let name = self
            .program
            .renamed_types
            .iter()
            .find(|(new, _)| new == name)
            .map_or(name, |(_, old)| old.as_str());
        // The prelude is the list library/README.md § The prelude gives, not
        // every name the compiler keeps in scope: a program's own `Server`,
        // `Response`, `Channel` or `F64` shadows no prelude type (domain
        // names "are never in the prelude"), and io.md documents a program
        // declaring its own `Response`.
        if stdlib_origin || self.compiling_stdlib || !DOCUMENTED_PRELUDE_TYPES.contains(&name) {
            return;
        }
        self.lint_override_stack.push(lint_overrides.to_vec());
        self.type_lint_warning_with_help(
            format!(
                "declaration of '{name}' shadows the prelude type of the same name; \
                 built-in paths keyed on '{name}' no longer apply to this type \
                 (the declaration is legal — prelude names are not reserved)"
            ),
            span,
            TypeErrorKind::PreludeShadow,
            "prelude_shadow",
            format!(
                "rename the declaration (and its uses) to a name the prelude does not \
                 have, or write `#[allow(prelude_shadow)]` above it to keep '{name}'"
            ),
        );
        self.lint_override_stack.pop();
    }

    /// `later_track` (B-2026-11-01-41): `#[gpu]` and `comptime` beyond
    /// `#[derive]` are later tracks (core-semantics.md §13). They compile as
    /// ordinary code today, so the author is told what the feature does now
    /// instead of nothing. A derive backer (`comptime fn derive_x`) and the
    /// `comptime fn`s it calls are the core's `#[derive]` and stay silent.
    /// `acronym_case` (design.md §3 CN-4, B-2026-11-16-260): each Type name
    /// the parser saw declared with an acronym in capitals, under the lint
    /// levels of the item it is declared in, with the rename at every use
    /// in the file as the fix.
    fn warn_acronym_names(&mut self) {
        if self.compiling_stdlib {
            return;
        }
        let names = self.program.acronym_type_names.clone();
        for a in names {
            let within =
                |s: &Span| s.offset <= a.span.offset && a.span.offset < s.offset + s.length;
            let overrides = self
                .program
                .items
                .iter()
                .find_map(|item| match item {
                    Item::Function(f) if within(&f.span) => Some(f.lint_overrides.clone()),
                    Item::StructDef(d) if within(&d.span) => Some(d.lint_overrides.clone()),
                    Item::UnionDef(d) if within(&d.span) => Some(d.lint_overrides.clone()),
                    Item::EnumDef(d) if within(&d.span) => Some(d.lint_overrides.clone()),
                    Item::TraitDef(d) if within(&d.span) => Some(d.lint_overrides.clone()),
                    Item::TraitAlias(d) if within(&d.span) => Some(d.lint_overrides.clone()),
                    Item::MarkerTrait(d) if within(&d.span) => Some(d.lint_overrides.clone()),
                    Item::ImplBlock(d) if within(&d.span) => Some(d.lint_overrides.clone()),
                    Item::TypeAlias(d) if within(&d.span) => Some(d.lint_overrides.clone()),
                    Item::DistinctType(d) if within(&d.span) => Some(d.lint_overrides.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            self.lint_override_stack.push(overrides);
            // The rename rides only a warning that is reported: an allowed
            // one must not be applied by `karac fix` either.
            if self.effective_lint_level("acronym_case") != crate::lints::LintLevel::Allow {
                if let Some(edits) = &a.rename {
                    self.error_fix_diffs
                        .insert(SpanKey::from_span(&a.span), edits.clone());
                }
            }
            self.type_lint_warning(
                format!(
                    "`{}` writes an acronym in capitals: a Type name treats an acronym as a \
                     word (design.md §3 CN-4), so write `{}`",
                    a.name, a.words
                ),
                a.span,
                TypeErrorKind::AcronymCase,
                "acronym_case",
            );
            self.lint_override_stack.pop();
        }
    }

    /// `reexport_narrower_than_pub` (W0328, design.md § Re-exports,
    /// B-2026-12-04-2): a `pub import` of an item that is not `pub` is kept
    /// as a package-internal alias, and the `pub` it promises dependents is
    /// warned about, naming the item and its visibility. Only the root
    /// package's own files are judged; a dependency's warnings are its own.
    fn warn_narrow_reexports(&mut self) {
        let (Some(tree), Some(here)) = (self.tree, self.current_module) else {
            return;
        };
        if self.compiling_stdlib || tree.module(here).package.is_some() {
            return;
        }
        let mut found = Vec::new();
        for item in &self.program.items {
            let Item::Import(imp) = item else { continue };
            if !imp.is_pub || imp.is_wildcard {
                continue;
            }
            for ii in &imp.items {
                let Some(vis) = crate::module::canonical_item_visibility(tree, &imp.path, &ii.name)
                else {
                    continue; // a submodule, or nothing the resolver did not report
                };
                if vis == crate::ast::Visibility::Pub {
                    continue;
                }
                let (def_path, def_name) =
                    crate::module::canonical_origin(tree, &imp.path, &ii.name)
                        .unwrap_or_else(|| (imp.path.clone(), ii.name.clone()));
                let vis_word = match vis {
                    crate::ast::Visibility::Private => "`private`",
                    _ => "default (package-internal)",
                };
                let bound = ii.alias.clone().unwrap_or_else(|| ii.name.clone());
                found.push((ii.span, bound, def_path.join("."), def_name, vis_word));
            }
        }
        for (span, bound, def_module, def_name, vis_word) in found {
            let def = if def_module.is_empty() {
                format!("`{def_name}`")
            } else {
                format!("`{def_module}.{def_name}`")
            };
            self.type_lint_warning_with_help(
                format!(
                    "`pub import` re-exports {def}, whose visibility is {vis_word}: a re-export \
                     never widens visibility, so `{bound}` is a package-internal alias and \
                     dependents cannot import it"
                ),
                span,
                TypeErrorKind::StyleLint,
                "reexport_narrower_than_pub",
                format!(
                    "make `{def_name}` `pub` to export it (a public item declares its effects), \
                     or drop the `pub` from the import to keep a package-internal alias"
                ),
            );
        }
    }

    /// A declaration of a feature docs/deferred.md holds, refused under
    /// the feature's own code (B-2026-11-16-298): the parser reads it, and
    /// before this it was accepted and did what the deferred design does not
    /// yet promise (`effect group`, B-2026-11-16-256; a type alias `impl
    /// Trait`, whose witnesses nothing checks agree), or was reported only
    /// where it was used (a trait alias).
    fn refuse_deferred_item(&mut self, item: &Item) {
        if self.compiling_stdlib {
            return;
        }
        let (message, span, kind) = match item {
            Item::EffectGroup(g) => (
                format!(
                    "`effect group {}` is not available: effect groups are deferred \
                     (deferred.md § Effect Groups and Composition) and not in 0.8; write \
                     the effects out in each `with` clause",
                    g.name
                ),
                g.span,
                TypeErrorKind::DeferredEffectGroup,
            ),
            Item::TraitAlias(t) => {
                self.refused_deferred.insert(t.name.clone());
                let bound_list = self
                    .trait_alias_bound_list(&t.name)
                    .unwrap_or_else(|| "<bounds>".to_string());
                (
                    format!(
                        "trait alias `{}` is not available: trait aliases are deferred \
                         (deferred.md § Trait Aliases) and not in 0.8; write the bound \
                         list where the alias would be used: `{bound_list}`",
                        t.name
                    ),
                    t.span,
                    TypeErrorKind::DeferredTraitAlias,
                )
            }
            Item::TypeAlias(t) if matches!(t.ty.kind, TypeKind::ImplTrait { .. }) => {
                self.refused_deferred.insert(t.name.clone());
                (
                    format!(
                        "type alias `impl Trait` `{}` is not available: TAIT is deferred \
                         (deferred.md § Type Alias `impl Trait`) and not in 0.8, since \
                         nothing yet checks that every function returning it returns one \
                         type; return `impl Trait` from each function, or name the type",
                        t.name
                    ),
                    t.span,
                    TypeErrorKind::DeferredTait,
                )
            }
            // B-2026-11-16-257: MIR never read a layout block, so a program
            // that has one runs exactly as it does without it.
            Item::LayoutDef(l) => {
                let message = format!(
                    "`layout {}` is not available: layout blocks are deferred \
                     (deferred.md § Layout) and not in 0.8; remove the block, which \
                     does not change what the program does",
                    l.name
                );
                // The fix deletes the block, the edit the message names. Its
                // span starts at `layout`, so a block with a `pub`, an
                // attribute or a doc comment in front keeps the message alone.
                if !l.is_pub && l.attributes.is_empty() && l.doc_comment.is_none() {
                    self.type_error_with_fix_it(
                        message,
                        l.span,
                        TypeErrorKind::DeferredLayoutBlock,
                        FixIt {
                            span: l.span,
                            replacement: String::new(),
                        },
                    );
                    return;
                }
                (message, l.span, TypeErrorKind::DeferredLayoutBlock)
            }
            _ => return,
        };
        self.type_error(message, span, kind);
    }

    /// `#[target(gpu)]` / `#[target(wasm_browser)]`: a later track's target
    /// is accepted, so a program written for it still builds, but it is not
    /// in v1, so an item gated only on it does not exist in a v1 build and no
    /// check pass runs for it (review-thread ruling 2026-11-21,
    /// B-2026-11-22-35).
    fn warn_later_track_targets(&mut self) {
        if self.compiling_stdlib {
            return;
        }
        let library = self.program.library_start.unwrap_or(usize::MAX);
        let gates: Vec<(Span, String)> = self
            .program
            .later_track_target_gates
            .iter()
            .filter(|(span, _)| span.offset < library)
            .cloned()
            .collect();
        for (span, name) in gates {
            let track = crate::target::later_track(&name).unwrap_or("a later track");
            self.type_lint_warning(
                format!(
                    "`#[target({name})]` names a target that is not in v1 ({track}; design.md \
                     § 16): an item gated only on it does not exist in a v1 build, and \
                     `karac check` does not check it"
                ),
                span,
                TypeErrorKind::LaterTrack,
                "later_track",
            );
        }
    }

    fn warn_later_track(&mut self, f: &Function, derive_backers: &HashSet<String>) {
        if f.stdlib_origin || self.compiling_stdlib {
            return;
        }
        let mut found: Vec<(Span, String)> = Vec::new();
        if let Some(a) = f.attributes.iter().find(|a| a.is_bare("gpu")) {
            found.push((
                a.span,
                format!(
                    "`#[gpu]` is a later-track feature (core-semantics.md §13): GPU compute \
                     is not in 0.8, so `{}` runs on the CPU",
                    f.name
                ),
            ));
        }
        if !derive_backers.contains(&f.name) {
            if f.is_comptime {
                found.push((
                    f.span,
                    format!(
                        "`comptime fn` beyond `#[derive]` is a later-track feature \
                         (core-semantics.md §13): `{}` may be evaluated at run time",
                        f.name
                    ),
                ));
            }
            if let Some(p) = f.params.iter().find(|p| p.is_comptime) {
                found.push((
                    p.span,
                    "a `comptime` parameter beyond `#[derive]` is a later-track feature \
                     (core-semantics.md §13): it may be evaluated at run time"
                        .to_string(),
                ));
            }
            let mut blocks = Vec::new();
            crate::span_visitor::for_each_expr_in_block(&f.body, &mut |e| {
                if matches!(e.kind, ExprKind::Comptime(_)) {
                    blocks.push(e.span);
                }
            });
            if let Some(span) = blocks.first() {
                found.push((
                    *span,
                    "a `comptime` block beyond `#[derive]` is a later-track feature \
                     (core-semantics.md §13): it may be evaluated at run time"
                        .to_string(),
                ));
            }
        }
        if found.is_empty() {
            return;
        }
        self.lint_override_stack.push(f.lint_overrides.to_vec());
        for (span, message) in found {
            self.type_lint_warning(message, span, TypeErrorKind::LaterTrack, "later_track");
        }
        self.lint_override_stack.pop();
    }

    /// `return_clause_on_fn` (design.md § `dyn Trait`, B-2026-10-30-9): a
    /// bare `dyn` or function return type with no clause of its own,
    /// followed by the function's own clause. The clause is the function's,
    /// as after any return type, which leaves the returned value with every
    /// effect; the author more likely meant it for the value. Written in
    /// parentheses, `-> (dyn T) with X`, the function reading is on purpose
    /// and nothing is said. Pushes the declaration's lint overrides as
    /// `warn_prelude_shadow` does.
    pub(super) fn warn_return_clause_on_fn(
        &mut self,
        return_type: Option<&TypeExpr>,
        effects: Option<&EffectList>,
        stdlib_origin: bool,
        lint_overrides: &[crate::lints::LintLevelOverride],
    ) {
        let (Some(rt), Some(clause)) = (return_type, effects) else {
            return;
        };
        if stdlib_origin
            || self.compiling_stdlib
            || self
                .program
                .paren_return_types
                .contains(&SpanKey::from_span(&rt.span))
        {
            return;
        }
        fn bare_tail(t: &TypeExpr) -> Option<&'static str> {
            match &t.kind {
                TypeKind::Dyn { effects: None, .. } => Some("dyn"),
                TypeKind::FnType {
                    effect_spec: None,
                    return_type,
                    ..
                } => return_type
                    .as_deref()
                    .and_then(bare_tail)
                    .or(Some("function")),
                _ => None,
            }
        }
        let Some(what) = bare_tail(rt) else {
            return;
        };
        let ty = crate::formatter::render_type_expr(rt);
        let with = format!("with {}", crate::formatter::render_effect_list(clause));
        self.lint_override_stack.push(lint_overrides.to_vec());
        self.type_lint_warning(
            format!(
                "`-> {ty} {with}` gives the clause to the function, not to the returned {what} \
                 value, which keeps every effect; write `-> ({ty} {with})` to give it to the \
                 value, or `-> ({ty}) {with}` to keep it the function's"
            ),
            rt.span,
            TypeErrorKind::ReturnClauseOnFn,
            "return_clause_on_fn",
        );
        self.lint_override_stack.pop();
    }

    /// Registers every impl block's non-generic associated type bindings
    /// (`type Item = I.Item;`) before any body is checked.
    ///
    /// `check_impl_block` records the full entry, but in item order, so a
    /// body checked before the impl (a `main` above it, or any program the
    /// MIR pipeline's library sources are appended to) found no
    /// `(Take, Item)` entry and could not see through `Take[Counter]` in a
    /// `for` loop. The full entry overwrites this one when the impl is
    /// checked; diagnostics from this early lowering are discarded, since
    /// that later lowering reports them.
    fn preregister_impl_assoc_types(&mut self) {
        let (errors, warnings) = (self.errors.len(), self.warnings.len());
        let items: &[Item] = &self.program.items;
        // `Iterable` impls last: each fills only a slot no other trait's
        // impl binds (see `check_impl_block_inner`; B-2026-10-27-28).
        let impls = items
            .iter()
            .filter_map(|i| match i {
                Item::ImplBlock(imp) => Some(imp),
                _ => None,
            })
            .filter(|imp| !Self::impl_trait_is_iterable(imp))
            .chain(
                items
                    .iter()
                    .filter_map(|i| match i {
                        Item::ImplBlock(imp) => Some(imp),
                        _ => None,
                    })
                    .filter(|imp| Self::impl_trait_is_iterable(imp)),
            );
        for imp in impls {
            let TypeKind::Path(p) = &imp.target_type.kind else {
                continue;
            };
            let type_name = p.segments.last().cloned().unwrap_or_default();
            if self.env.opaque_foreign_types.contains(&type_name) {
                continue;
            }
            let gp = Self::generic_param_names(&imp.generic_params);
            // A blanket impl's target is its own parameter, not a type: its
            // bindings are the bound's (`type Item = I.Item`), which the
            // receiver's own impl already gives.
            if gp.contains(&type_name) {
                continue;
            }
            for impl_item in &imp.items {
                let ImplItem::AssocType(binding) = impl_item else {
                    continue;
                };
                if binding.generic_params.is_some() {
                    continue;
                }
                let ty = self.lower_type_expr(&binding.ty, &gp);
                self.env
                    .impl_assoc_types
                    .entry((type_name.clone(), binding.name.clone()))
                    .or_insert(crate::typechecker::env::ImplAssocTypeEntry {
                        ty,
                        gat_params: Vec::new(),
                        param_bound_traits: Vec::new(),
                        where_clause: None,
                    });
            }
        }
        self.errors.truncate(errors);
        self.warnings.truncate(warnings);
    }

    fn impl_trait_is_iterable(imp: &ImplBlock) -> bool {
        imp.trait_name
            .as_ref()
            .and_then(|t| t.segments.last())
            .is_some_and(|t| t == "Iterable")
    }

    pub(super) fn check_items(&mut self) {
        self.preregister_impl_assoc_types();
        let items: &[Item] = &self.program.items;
        for item in items {
            self.refuse_deferred_item(item);
        }
        self.warn_later_track_targets();
        self.warn_acronym_names();
        self.warn_narrow_reexports();
        // A `#[deprecated]` trait in a type's own bound warns, inside the
        // declaration's lint frame (B-2026-11-18-41).
        for item in items {
            let (gp, wc, lints) = match item {
                Item::StructDef(s) => (&s.generic_params, &s.where_clause, &s.lint_overrides),
                Item::EnumDef(e) => (&e.generic_params, &e.where_clause, &e.lint_overrides),
                Item::TraitDef(t) => (&t.generic_params, &t.where_clause, &t.lint_overrides),
                _ => continue,
            };
            if gp.is_none() && wc.is_none() {
                continue;
            }
            self.lint_override_stack.push(lints.to_vec());
            self.check_deprecated_trait_uses(gp.as_ref(), wc.as_ref(), None);
            self.lint_override_stack.pop();
        }
        let derive_backers = derive_backers(items);
        for item in items {
            match item {
                Item::Function(f) => {
                    // `#[compiler_builtin]` declarations carry a placeholder
                    // body that is replaced by Rust dispatch at runtime
                    // (CR-202 slice 2). The signature is the contract callers
                    // are checked against; the body itself is irrelevant, so
                    // skip body-checking entirely. This lets stdlib source
                    // pair an attribute with whatever body keeps the parser
                    // happy without that body being held to type-correctness.
                    //
                    // Gate on THIS function's own `#[compiler_builtin]`
                    // attribute, NOT `env.compiler_builtins.contains(name)`:
                    // the latter is a name-keyed set populated across ALL
                    // programs (user + stdlib), so a USER function whose name
                    // collides with a stdlib builtin (`fn swap[A,B](..)` vs the
                    // baked `mem::swap` builtin) was silently skipped — its body
                    // never type-checked, its `expr_types` never recorded. That
                    // starved codegen's per-literal instantiation record and a
                    // generic user `swap` returning a permuted struct
                    // miscompiled (B-2026-07-23-5); more broadly, any body error
                    // in such a shadowing function went unreported. The
                    // per-function attribute is the precise signal.
                    if f.attributes.iter().any(|a| a.is_bare("compiler_builtin")) {
                        continue;
                    }
                    self.check_function(f, None, &[]);
                    self.check_wasm_export_boundary(f);
                    self.warn_later_track(f, &derive_backers);
                }
                Item::ImplBlock(imp) => self.check_impl_block(imp),
                Item::EffectResource(r) => self.check_effect_resource_bounds(r),
                Item::TraitDef(t) => self.check_trait_def(t),
                Item::MarkerTrait(t) => self.validate_supertraits(&t.name, &t.supertraits),
                Item::ConstDecl(c) => self.check_const_decl(c),
                Item::ModuleBinding(b) => self.check_module_binding(b),
                Item::StructDef(s) => {
                    let gp = Self::generic_param_names(&s.generic_params);
                    self.warn_prelude_shadow(&s.name, s.stdlib_origin, s.span, &s.lint_overrides);
                    self.validate_all_bounds(&s.generic_params, &s.where_clause, &gp);
                    // Variance declarations (design.md § Variance):
                    // user-side `+`/`-` rejection, stdlib-side
                    // explicit-marker lint + structural verifier.
                    self.check_struct_variance(s);
                    self.check_struct_invariants(s, &gp);
                    if !s.stdlib_origin {
                        self.check_repr_arguments("struct", &s.attributes, &s.span);
                    }
                    self.check_repr_transparent_struct(s, &gp);
                    if !s.stdlib_origin {
                        self.check_weak_field_targets(&s.fields, &gp);
                    }
                    if s.is_par {
                        self.check_par_field_constraints("struct", &s.name, &s.fields);
                        let fields: Vec<_> =
                            s.fields.iter().map(|f| (f.name.clone(), &f.ty)).collect();
                        self.check_sync_fields_cross_task("struct", &s.name, s.span, &fields, &gp);
                    } else if !s.is_shared {
                        self.warn_mut_field_of_plain_type(
                            "struct",
                            &s.name,
                            s.stdlib_origin,
                            &s.fields,
                            &s.lint_overrides,
                        );
                    }
                }
                Item::EnumDef(e) => {
                    let gp = Self::generic_param_names(&e.generic_params);
                    self.warn_prelude_shadow(&e.name, e.stdlib_origin, e.span, &e.lint_overrides);
                    self.validate_all_bounds(&e.generic_params, &e.where_clause, &gp);
                    self.check_enum_variance(e);
                    if !e.stdlib_origin {
                        self.check_repr_arguments("enum", &e.attributes, &e.span);
                    }
                    self.check_repr_transparent_enum(e);
                    self.check_enum_discriminants(e);
                    self.record_enum_discriminant_surface(e);
                    if !e.stdlib_origin {
                        for v in &e.variants {
                            if let VariantKind::Struct(fields) = &v.kind {
                                self.check_weak_field_targets(fields, &gp);
                            }
                        }
                    }
                    if !e.is_par && !e.is_shared {
                        for v in &e.variants {
                            if let VariantKind::Struct(fields) = &v.kind {
                                self.warn_mut_field_of_plain_type(
                                    "enum",
                                    &e.name,
                                    e.stdlib_origin,
                                    fields,
                                    &e.lint_overrides,
                                );
                            }
                        }
                    }
                    if e.is_par {
                        let gp = Self::generic_param_names(&e.generic_params);
                        for v in &e.variants {
                            let payload: Vec<_> = match &v.kind {
                                VariantKind::Struct(fields) => {
                                    self.check_par_field_constraints("enum", &e.name, fields);
                                    fields
                                        .iter()
                                        .map(|f| (format!("{}.{}", v.name, f.name), &f.ty))
                                        .collect()
                                }
                                VariantKind::Tuple(ts) => ts
                                    .iter()
                                    .enumerate()
                                    .map(|(i, t)| (format!("{}.{i}", v.name), t))
                                    .collect(),
                                VariantKind::Unit => Vec::new(),
                            };
                            self.check_sync_fields_cross_task(
                                "enum", &e.name, e.span, &payload, &gp,
                            );
                        }
                    }
                }
                Item::UnionDef(u) => self.check_repr_transparent_union(u),
                Item::DistinctType(d) => {
                    self.check_repr_transparent_distinct(d);
                    if let (Some(pred), true) = (
                        &d.refinement,
                        d.generic_params
                            .as_ref()
                            .is_none_or(|g| g.params.is_empty()),
                    ) {
                        let base = self.env.distinct_bases.get(&d.name).cloned();
                        self.type_refinement_predicate(pred, base);
                    }
                }
                // Variance markers are legal only on stdlib struct/enum
                // declarations (design.md § Variance) — never on type
                // aliases. The alias's other checks (bound enforcement,
                // phase-8 "type alias bounds" entry) live elsewhere.
                Item::TypeAlias(t) => {
                    self.reject_user_variance_markers(&t.generic_params, false);
                    self.lint_override_stack.push(t.lint_overrides.to_vec());
                    self.check_redundant_alias_bounds(t);
                    self.lint_override_stack.pop();
                    if let Some(pred) = &t.refinement {
                        let base = match self.env.type_aliases.get(&t.name) {
                            Some(Type::Refinement { base, .. }) => Some((**base).clone()),
                            _ => None,
                        };
                        // A generic refinement's predicate is typed in its
                        // own parameters, which each construction instantiates
                        // (B-2026-10-31-14).
                        let gp = Self::generic_param_names(&t.generic_params);
                        let saved_frame = self.current_generic_frame;
                        if !gp.is_empty() {
                            self.current_generic_frame = self.node_generic_frames.len() as u32;
                            self.node_generic_frames.push(gp);
                        }
                        self.type_refinement_predicate(pred, base);
                        self.current_generic_frame = saved_frame;
                    }
                }
                // `host fn` boundary-type restrictions (phase-10,
                // design.md § Host Functions > Parameter and return
                // types). Extern-block fns are exempt — `extern "C"`
                // is the raw C-ABI door and keeps its own rules.
                Item::ExternFunction(e) if e.abi == "host" => {
                    self.check_host_fn_boundary(e);
                }
                _ => {}
            }
        }
    }

    /// Enforce the binding-surface restriction on a discovered WASM
    /// export (phase-10 "WASM entry-point discovery", design.md § Entry
    /// point discovery): a `pub fn` positively tagged
    /// `#[target(wasm_browser)]` / `#[target(wasm_wasi)]` may only take /
    /// return types expressible across the chosen boundary.
    ///
    /// Both `#[target(wasm_browser)]` and `#[target(wasm_wasi)]` exports
    /// marshal the rich owned surface — records / `option` / `result` /
    /// `string` / `list` — via the canonical-ABI trampolines (the browser
    /// glue marshals JS objects against the same layout the component WIT
    /// describes). So the only hard rejection is a borrow (`ref` /
    /// `mut ref`), which has no by-value export form. Owned types the
    /// codegen trampoline does not yet lower (nested aggregates, variant
    /// params) are not hard errors: they are omitted from the typed
    /// surface with a build-time note (`cli::warn_unlowered_exports`) and
    /// remain raw core exports.
    fn check_wasm_export_boundary(&mut self, f: &Function) {
        let Some(spec) = crate::target::target_spec_of(&f.attributes) else {
            return;
        };
        if spec.negated {
            return;
        }
        if !f.is_pub || f.self_param.is_some() || f.name == "main" {
            return;
        }
        let is_wasm_export = spec
            .names
            .iter()
            .any(|n| n == "wasm_browser" || n == "wasm_wasi");
        if !is_wasm_export {
            return;
        }
        for p in &f.params {
            if let Some(msg) = Self::wasm_export_boundary_violation(&p.ty, "parameter") {
                self.type_error(
                    format!("wasm export '{}': {msg}", f.name),
                    p.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
        if let Some(ref rt) = f.return_type {
            if let Some(msg) = Self::wasm_export_boundary_violation(rt, "return") {
                self.type_error(
                    format!("wasm export '{}': {msg}", f.name),
                    rt.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
    }

    /// WASM export boundary: the canonical ABI / browser glue express
    /// owned records / variants / `string` / `list`, so the only hard
    /// rejection is a borrow (`ref` / `mut ref`), which has no by-value
    /// export form. Everything else is accepted; whether codegen can lower
    /// it yet is a separate, non-fatal concern (omitted-with-a-note, see
    /// `check_wasm_export_boundary`).
    fn wasm_export_boundary_violation(ty: &TypeExpr, position: &str) -> Option<String> {
        match &ty.kind {
            TypeKind::Ref(_) => Some(format!(
                "`ref` {position}s cannot cross the wasm export boundary — pass an owned value \
                 (neither the Component Model canonical ABI nor the browser glue has a borrow \
                 form for exported functions)",
            )),
            TypeKind::MutRef(_) => Some(format!(
                "`mut ref` {position}s cannot cross the wasm export boundary — pass an owned \
                 value (neither the Component Model canonical ABI nor the browser glue has a \
                 borrow form for exported functions)",
            )),
            _ => None,
        }
    }

    /// Enforce the `host fn` parameter/return restriction: primitives,
    /// `Copy`-satisfying types, and opaque-handle newtypes (single
    /// primitive-field structs) only. Owned non-`Copy` and `ref` /
    /// `mut ref` get targeted diagnostics; generics are structurally
    /// impossible (the grammar has no generic-param list).
    fn check_host_fn_boundary(&mut self, e: &ExternFunction) {
        for p in &e.params {
            if let Some(msg) = self.host_boundary_violation(&p.ty, "parameter") {
                self.type_error(
                    format!("host fn '{}': {msg}", e.name),
                    p.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
        if let Some(ref rt) = e.return_type {
            if let Some(msg) = self.host_boundary_violation(rt, "return") {
                self.type_error(
                    format!("host fn '{}': {msg}", e.name),
                    rt.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
    }

    /// `None` when `ty` may cross the host boundary; `Some(message)`
    /// naming the violation otherwise. `position` is "parameter" or
    /// "return type" for message text.
    fn host_boundary_violation(&mut self, ty: &TypeExpr, position: &str) -> Option<String> {
        match &ty.kind {
            // Borrow aliasing rules are a Kāra-compiler property; the
            // host cannot be asked to honor them.
            TypeKind::Ref(_) => Some(format!(
                "`ref` {position}s cannot cross the host boundary — the host \
                 cannot honor Kāra's borrow rules; pass an opaque handle or a \
                 (pointer, length) pair instead (design.md § Host Functions)",
            )),
            TypeKind::MutRef(_) => Some(format!(
                "`mut ref` {position}s cannot cross the host boundary — the \
                 host cannot honor Kāra's borrow rules; pass an opaque handle \
                 or a (pointer, length) pair instead (design.md § Host Functions)",
            )),
            // Raw pointers are primitive at the boundary (the unsafe
            // contract is the programmer's, same as extern "C").
            TypeKind::Pointer { .. } => None,
            _ => {
                let lowered = self.lower_type_expr(ty, &[]);
                if self.host_boundary_type_ok(&lowered) {
                    None
                } else {
                    Some(format!(
                        "{position} type `{}` cannot cross the host boundary — \
                         only primitives, `Copy`-satisfying types, and \
                         opaque-handle newtypes (single primitive-field \
                         structs) are permitted; owned non-`Copy` values \
                         raise ownership-transfer questions the host cannot \
                         answer (design.md § Host Functions)",
                        type_display(&lowered),
                    ))
                }
            }
        }
    }

    /// Lowered-type leg of the host-boundary check: primitives,
    /// `Copy`-satisfying types, opaque-handle newtypes.
    fn host_boundary_type_ok(&self, ty: &Type) -> bool {
        if matches!(ty, Type::Pointer { .. }) {
            return true;
        }
        if self.is_copy_type_during_check(ty) {
            return true;
        }
        // Opaque-handle newtype: user struct with exactly one
        // primitive-typed field. The host identity is the scalar; the
        // wrapper exists purely for stronger typing — `Copy` derive is
        // not required (handles often deliberately aren't Copy so a
        // Drop impl can release the host resource).
        if let Type::Named { name, args } = ty {
            if args.is_empty() {
                if let Some(info) = self.env.structs.get(name) {
                    if info.fields.len() == 1 {
                        let (_, field_ty, _) = &info.fields[0];
                        return matches!(
                            field_ty,
                            Type::Int(_)
                                | Type::UInt(_)
                                | Type::Float(_)
                                | Type::Bool
                                | Type::Char
                                | Type::Pointer { .. }
                        );
                    }
                }
            }
        }
        false
    }

    /// Type-check default method bodies inside a trait declaration.
    /// `Self` is treated as an abstract type parameter (`Type::TypeParam("Self")`)
    /// so signature and body references to `Self`/`self` resolve consistently.
    fn check_trait_def(&mut self, t: &TraitDef) {
        // Variance markers are legal only on stdlib struct/enum
        // declarations (design.md § Variance) — never on traits.
        self.reject_user_variance_markers(&t.generic_params, false);

        let mut enclosing = vec!["Self".to_string()];
        if let Some(ref generics) = t.generic_params {
            for p in &generics.params {
                enclosing.push(p.name.clone());
            }
        }

        // Validate inline bounds and where clause on the trait itself
        self.validate_all_bounds(&t.generic_params, &t.where_clause, &enclosing);
        self.validate_supertraits(&t.name, &t.supertraits);

        // Save outer bounds. Trait-level generics' bounds + supertraits-as-Self
        // are visible to default method bodies. Restored after the trait's
        // items are checked.
        let saved_bounds = self.enclosing_bounds.clone();
        let saved_param_sites = self.enclosing_param_sites.clone();
        self.note_param_sites(&t.generic_params);
        for (name, bounds) in Self::collect_param_bounds(&t.generic_params, &t.where_clause) {
            self.enclosing_bounds.insert(name, bounds);
        }
        // And their `Output = T`s (B-2026-10-27-14).
        let saved_assoc_eqs = self.enclosing_assoc_eqs.clone();
        self.enclosing_assoc_eqs
            .extend(self.collect_assoc_eqs(&t.where_clause));
        if !t.supertraits.is_empty() {
            self.enclosing_bounds
                .entry("Self".to_string())
                .or_default()
                .extend(t.supertraits.iter().cloned());
        }

        // Slice 3.5 of the method-resolution CR: track the enclosing trait so
        // `self.method()` in a default body dispatches through the trait's
        // own methods + supertrait closure rather than silently falling
        // through.
        let saved_enclosing_trait = self.enclosing_trait.take();

        // Lint-level slice 4b — push the trait declaration's lint
        // overrides for the duration of its default-body checking.
        self.lint_override_stack.push(t.lint_overrides.clone());
        self.enclosing_trait = Some(t.name.clone());

        let self_type = Type::TypeParam("Self".to_string());
        for item in &t.items {
            if let TraitItem::Method(method) = item {
                self.warn_return_clause_on_fn(
                    method.return_type.as_ref(),
                    method.effects.as_ref(),
                    t.stdlib_origin,
                    &[],
                );
                if let Some(ref body) = method.body {
                    let synthesized = Function {
                        span: method.span,
                        attributes: Vec::new(),
                        doc_comment: None,
                        is_pub: false,
                        is_private: false,
                        is_unsafe: false,
                        is_comptime: false,
                        name: method.name.clone(),
                        generic_params: method.generic_params.clone(),
                        params: method.params.clone(),
                        self_param: method.self_param.clone(),
                        // Trait methods carry no `frozen` receiver (stage 2.7 is impl-only).
                        self_is_frozen: false,
                        self_is_own: method.self_is_own,
                        self_span: None,
                        return_type: method.return_type.clone(),
                        effects: method.effects.clone(),
                        requires: method.requires.clone(),
                        ensures: method.ensures.clone(),
                        where_clause: method.where_clause.clone(),
                        body: body.clone(),
                        stdlib_origin: t.stdlib_origin,
                        deprecation: None,
                        unstable: None,
                        is_track_caller: false,
                        is_gpu: false,
                        inline_hint: None,
                        is_cold: false,
                        lint_overrides: Vec::new(),
                        profile_compat: Vec::new(),
                        no_effect: Vec::new(),
                        abi: None,
                    };
                    self.check_function(&synthesized, Some(&self_type), &enclosing);
                }
            }
        }

        self.enclosing_assoc_eqs = saved_assoc_eqs;
        self.enclosing_bounds = saved_bounds;
        self.enclosing_param_sites = saved_param_sites;
        self.enclosing_trait = saved_enclosing_trait;
        self.lint_override_stack.pop();
    }

    /// Build a map of user-defined type names → `is_pub`. Types absent from the
    /// map are treated as public (builtins, primitives, stdlib-registered types
    /// like `Option` / `Result` / `F32` live outside the user AST).
    ///
    /// CR-24 slice 6b: imported types are folded in under their local name
    /// (alias-aware) with the *origin* module's visibility. An imported type
    /// whose origin is `Default` or `Private` behaves identically to a
    /// locally-declared non-`pub` type when it appears in a `pub` signature
    /// — the type is not part of the current package's public API, so
    /// leaking it through one trips `E0221 PrivateTypeInPublicSignature`.
    fn collect_type_visibility(&self) -> HashMap<String, bool> {
        let mut map: HashMap<String, bool> = HashMap::new();
        // A library type is the library's to expose: a program's `pub fn`
        // may name `TcpStream` or `VecIter[i64]` (B-2026-10-21-53).
        let library = self.program.library_start.unwrap_or(usize::MAX);
        for item in &self.program.items {
            match item {
                Item::StructDef(s) => {
                    map.insert(s.name.clone(), s.is_pub || s.span.offset >= library);
                }
                Item::EnumDef(e) => {
                    map.insert(e.name.clone(), e.is_pub || e.span.offset >= library);
                }
                Item::TraitDef(t) => {
                    map.insert(t.name.clone(), t.is_pub || t.span.offset >= library);
                }
                Item::TypeAlias(t) => {
                    map.insert(t.name.clone(), t.is_pub);
                }
                Item::DistinctType(d) => {
                    map.insert(d.name.clone(), d.is_pub);
                }
                _ => {}
            }
        }
        for (name, (_origin_path, _origin_name, vis)) in &self.type_origins {
            // Only overwrite when we don't already have a local entry for
            // this name; a local declaration shadows an import for purposes
            // of the signature check.
            map.entry(name.clone()).or_insert_with(|| vis.is_pub());
        }
        map
    }

    /// Walk a `TypeExpr` and emit `PrivateTypeInPublicSignature` for every
    /// reference to a non-`pub` user-defined type. `generic_scope` suppresses
    /// single-segment paths that name an in-scope generic parameter (e.g. `T`
    /// in `fn foo[T](x: T)`).
    ///
    /// Note on scope: the check fires on name-visible leaks only. Cross-module
    /// private-field access (`user.password_hash` from outside the defining
    /// module) is part of CR-18 but gated on the module system (CR-24) — with
    /// a single-module compilation unit, every access is "same project" per
    /// design.md § Three-level visibility, so the field rule has no firing
    /// sites today.
    /// Reject a Kāra BORROW in a foreign-import signature, with the raw-pointer
    /// spelling the design contract actually calls for. B-2026-08-06-17.
    ///
    /// `unsafe extern "C" { fn strlen(s: ref CStr) -> usize; }` is the natural
    /// first spelling an FFI newcomer writes, and it type-checked cleanly and
    /// then died in the backend with a raw LLVM module-verification error
    /// (`Call parameter type does not match function signature! {ptr, i64} …
    /// ptr`) — a `ref` to an UNSIZED type is a fat two-word `{ptr, len}` value
    /// and the extern lowering expects a thin pointer. The sanctioned form is
    /// `*const u8` + `.as_ptr()` (design.md § C-String Literals, FFI handoff).
    ///
    /// Rejects EVERY `ref` / `mut ref`, not just the fat ones. Two reasons: a
    /// borrow is a Kāra-side ownership concept with no C meaning, so the thin
    /// cases build only by coincidence of layout; and the alternative — a rule
    /// keyed on whether the referent happens to lower fat — would put a codegen
    /// layout question in the typechecker, which is exactly the coupling
    /// `docs/design.md § Codegen architecture` forbids. Nothing in-tree spells
    /// an extern parameter or return with `ref` (checked).
    ///
    /// Visibility-independent, like the C-unwind panics rule and unlike
    /// [`Self::check_type_expr_visibility`]: an unrepresentable foreign
    /// signature is wrong whether or not anyone outside can see it.
    ///
    /// TWO EXEMPTIONS, both load-bearing and both found by the suite when an
    /// earlier blanket form of this rule broke them:
    ///
    /// * `host fn` (`abi == "host"`) has its OWN boundary rule with
    ///   host-specific remedies ("pass an opaque handle or a (pointer, length)
    ///   pair"). Firing here too just double-reports one mistake with a worse
    ///   second message.
    /// * `ref Foo` where `Foo` is an OPAQUE foreign type (`type Foo;` in an
    ///   extern block) is the canonical Kāra-side handle form — design.md §
    ///   Opaque Foreign Types, and a positive control in
    ///   `test_opaque_type_through_ref_accepted`. It is exactly the shape this
    ///   rule otherwise recommends: an opaque type has no Kāra-visible body, so
    ///   a reference to it IS the thin pointer, with nothing that could make it
    ///   fat. The rule is therefore "a borrow of a KĀRA-REPRESENTABLE type has
    ///   no C meaning", not "a borrow is never FFI-safe".
    fn check_extern_signature_ffi_safe(&mut self, e: &ExternFunction) {
        if e.abi == "host" {
            return;
        }
        for p in &e.params {
            self.check_extern_type_expr_ffi_safe(&p.ty, &e.name, false);
            self.check_extern_value_crosses(&p.ty, &e.name, false);
        }
        if let Some(ref rt) = e.return_type {
            self.check_extern_type_expr_ffi_safe(rt, &e.name, true);
            self.check_extern_value_crosses(rt, &e.name, true);
        }
    }

    /// A by-value parameter or result of a foreign import is a type that
    /// crosses to C (design.md §15 "What crosses"), checked where the
    /// declaration is written. B-2026-11-19-56: `String` and a C-like enum
    /// with no `#[repr]` passed `karac check` and failed only at a call, as
    /// E0516 "not lowered yet". The check refuses only what is never a C
    /// type: the library's owned text and collections, a non-empty tuple, and
    /// a program enum that carries data or has no `#[repr]` to fix its tag.
    /// Structs are left to lowering, whose plain-data rule decides them.
    fn check_extern_value_crosses(&mut self, ty: &TypeExpr, owner: &str, is_return: bool) {
        let position = if is_return { "return" } else { "parameter" };
        let why = match &ty.kind {
            TypeKind::Tuple(elems) if !elems.is_empty() => {
                "a tuple has no C layout; pass a `#[repr(C)]` struct".to_string()
            }
            TypeKind::Path(p) if p.segments.len() == 1 => {
                let name = p.segments[0].as_str();
                let library = self.program.library_start.unwrap_or(usize::MAX);
                let program_enum = self.program.items.iter().find_map(|it| match it {
                    Item::EnumDef(d) if d.name == name && d.span.offset < library => Some(d),
                    _ => None,
                });
                let program_struct = self.program.items.iter().find_map(|it| match it {
                    Item::StructDef(d) if d.name == name && d.span.offset < library => Some(d),
                    _ => None,
                });
                if let Some(d) = program_enum {
                    let c_like = d
                        .variants
                        .iter()
                        .all(|v| matches!(v.kind, VariantKind::Unit));
                    let repr = d.attributes.iter().any(|a| a.is_bare("repr"));
                    if !c_like {
                        format!(
                            "the enum `{name}` carries data, and only a C-like enum crosses \
                             (as its `#[repr(C)]` or `#[repr(intN)]` tag)"
                        )
                    } else if !repr {
                        format!(
                            "the enum `{name}` has no `#[repr]`, so its tag has no fixed C \
                             type; add `#[repr(C)]` or an integer repr such as `#[repr(i32)]`"
                        )
                    } else {
                        return;
                    }
                } else if let Some(d) = program_struct {
                    // A by-value struct crosses only with a fixed layout:
                    // without `#[repr(C)]` its field order and padding are
                    // unspecified, so C would read it at the wrong offsets
                    // (review ruling on B-2026-11-19-56). A transparent
                    // struct crosses as its one field.
                    let fixed = d.attributes.iter().any(|a| {
                        a.is_bare("repr")
                            && a.args.iter().any(|arg| {
                                matches!(
                                    arg.value.as_ref().map(|e| &e.kind),
                                    Some(ExprKind::Identifier(n)) if n == "C" || n == "transparent"
                                )
                            })
                    });
                    if fixed {
                        return;
                    }
                    let message = format!(
                        "error[E_EXTERN_TYPE_NOT_FFI_SAFE]: the {position} type of the foreign \
                         import '{owner}' does not cross to C: the struct `{name}` has no \
                         `#[repr(C)]`, so its field order and padding are unspecified and C \
                         would read it at the wrong offsets; add `#[repr(C)]` to `{name}` \
                         (design.md §15)"
                    );
                    let at = d.span;
                    if at.column >= 1 && at.offset + 1 >= at.column {
                        let indent = " ".repeat(at.column - 1);
                        let fix = FixIt {
                            span: Span {
                                line: at.line,
                                column: 1,
                                offset: at.offset - (at.column - 1),
                                length: 0,
                            },
                            replacement: format!("{indent}#[repr(C)]\n"),
                        };
                        self.type_error_with_fix_it(
                            message,
                            ty.span,
                            TypeErrorKind::ExternSignatureInvalid,
                            fix,
                        );
                    } else {
                        self.type_error(message, ty.span, TypeErrorKind::ExternSignatureInvalid);
                    }
                    return;
                } else {
                    match name {
                        "String" | "Str" => {
                            if is_return {
                                "Kāra's `String` is owned text with no C layout; return `*const u8` \
                             and read the C string inside an `unsafe` block"
                                .to_string()
                            } else {
                                format!(
                                    "Kāra's `String` is owned text with no C layout; take \
                                 `*const u8` and pass `s.as_ptr()` (`{owner}(s.as_ptr())`)"
                                )
                            }
                        }
                        "Vec" | "Map" | "Set" | "SortedMap" | "SortedSet" | "VecDeque"
                        | "Option" | "Result" | "Box" | "Slice" => format!(
                            "`{name}` is a Kāra library type with no C layout; pass a raw \
                             pointer (and a length) instead"
                        ),
                        _ => return,
                    }
                }
            }
            _ => return,
        };
        self.type_error(
            format!(
                "error[E_EXTERN_TYPE_NOT_FFI_SAFE]: the {position} type of the foreign import \
                 '{owner}' does not cross to C: {why}. What crosses is an integer, `bool`, \
                 `char`, `f32`, `f64`, a raw pointer, a C-like enum with `#[repr(C)]` or \
                 `#[repr(intN)]`, or a plain-data struct (design.md §15)"
            ),
            ty.span,
            TypeErrorKind::ExternSignatureInvalid,
        );
    }

    /// One position of an extern signature. Reports the OUTERMOST borrow only —
    /// recursing into the referent after reporting would stack a second
    /// diagnostic on the same span for one authoring mistake.
    fn check_extern_type_expr_ffi_safe(&mut self, ty: &TypeExpr, owner: &str, is_return: bool) {
        let (TypeKind::Ref(inner) | TypeKind::MutRef(inner)) = &ty.kind else {
            return;
        };
        let mutable = matches!(&ty.kind, TypeKind::MutRef(_));
        let spelled = if mutable { "mut ref" } else { "ref" };
        let (code, position) = if is_return {
            ("E_EXTERN_REF_RETURN", "return")
        } else {
            ("E_EXTERN_REF_PARAM", "parameter")
        };
        // `CStr` and `String` are the two the FFI docs walk through, and the
        // shapes that produced the backend crash, so name their exact fix.
        let referent = match &inner.kind {
            TypeKind::Path(p) => p.segments.last().map(|s| s.as_str()).unwrap_or(""),
            _ => "",
        };
        // An opaque foreign type has no Kāra-visible body, so `ref Foo` IS the
        // thin handle pointer — the sanctioned form, not a violation.
        if self.env.opaque_foreign_types.contains(referent) {
            return;
        }
        let remedy = match referent {
            // A returned borrow has no call-site pointer to hand over: the
            // C side returns an address, read under `unsafe`.
            "CStr" | "String" if is_return => "return `*const u8` and read the C string it \
                 points to inside an `unsafe` block"
                .to_string(),
            "CStr" | "String" => format!(
                "pass `*const u8` and hand over the data pointer at the call site with `.as_ptr()` \
                 — `fn {}(s: *const u8) …` called as `{}(x.as_ptr())`",
                owner, owner
            ),
            _ => format!(
                "use a raw pointer (`*const {r}` / `*mut {r}`) — a borrow is a Kāra ownership \
                 form with no C representation",
                r = if referent.is_empty() { "T" } else { referent }
            ),
        };
        self.type_error(
            format!(
                "error[{}]: `{}` is not a valid {} type for the foreign import '{}': {}",
                code, spelled, position, owner, remedy
            ),
            ty.span,
            TypeErrorKind::ExternSignatureInvalid,
        );
    }

    /// Whether `ty` is a path to a type `type_vis` records as not `pub`.
    fn names_private_type(ty: &TypeExpr, type_vis: &HashMap<String, bool>) -> bool {
        match &ty.kind {
            TypeKind::Path(p) => p
                .segments
                .last()
                .is_some_and(|last| type_vis.get(last).copied() == Some(false)),
            _ => false,
        }
    }

    /// A `pub fn`'s bounds are part of its signature: a caller must name
    /// the trait to satisfy it, so `pub fn f[T: Hid](t: T)` over a private
    /// `trait Hid` is the same leak as a private parameter type (review
    /// ruling on B-2026-11-17-39).
    fn check_bounds_visibility(
        &mut self,
        generic_params: &Option<GenericParams>,
        where_clause: &Option<WhereClause>,
        generic_scope: &[String],
        type_vis: &HashMap<String, bool>,
        owner: &str,
    ) {
        let mut bounds: Vec<&TraitBound> = Vec::new();
        if let Some(gp) = generic_params {
            for p in &gp.params {
                bounds.extend(p.bounds.iter());
            }
        }
        if let Some(wc) = where_clause {
            for c in &wc.constraints {
                if let WhereConstraint::TypeBound { bounds: bs, .. } = c {
                    bounds.extend(bs.iter());
                }
            }
        }
        for b in bounds {
            if let Some(last) = b.path.last() {
                if type_vis.get(last).copied() == Some(false) {
                    self.type_error(
                        format!(
                            "trait '{last}', which is not `pub`, leaks through a bound of '{owner}': a \
                             caller must implement it to call '{owner}' and cannot name it; \
                             mark the trait `pub` or remove the bound from the public surface"
                        ),
                        b.span,
                        TypeErrorKind::PrivateTypeInPublicSignature,
                    );
                }
            }
            for a in b.generic_args.iter().flatten() {
                if let GenericArg::Type(t) = a {
                    self.check_type_expr_visibility(t, generic_scope, type_vis, "a bound", owner);
                }
            }
        }
    }

    fn check_type_expr_visibility(
        &mut self,
        ty: &TypeExpr,
        generic_scope: &[String],
        type_vis: &HashMap<String, bool>,
        context: &str,
        owner: &str,
    ) {
        match &ty.kind {
            TypeKind::Path(p) => {
                if let Some(ref args) = p.generic_args {
                    for a in args {
                        if let GenericArg::Type(t) = a {
                            self.check_type_expr_visibility(
                                t,
                                generic_scope,
                                type_vis,
                                context,
                                owner,
                            );
                        }
                    }
                }
                let last = match p.segments.last() {
                    Some(s) => s.clone(),
                    None => return,
                };
                if p.segments.len() == 1 && generic_scope.iter().any(|g| g == &last) {
                    return;
                }
                if let Some(false) = type_vis.get(&last).copied() {
                    self.type_error(
                        format!(
                            "type '{}', which is not `pub`, leaks through {} of '{}'; mark the type `pub` or remove it from the public surface",
                            last, context, owner
                        ),
                        ty.span,
                        TypeErrorKind::PrivateTypeInPublicSignature,
                    );
                }
            }
            TypeKind::Tuple(ts) => {
                for t in ts {
                    self.check_type_expr_visibility(t, generic_scope, type_vis, context, owner);
                }
            }
            TypeKind::Array { element, .. } => {
                self.check_type_expr_visibility(element, generic_scope, type_vis, context, owner);
            }
            TypeKind::Pointer { inner, .. }
            | TypeKind::Ref(inner)
            | TypeKind::MutRef(inner)
            | TypeKind::MutSlice(inner)
            | TypeKind::Weak(inner)
            | TypeKind::Frozen(inner) => {
                self.check_type_expr_visibility(inner, generic_scope, type_vis, context, owner);
            }
            TypeKind::FnType {
                params,
                return_type,
                ..
            } => {
                for p in params {
                    self.check_type_expr_visibility(p, generic_scope, type_vis, context, owner);
                }
                if let Some(ref rt) = return_type {
                    self.check_type_expr_visibility(rt, generic_scope, type_vis, context, owner);
                }
            }
            // `impl Trait` slice 1 stub: walk the trait-path's last
            // segment + generic-arg types under the same
            // private-type-leak rule as `TypeKind::Path`. Full
            // typechecker semantics for `impl Trait` land in slice 3
            // (see phase-5-diagnostics.md line 397); the visibility
            // check is independent of those semantics — a private
            // trait name in an `impl T` public-signature is just as
            // much a leak as in a `T` public-signature.
            TypeKind::ImplTrait {
                trait_path,
                args,
                assoc_bindings,
                ..
            } => {
                for a in args {
                    if let GenericArg::Type(t) = a {
                        self.check_type_expr_visibility(t, generic_scope, type_vis, context, owner);
                    }
                }
                // A private type named in an inline binding leaks through a
                // public signature exactly as one named positionally does.
                for b in assoc_bindings {
                    self.check_type_expr_visibility(&b.ty, generic_scope, type_vis, context, owner);
                }
                if let Some(last) = trait_path.segments.last() {
                    if !(trait_path.segments.len() == 1 && generic_scope.iter().any(|g| g == last))
                    {
                        if let Some(false) = type_vis.get(last).copied() {
                            self.type_error(
                                format!(
                                    "type '{}', which is not `pub`, leaks through {} of '{}'; mark the type `pub` or remove it from the public surface",
                                    last, context, owner
                                ),
                                ty.span,
                                TypeErrorKind::PrivateTypeInPublicSignature,
                            );
                        }
                    }
                }
            }
            // `dyn Trait` slice 5: same private-type-leak rule as
            // `Path` / `ImplTrait` — a private trait name surfacing
            // through a `pub` signature via `dyn Trait` is a leak.
            TypeKind::Dyn {
                trait_path, args, ..
            } => {
                for a in args {
                    if let GenericArg::Type(t) = a {
                        self.check_type_expr_visibility(t, generic_scope, type_vis, context, owner);
                    }
                }
                if let Some(last) = trait_path.segments.last() {
                    if !(trait_path.segments.len() == 1 && generic_scope.iter().any(|g| g == last))
                    {
                        if let Some(false) = type_vis.get(last).copied() {
                            self.type_error(
                                format!(
                                    "type '{}', which is not `pub`, leaks through {} of '{}'; mark the type `pub` or remove it from the public surface",
                                    last, context, owner
                                ),
                                ty.span,
                                TypeErrorKind::PrivateTypeInPublicSignature,
                            );
                        }
                    }
                }
            }
            TypeKind::Unit | TypeKind::Error => {}
        }
    }

    /// Refuse an inherent impl on a type the program does not declare,
    /// `impl Vec[i64] { .. }` (design.md § Coherence, "Inherent impls only on
    /// your own types"; B-2026-11-04-15). The standard library's own impls
    /// are exempt: the appended library sources, a spliced gated module, and
    /// a baked module compiled as its own program.
    pub(super) fn check_inherent_impl_locality(&mut self) {
        if self.compiling_stdlib {
            return;
        }
        let library = self.program.library_start.unwrap_or(usize::MAX);
        let mut local: HashSet<&str> = HashSet::new();
        let mut aliases: Vec<(&str, &TypeExpr)> = Vec::new();
        for item in &self.program.items {
            match item {
                Item::StructDef(s) => {
                    local.insert(s.name.as_str());
                }
                Item::EnumDef(e) => {
                    local.insert(e.name.as_str());
                }
                Item::UnionDef(u) => {
                    local.insert(u.name.as_str());
                }
                Item::DistinctType(d) => {
                    local.insert(d.name.as_str());
                }
                Item::TypeAlias(a) => aliases.push((a.name.as_str(), &a.ty)),
                Item::ExternBlock(b) => {
                    for it in &b.items {
                        if let ExternItem::OpaqueType(o) = it {
                            local.insert(o.name.as_str());
                        }
                    }
                }
                _ => {}
            }
        }
        fn head(ty: &TypeExpr) -> Option<&str> {
            match &ty.kind {
                TypeKind::Path(p) => p.segments.last().map(String::as_str),
                _ => None,
            }
        }
        // An alias names its own type only when what it aliases is one
        // (`type Grid = Board`); `type Grid = Vec[i64]` stays the Vec.
        loop {
            let before = local.len();
            for (name, ty) in &aliases {
                if head(ty).is_some_and(|h| local.contains(h)) {
                    local.insert(name);
                }
            }
            if local.len() == before {
                break;
            }
        }
        let mut refused: Vec<(String, Span)> = Vec::new();
        for item in &self.program.items {
            let Item::ImplBlock(imp) = item else { continue };
            if imp.trait_name.is_some()
                || imp.span.offset >= library
                || crate::prelude::gated_module_at(imp.span.offset).is_some()
                || matches!(imp.target_type.kind, TypeKind::Error)
                || imp.items.iter().any(|it| match it {
                    ImplItem::Method(m) => m.stdlib_origin,
                    ImplItem::AssocType(_) => false,
                })
            {
                continue;
            }
            let impl_params = Self::generic_param_names(&imp.generic_params);
            let own = head(&imp.target_type)
                .is_some_and(|h| local.contains(h) && !impl_params.contains(&h.to_string()));
            if !own {
                refused.push((
                    crate::formatter::render_type_expr(&imp.target_type),
                    imp.span,
                ));
            }
        }
        for (target, span) in refused {
            self.type_error(
                format!(
                    "inherent impl on `{target}`, a type this program does not declare: \
                     a package may write `impl Type {{ .. }}` only for its own types \
                     (design.md § Coherence). Write a trait and implement it for \
                     `{target}`, or wrap the type in a `distinct type`"
                ),
                span,
                TypeErrorKind::ConflictingImpl,
            );
        }
    }

    /// Flag non-`pub` types appearing in `pub` signature positions across
    /// functions, methods, extern functions, struct fields, enum variant
    /// payloads, type aliases, and constants. See CR-18.
    pub(super) fn check_signature_visibility(&mut self) {
        let type_vis = self.collect_type_visibility();
        let items: &[Item] = &self.program.items;
        // The library's signatures name the library's types. `type_vis` is
        // keyed by name, so a program's private `trait Receiver` would read
        // as the type the library's `channel` returns (B-2026-11-07-6).
        let library = self.program.library_start.unwrap_or(usize::MAX);
        for item in items {
            if item.span().offset >= library {
                continue;
            }
            match item {
                Item::Function(f) if f.is_pub => {
                    let scope = Self::generic_param_names(&f.generic_params);
                    self.check_bounds_visibility(
                        &f.generic_params,
                        &f.where_clause,
                        &scope,
                        &type_vis,
                        &f.name,
                    );
                    for p in &f.params {
                        self.check_type_expr_visibility(
                            &p.ty,
                            &scope,
                            &type_vis,
                            "parameter",
                            &f.name,
                        );
                    }
                    if let Some(ref rt) = f.return_type {
                        self.check_type_expr_visibility(
                            rt,
                            &scope,
                            &type_vis,
                            "return type",
                            &f.name,
                        );
                    }
                }
                Item::ExternFunction(e) if e.is_pub => {
                    self.check_extern_signature_ffi_safe(e);
                    for p in &e.params {
                        self.check_type_expr_visibility(
                            &p.ty,
                            &[],
                            &type_vis,
                            "extern parameter",
                            &e.name,
                        );
                    }
                    if let Some(ref rt) = e.return_type {
                        self.check_type_expr_visibility(
                            rt,
                            &[],
                            &type_vis,
                            "extern return type",
                            &e.name,
                        );
                    }
                }
                // Non-`pub` top-level foreign import: no private-type leak to
                // check, but FFI-safety still applies.
                Item::ExternFunction(e) => self.check_extern_signature_ffi_safe(e),
                Item::ExternBlock(b) => {
                    for it in &b.items {
                        match it {
                            ExternItem::Function(e) if e.is_pub => {
                                self.check_extern_signature_ffi_safe(e);
                                for p in &e.params {
                                    self.check_type_expr_visibility(
                                        &p.ty,
                                        &[],
                                        &type_vis,
                                        "extern parameter",
                                        &e.name,
                                    );
                                }
                                if let Some(ref rt) = e.return_type {
                                    self.check_type_expr_visibility(
                                        rt,
                                        &[],
                                        &type_vis,
                                        "extern return type",
                                        &e.name,
                                    );
                                }
                            }
                            // FFI-safety is visibility-independent (see
                            // `check_extern_signature_ffi_safe`), so the
                            // non-`pub` arm still runs it — only the
                            // private-type-leak check above is `pub`-gated.
                            ExternItem::Function(e) => {
                                self.check_extern_signature_ffi_safe(e);
                            }
                            // Opaque foreign type declarations have no
                            // type-expression surface to visibility-check
                            // — the declaration *is* the type.
                            ExternItem::OpaqueType(_) => {}
                        }
                    }
                }
                Item::StructDef(s) if s.is_pub => {
                    let scope = Self::generic_param_names(&s.generic_params);
                    for f in &s.fields {
                        if f.is_pub {
                            let owner = format!("{}.{}", s.name, f.name);
                            self.check_type_expr_visibility(
                                &f.ty,
                                &scope,
                                &type_vis,
                                "struct field",
                                &owner,
                            );
                        }
                    }
                }
                Item::EnumDef(e) if e.is_pub => {
                    let scope = Self::generic_param_names(&e.generic_params);
                    for v in &e.variants {
                        match &v.kind {
                            VariantKind::Unit => {}
                            VariantKind::Tuple(ts) => {
                                let owner = format!("{}.{}", e.name, v.name);
                                for t in ts {
                                    self.check_type_expr_visibility(
                                        t,
                                        &scope,
                                        &type_vis,
                                        "enum variant payload",
                                        &owner,
                                    );
                                }
                            }
                            VariantKind::Struct(fs) => {
                                for f in fs {
                                    let owner = format!("{}.{}.{}", e.name, v.name, f.name);
                                    self.check_type_expr_visibility(
                                        &f.ty,
                                        &scope,
                                        &type_vis,
                                        "enum variant field",
                                        &owner,
                                    );
                                }
                            }
                        }
                    }
                }
                Item::TypeAlias(t) if t.is_pub => {
                    let scope = Self::generic_param_names(&t.generic_params);
                    self.check_type_expr_visibility(
                        &t.ty,
                        &scope,
                        &type_vis,
                        "type alias",
                        &t.name,
                    );
                }
                Item::DistinctType(d) if d.is_pub => {
                    let scope = Self::generic_param_names(&d.generic_params);
                    self.check_type_expr_visibility(
                        &d.base_type,
                        &scope,
                        &type_vis,
                        "distinct type base",
                        &d.name,
                    );
                }
                Item::ConstDecl(c) if c.is_pub => {
                    self.check_type_expr_visibility(&c.ty, &[], &type_vis, "constant", &c.name);
                }
                // An inherent impl of a type that is not `pub` is on no
                // public surface: its `pub fn`s are reached only through the
                // type, which users of the package cannot name. Rust's
                // `struct Solution; impl Solution { pub fn .. }` is that
                // shape (B-2026-11-09-24).
                Item::ImplBlock(imp)
                    if imp.trait_name.is_none()
                        && Self::names_private_type(&imp.target_type, &type_vis) => {}
                Item::ImplBlock(imp) => {
                    let impl_scope = Self::generic_param_names(&imp.generic_params);
                    for ii in &imp.items {
                        if let ImplItem::Method(m) = ii {
                            if m.is_pub {
                                let mut scope = impl_scope.clone();
                                scope.extend(Self::generic_param_names(&m.generic_params));
                                for p in &m.params {
                                    self.check_type_expr_visibility(
                                        &p.ty,
                                        &scope,
                                        &type_vis,
                                        "method parameter",
                                        &m.name,
                                    );
                                }
                                if let Some(ref rt) = m.return_type {
                                    self.check_type_expr_visibility(
                                        rt,
                                        &scope,
                                        &type_vis,
                                        "method return type",
                                        &m.name,
                                    );
                                }
                            }
                        }
                    }
                }
                Item::TraitDef(t) if t.is_pub => {
                    let trait_scope = Self::generic_param_names(&t.generic_params);
                    for ti in &t.items {
                        if let TraitItem::Method(m) = ti {
                            let mut scope = trait_scope.clone();
                            scope.extend(Self::generic_param_names(&m.generic_params));
                            for p in &m.params {
                                self.check_type_expr_visibility(
                                    &p.ty,
                                    &scope,
                                    &type_vis,
                                    "trait method parameter",
                                    &m.name,
                                );
                            }
                            if let Some(ref rt) = m.return_type {
                                self.check_type_expr_visibility(
                                    rt,
                                    &scope,
                                    &type_vis,
                                    "trait method return type",
                                    &m.name,
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // ── Phase 6 line 218 slice 2: ScopeLocal escape walker ──────────
    //
    // design.md § ScopeLocal: types implementing the sealed marker
    // trait `ScopeLocal` cannot escape the scope that created them.
    // The typechecker rejects them in three positions:
    //   (a) function return type — any fn, including non-`pub`
    //   (b) struct field type / enum variant payload — any field
    //   (c) channel `Sender.send(arg)` argument (handled in
    //       `src/typechecker/stdlib_io.rs::infer_channel_method` at
    //       the call site where the channel element type is known)
    //
    // The walker mirrors `check_signature_visibility`'s structure but
    // (i) runs regardless of `is_pub` (escape is escape — a private
    // fn returning a TaskHandle is still leaking it past the spawning
    // scope), (ii) keys off a `scope_local_types: HashSet<String>`
    // collected from `impl ScopeLocal for T {}` blocks across both
    // user `program.items` AND every entry in `STDLIB_PROGRAMS` (the
    // baked stdlib's impl blocks don't get spliced into
    // `program.items` — `synthetic_prelude_items` clones the
    // StructDef only, so the walker reaches into STDLIB_PROGRAMS
    // explicitly to pick up `impl[T] ScopeLocal for TaskHandle[T]`
    // from `runtime/stdlib/task_group.kara`).

    /// Collect type names with an `impl ScopeLocal for T {}` opt-in,
    /// across the user `program.items` AND the baked stdlib.
    fn collect_scope_local_types(&self) -> HashSet<String> {
        let mut out: HashSet<String> = HashSet::new();
        let mut record = |item: &Item| {
            let Item::ImplBlock(imp) = item else { return };
            let Some(ref trait_path) = imp.trait_name else {
                return;
            };
            if trait_path.segments.last().map(String::as_str) != Some("ScopeLocal") {
                return;
            }
            let TypeKind::Path(ref target_path) = imp.target_type.kind else {
                return;
            };
            if target_path.segments.len() != 1 {
                return;
            }
            out.insert(target_path.segments[0].clone());
        };
        for item in &self.program.items {
            record(item);
        }
        for (_, prog) in crate::prelude::STDLIB_PROGRAMS.iter() {
            for item in &prog.items {
                record(item);
            }
        }
        // A `TaskHandle` owns its task's result and borrows nothing, so on
        // the MIR pipeline it may outlive its group
        // (docs/library/concurrency.md § TaskGroup; B-2026-10-15-11).
        if self.cli_lint_overrides.strict_core || self.library_methods_from_source {
            out.remove("TaskHandle");
        }
        out
    }

    /// Walk a `TypeExpr` and emit `ScopeLocalEscape` for every
    /// reference to a `ScopeLocal`-marked type. The walker mirrors
    /// `check_type_expr_visibility` — same recursion shape over
    /// `TypeKind::Path` / `Tuple` / `Array` / `Pointer` / `Ref` /
    /// `MutRef` / `MutSlice` / `Weak` / `FnType` / `ImplTrait` /
    /// `Dyn` — but keys off the ScopeLocal type set instead of the
    /// visibility map. Generic-scope identifiers (`T` inside
    /// `fn foo[T](...)`) are passed through unchanged because the
    /// rule applies to the outermost named type, not type
    /// parameters.
    fn check_type_expr_scope_local(
        &mut self,
        ty: &TypeExpr,
        generic_scope: &[String],
        scope_local_types: &HashSet<String>,
        context: &str,
        owner: &str,
    ) {
        match &ty.kind {
            TypeKind::Path(p) => {
                if let Some(ref args) = p.generic_args {
                    for a in args {
                        if let GenericArg::Type(t) = a {
                            self.check_type_expr_scope_local(
                                t,
                                generic_scope,
                                scope_local_types,
                                context,
                                owner,
                            );
                        }
                    }
                }
                let last = match p.segments.last() {
                    Some(s) => s.clone(),
                    None => return,
                };
                if p.segments.len() == 1 && generic_scope.iter().any(|g| g == &last) {
                    return;
                }
                if scope_local_types.contains(&last) {
                    self.type_error(
                        format!(
                            "ScopeLocal type '{}' cannot appear in {} of '{}'; the value is bound \
                             to the scope that created it and cannot escape via return, \
                             field storage, or channel send",
                            last, context, owner
                        ),
                        ty.span,
                        TypeErrorKind::ScopeLocalEscape,
                    );
                }
            }
            TypeKind::Tuple(ts) => {
                for t in ts {
                    self.check_type_expr_scope_local(
                        t,
                        generic_scope,
                        scope_local_types,
                        context,
                        owner,
                    );
                }
            }
            TypeKind::Array { element, .. } => {
                self.check_type_expr_scope_local(
                    element,
                    generic_scope,
                    scope_local_types,
                    context,
                    owner,
                );
            }
            TypeKind::Pointer { inner, .. }
            | TypeKind::Ref(inner)
            | TypeKind::MutRef(inner)
            | TypeKind::MutSlice(inner)
            | TypeKind::Weak(inner) => {
                self.check_type_expr_scope_local(
                    inner,
                    generic_scope,
                    scope_local_types,
                    context,
                    owner,
                );
            }
            TypeKind::FnType {
                params,
                return_type,
                ..
            } => {
                for p in params {
                    self.check_type_expr_scope_local(
                        p,
                        generic_scope,
                        scope_local_types,
                        context,
                        owner,
                    );
                }
                if let Some(ref rt) = return_type {
                    self.check_type_expr_scope_local(
                        rt,
                        generic_scope,
                        scope_local_types,
                        context,
                        owner,
                    );
                }
            }
            // `impl Trait` / `dyn Trait` carry generic args we still
            // descend into (same shape as the visibility walker).
            TypeKind::ImplTrait {
                args,
                assoc_bindings,
                ..
            }
            | TypeKind::Dyn {
                args,
                assoc_bindings,
                ..
            } => {
                for a in args {
                    if let GenericArg::Type(t) = a {
                        self.check_type_expr_scope_local(
                            t,
                            generic_scope,
                            scope_local_types,
                            context,
                            owner,
                        );
                    }
                }
                for b in assoc_bindings {
                    self.check_type_expr_scope_local(
                        &b.ty,
                        generic_scope,
                        scope_local_types,
                        context,
                        owner,
                    );
                }
            }
            _ => {}
        }
    }

    /// Walk every function, struct, and enum in the program, emitting
    /// `ScopeLocalEscape` for each return-type / field / payload that
    /// references a `ScopeLocal`-marked type. Runs regardless of
    /// visibility — escape is escape. Channel-send check lives in
    /// `infer_channel_method`'s Sender.send arm where the channel
    /// element type is known.
    pub(super) fn check_scope_local_escape(&mut self) {
        let scope_local_types = self.collect_scope_local_types();
        if scope_local_types.is_empty() {
            return;
        }
        let items: &[Item] = &self.program.items;
        // The appended library's own items hold and return them on purpose
        // (`IsolatingGroup` holds a `TaskGroup`, §11.12).
        let library = self.program.library_start.unwrap_or(usize::MAX);
        for item in items {
            match item {
                Item::StructDef(s) if s.span.offset >= library => {}
                Item::Function(f) if f.span.offset >= library => {}
                Item::Function(f) => {
                    let scope = Self::generic_param_names(&f.generic_params);
                    if let Some(ref rt) = f.return_type {
                        self.check_type_expr_scope_local(
                            rt,
                            &scope,
                            &scope_local_types,
                            "return type",
                            &f.name,
                        );
                    }
                }
                Item::StructDef(s) => {
                    let scope = Self::generic_param_names(&s.generic_params);
                    for fld in &s.fields {
                        let owner = format!("{}.{}", s.name, fld.name);
                        self.check_type_expr_scope_local(
                            &fld.ty,
                            &scope,
                            &scope_local_types,
                            "struct field",
                            &owner,
                        );
                    }
                }
                Item::EnumDef(e) => {
                    let scope = Self::generic_param_names(&e.generic_params);
                    for v in &e.variants {
                        match &v.kind {
                            VariantKind::Unit => {}
                            VariantKind::Tuple(ts) => {
                                let owner = format!("{}.{}", e.name, v.name);
                                for t in ts {
                                    self.check_type_expr_scope_local(
                                        t,
                                        &scope,
                                        &scope_local_types,
                                        "enum variant payload",
                                        &owner,
                                    );
                                }
                            }
                            VariantKind::Struct(fs) => {
                                for fld in fs {
                                    let owner = format!("{}.{}.{}", e.name, v.name, fld.name);
                                    self.check_type_expr_scope_local(
                                        &fld.ty,
                                        &scope,
                                        &scope_local_types,
                                        "enum variant field",
                                        &owner,
                                    );
                                }
                            }
                        }
                    }
                }
                // The library's own methods are exempt: `with_deadline`
                // hands back the group it was given (core-semantics §11.10).
                Item::ImplBlock(imp)
                    if imp.span.offset >= self.program.library_start.unwrap_or(usize::MAX) => {}
                Item::ImplBlock(imp) => {
                    // Methods inside `impl` blocks — return-type
                    // check fires regardless of visibility. Parameter
                    // types are intentionally NOT checked: passing a
                    // ScopeLocal into a same-scope helper is the
                    // normal usage pattern (e.g.
                    // `tg_spawn_helper(mut tg, conn)`).
                    let impl_scope = Self::generic_param_names(&imp.generic_params);
                    for ii in &imp.items {
                        if let ImplItem::Method(m) = ii {
                            let mut scope = impl_scope.clone();
                            scope.extend(Self::generic_param_names(&m.generic_params));
                            if let Some(ref rt) = m.return_type {
                                self.check_type_expr_scope_local(
                                    rt,
                                    &scope,
                                    &scope_local_types,
                                    "method return type",
                                    &m.name,
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Const-expression evaluator (const generics slice 2). Walks `expr`
    /// against a target `Type`, returning either a resolved `ConstValue`
    /// or a `ConstEvalError`.
    ///
    /// Operand-type propagation: arithmetic / bitwise / shift ops propagate
    /// `target_ty` to both operands (recursing with the same target ensures
    /// `2 + 3` against `target_ty=i8` walks both literals as i8). Comparison
    /// and logical ops infer their operand target type from the operand
    /// expressions themselves (a comparison's result is `Bool`; the operand
    /// type comes from their literal suffixes / `ConstDecl` types). For
    /// comparisons, both sides must produce `ConstValue` variants from the
    /// same comparable family (int/int, bool/bool, char/char,
    /// enum-variant/enum-variant from the same enum).
    ///
    /// Identifier resolution at slice 2: tries `ConstDecl` lookup in
    /// `program.items`. Const-generic parameters via slice 1's `SubstValue`
    /// substitution context are not threaded here yet (slice 3 wires the
    /// inference solver to pass `SubstValue` through to the evaluator).
    pub(crate) fn eval_const_expr(
        &mut self,
        expr: &Expr,
        target_ty: &Type,
    ) -> Result<crate::prelude::ConstValue, ConstEvalError> {
        self.eval_const_expr_with_chain(expr, target_ty, &mut Vec::new())
    }

    fn eval_const_expr_with_chain(
        &mut self,
        expr: &Expr,
        target_ty: &Type,
        chain: &mut Vec<String>,
    ) -> Result<crate::prelude::ConstValue, ConstEvalError> {
        use crate::prelude::ConstValue;
        match &expr.kind {
            ExprKind::Integer(n, sfx) => {
                let ty = match sfx {
                    Some(IntSuffix::I8) => Type::Int(IntSize::I8),
                    Some(IntSuffix::I16) => Type::Int(IntSize::I16),
                    Some(IntSuffix::I32) => Type::Int(IntSize::I32),
                    Some(IntSuffix::I64) => Type::Int(IntSize::I64),
                    Some(IntSuffix::U8) => Type::UInt(UIntSize::U8),
                    Some(IntSuffix::U16) => Type::UInt(UIntSize::U16),
                    Some(IntSuffix::U32) => Type::UInt(UIntSize::U32),
                    Some(IntSuffix::U64) => Type::UInt(UIntSize::U64),
                    Some(IntSuffix::I128) => Type::Int(IntSize::I128),
                    Some(IntSuffix::U128) => Type::UInt(UIntSize::U128),
                    Some(IntSuffix::Usize) => Type::UInt(UIntSize::Usize),
                    Some(IntSuffix::Isize) => Type::Int(IntSize::Isize),
                    None => {
                        if matches!(target_ty, Type::Int(_) | Type::UInt(_)) {
                            target_ty.clone()
                        } else {
                            Type::Int(IntSize::I64)
                        }
                    }
                };
                // The literal is the full i128 value, except that an
                // unsigned-suffixed magnitude past the signed half is carried
                // as its wrapped bit pattern (B-2026-10-18-2).
                match sfx {
                    Some(IntSuffix::U64 | IntSuffix::Usize) if *n < 0 => {
                        integer_to_const_value(i128::from(*n as i64 as u64), &ty, &expr.span)
                    }
                    Some(IntSuffix::U128) if *n < 0 => Ok(ConstValue::U128(*n as u128)),
                    _ => integer_to_const_value(*n, &ty, &expr.span),
                }
            }
            // B-2026-08-12-10 — FLOAT literals. Previously unhandled, so
            // `let b: PositivePrice = 2.5;` over `f64 where self > 0.0` fell to
            // `NonConstShape` and was rejected as "not a compile-time constant"
            // while the integer twin was accepted. Purely ADDITIVE: the
            // evaluator never produced `F32`/`F64` before, so no existing
            // reduction changes — it only stops failing on a shape it could
            // always have folded.
            //
            // `f16`/`bf16` are deliberately left out: `ConstValue` has no
            // half-precision variant, and inventing one by widening to `f32`
            // would fold predicates at a precision the runtime does not use.
            // They keep today's behaviour.
            ExprKind::Float(f, sfx) => match sfx {
                Some(crate::token::FloatSuffix::F32) => Ok(ConstValue::F32(*f as f32)),
                Some(crate::token::FloatSuffix::F64) => Ok(ConstValue::F64(*f)),
                Some(_) => Err(ConstEvalError::NonConstShape(expr.span)),
                None => match target_ty {
                    Type::Float(crate::typechecker::types::FloatSize::F32) => {
                        Ok(ConstValue::F32(*f as f32))
                    }
                    Type::Float(crate::typechecker::types::FloatSize::F16)
                    | Type::Float(crate::typechecker::types::FloatSize::BF16) => {
                        Err(ConstEvalError::NonConstShape(expr.span))
                    }
                    _ => Ok(ConstValue::F64(*f)),
                },
            },
            ExprKind::Bool(b) => Ok(ConstValue::Bool(*b)),
            ExprKind::CharLit(c) => Ok(ConstValue::Char(*c)),
            ExprKind::ByteLit(b) => Ok(ConstValue::U8(*b)),
            ExprKind::Identifier(name) => {
                if chain.iter().any(|n| n == name) {
                    let mut chain_with_self = chain.clone();
                    chain_with_self.push(name.clone());
                    return Err(ConstEvalError::CyclicConstDef {
                        chain: chain_with_self,
                        span: expr.span,
                    });
                }
                for item in &self.program.items {
                    if let Item::ConstDecl(c) = item {
                        if c.name == *name {
                            // Evaluate the const's value against the
                            // surrounding context's target type rather
                            // than the const's own declared type so
                            // `const TEN: i64 = 10` used in an Array
                            // size position (target = usize) flows as
                            // Usize(10), not I64(10) — preventing a
                            // spurious cross-width mismatch in the
                            // surrounding binary op (`TEN + 1`). The
                            // const's declared-type vs use-site
                            // compatibility is enforced by the regular
                            // typechecker elsewhere; here we just
                            // produce the value at the use site's
                            // width.
                            chain.push(name.clone());
                            let res = self.eval_const_expr_with_chain(&c.value, target_ty, chain);
                            chain.pop();
                            return res;
                        }
                    }
                }
                Err(ConstEvalError::UndefinedConst {
                    name: name.clone(),
                    span: expr.span,
                })
            }
            ExprKind::Path { segments, .. } if segments.len() == 2 => {
                let enum_name = &segments[0];
                let variant_name = &segments[1];
                if let Some(info) = self.env.enums.get(enum_name) {
                    for (discriminant, (vname, vkind)) in info.variants.iter().enumerate() {
                        if vname == variant_name {
                            if !matches!(vkind, VariantTypeInfo::Unit) {
                                return Err(ConstEvalError::NonConstShape(expr.span));
                            }
                            return Ok(ConstValue::EnumVariant {
                                enum_name: enum_name.clone(),
                                variant_name: variant_name.clone(),
                                discriminant: discriminant as i64,
                            });
                        }
                    }
                }
                Err(ConstEvalError::UndefinedConst {
                    name: format!("{}.{}", enum_name, variant_name),
                    span: expr.span,
                })
            }
            ExprKind::Unary { op, operand } => {
                // A negated literal is one literal: `-128` fits `i8` though
                // `128` does not (B-2026-11-06-20).
                if let (UnaryOp::Neg, ExprKind::Integer(n, sfx)) = (op, &operand.kind) {
                    if *n > 0 {
                        let mut lit = (**operand).clone();
                        lit.kind = ExprKind::Integer(-*n, *sfx);
                        lit.span = expr.span;
                        return self.eval_const_expr_with_chain(&lit, target_ty, chain);
                    }
                }
                let val = self.eval_const_expr_with_chain(operand, target_ty, chain)?;
                apply_unary(op.clone(), val, &expr.span)
            }
            ExprKind::Binary { op, left, right } => {
                let operand_target = match op {
                    BinOp::And | BinOp::Or => Type::Bool,
                    BinOp::Eq
                    | BinOp::NotEq
                    | BinOp::Lt
                    | BinOp::LtEq
                    | BinOp::Gt
                    | BinOp::GtEq => {
                        infer_operand_target_ty(left, right).unwrap_or(Type::Int(IntSize::I64))
                    }
                    _ => target_ty.clone(),
                };
                // Short-circuit at evaluator level for And/Or so
                // `false && (1 / 0 == 1)` doesn't fire DivByZero.
                if matches!(op, BinOp::And | BinOp::Or) {
                    let lhs = self.eval_const_expr_with_chain(left, &operand_target, chain)?;
                    match (&lhs, op) {
                        (ConstValue::Bool(false), BinOp::And) => {
                            return Ok(ConstValue::Bool(false))
                        }
                        (ConstValue::Bool(true), BinOp::Or) => return Ok(ConstValue::Bool(true)),
                        (ConstValue::Bool(_), _) => {}
                        _ => {
                            return Err(ConstEvalError::LogicalOnNonBool {
                                ty: const_value_type(&lhs),
                                op: op.clone(),
                                span: left.span,
                            });
                        }
                    }
                    let rhs = self.eval_const_expr_with_chain(right, &operand_target, chain)?;
                    return apply_binary(op.clone(), lhs, rhs, &expr.span);
                }
                let lhs = self.eval_const_expr_with_chain(left, &operand_target, chain)?;
                let rhs = self.eval_const_expr_with_chain(right, &operand_target, chain)?;
                apply_binary(op.clone(), lhs, rhs, &expr.span)
            }
            _ => Err(ConstEvalError::NonConstShape(expr.span)),
        }
    }

    /// Returns true if `expr` contains a bare `Identifier` node with exactly
    /// `name`. Used to detect cross-parameter references in default values.
    pub(super) fn expr_references_name(expr: &Expr, name: &str) -> bool {
        match &expr.kind {
            ExprKind::Identifier(n) => n == name,
            ExprKind::Unary { operand: inner, .. } => Self::expr_references_name(inner, name),
            ExprKind::Binary { left, right, .. } => {
                Self::expr_references_name(left, name) || Self::expr_references_name(right, name)
            }
            ExprKind::Tuple(elems) | ExprKind::ArrayLiteral(elems) => {
                elems.iter().any(|e| Self::expr_references_name(e, name))
            }
            _ => false,
        }
    }

    /// Per-position "is this param a borrow slot?" lookup for the
    /// `Call` arm of the once-callability walker. Returns
    /// `Some(Vec<bool>)` where each `true` means "borrow position
    /// (`ref T` / `mut ref T` / `mut Slice[T]`), so the arg is read,
    /// not consumed". `None` when the callee's signature is unknown
    /// (function-pointer call, type-param method, builtin without an
    /// `env.functions` entry) — the caller falls back to per-arg
    /// defaults (Consuming). Mirrors `ownership::param_modes_from_signature`
    /// without depending on it, by reading directly from `self.env`.
    /// D5 (core-semantics §4.1): which parameters of the user function or
    /// method `key` (`name` or `Type.method`) are written `own`. `None` when
    /// D5 is off, or for a callee with no declaration in this program; a bare
    /// parameter is then read as before. Under the strict check the bare ones
    /// were already rewritten to `ref T` before resolution
    /// ([`crate::d5_params`]), so this matters to the MIR pipeline. The
    /// legacy backends take a bare parameter by value and are not asked.
    pub(super) fn d5_own_params(&self, key: &str) -> Option<Vec<bool>> {
        if !crate::d5_params::on()
            || !(self.cli_lint_overrides.strict_core || self.library_methods_from_source)
        {
            return None;
        }
        self.declared_params_map(key, |p| p.is_own)
    }

    /// Which parameters of the user function or method `key` take a function
    /// value BORROWED: a bare, non-`escaping` parameter. A function-typed
    /// parameter is non-escaping by default (core semantics §9.3) and a bare
    /// one is a shared borrow (§9.6), so an argument handed to it is lent, not
    /// moved, and the MIR passes it that way (`fn_arg`'s borrow flag). The
    /// call-argument move check reads this beside the parameter's type, which
    /// is a function type for exactly these positions (B-2026-11-05-39).
    /// Empty when D5 or the strict check is off, or for a callee this program
    /// does not declare.
    pub(super) fn d5_borrowed_fn_params(&self, key: &str) -> Vec<bool> {
        if !crate::d5_params::on() || !self.cli_lint_overrides.strict_core {
            return Vec::new();
        }
        let esc = &self.program.escaping_fn_types;
        self.declared_params_map(key, |p| {
            !p.is_own && !esc.contains(&SpanKey::from_span(&p.ty.span))
        })
        .unwrap_or_default()
    }

    /// Which declared parameters of the user function or method `key` are
    /// written `MutFn(...)` (B-2026-11-27-69).
    pub(super) fn mut_fn_params(&self, key: &str) -> Vec<bool> {
        let spelled = &self.program.mut_fn_types;
        self.declared_params_map(key, |p| {
            matches!(p.ty.kind, TypeKind::FnType { is_once: false, .. })
                && spelled.contains(&SpanKey::from_span(&p.ty.span))
        })
        .unwrap_or_default()
    }

    /// `per(param)` for each declared parameter of the user function or
    /// method `key` (`name` or `Type.method`), or `None` when this program
    /// declares no such callee.
    fn declared_params_map(&self, key: &str, per: impl Fn(&Param) -> bool) -> Option<Vec<bool>> {
        let own = |ps: &[Param]| ps.iter().map(&per).collect::<Vec<_>>();
        let (target, method) = match key.split_once('.') {
            Some((t, m)) => (Some(t), m),
            None => (None, key),
        };
        for item in &self.program.items {
            match (item, target) {
                (Item::Function(f), None) if f.name == method => return Some(own(&f.params)),
                (Item::ImplBlock(imp), Some(t)) => {
                    let TypeKind::Path(p) = &imp.target_type.kind else {
                        continue;
                    };
                    if p.segments.last().map(String::as_str) != Some(t) {
                        continue;
                    }
                    for it in &imp.items {
                        if let ImplItem::Method(m) = it {
                            if m.name == method {
                                return Some(own(&m.params));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        None
    }

    pub(super) fn callee_borrow_positions(&self, callee: &Expr) -> Option<Vec<bool>> {
        let key = match &callee.kind {
            ExprKind::Identifier(name) => name.clone(),
            ExprKind::Path { segments, .. } => segments.join("."),
            _ => return None,
        };
        if let Some(sig) = self.env.functions.get(&key) {
            let own = self.d5_own_params(&key);
            return Some(
                sig.params
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        Self::is_borrow_param_type(t)
                            || own.as_ref().is_some_and(|o| o.get(i) == Some(&false))
                    })
                    .collect(),
            );
        }
        if let Some((target, method)) = key.split_once('.') {
            for imp in &self.env.impls {
                // No call-site args context here — borrow-position lookup
                // works off the syntactic `Type.method` key. Conservative
                // post-Theme-4: only generic-on-name impls participate;
                // specialized impls would need an args-aware lookup that
                // this site doesn't carry. Slice-scope deviation (no
                // currently-realistic specialized-impl case for borrow
                // positions).
                if imp.target_type == target && imp.target_args.is_empty() {
                    if let Some(sig) = imp.methods.get(method) {
                        return Some(sig.params.iter().map(Self::is_borrow_param_type).collect());
                    }
                }
            }
        }
        // The print family and `dbg` are intrinsics with no declared
        // signature; printing reads its argument (design.md § Display), as
        // the ownership pass's `collect_callee_param_modes` already says. A
        // closure that prints a capture is an `Fn` (B-2026-11-04-65).
        if matches!(
            key.as_str(),
            "print" | "println" | "eprint" | "eprintln" | "dbg"
        ) {
            return Some(vec![true]);
        }
        None
    }

    /// B-2026-08-14-37 — BOTH slice mutabilities are borrow positions. Only
    /// `mutable: true` was listed, so a closure that passed a captured
    /// container to a read-only `Slice[T]` formal was judged to CONSUME the
    /// capture and became once-callable. That is the harder half of the row:
    /// a spurious move is a warning, but a spuriously-once closure routed
    /// into an `Fn(...)` slot is a hard `E_ONCE_FN_INTO_FN_SLOT` ERROR whose
    /// suggestions (clone the container, or widen the slot to `OnceFn`) are
    /// both wrong for a callee that only reads.
    pub(super) fn is_borrow_param_type(t: &Type) -> bool {
        matches!(t, Type::Ref(_) | Type::MutRef(_) | Type::Slice { .. })
    }

    /// Whether `ty` is the unit type for entry-point purposes — the `()`
    /// spelling (`Type::Unit`) or the bare `Unit` identifier spelling
    /// (`Type::Named { name: "Unit" }`), per the Slice C note that "`Unit`
    /// spelled `Unit` must count as `()`".
    fn is_entry_unit(ty: &Type) -> bool {
        matches!(ty, Type::Unit)
            || matches!(ty, Type::Named { name, args } if name == "Unit" && args.is_empty())
    }

    /// The rest of design.md § Entry Point's first sentence — "`main()` ...
    /// is never `pub`, takes no parameters" — plus no type parameters,
    /// since the entry point is called with none and nothing could
    /// instantiate them. Emits `E_MAIN_SIGNATURE` (B-2026-09-20-59). Before
    /// this check none of the three was enforced: a parameter ran unbound
    /// (and its read reached an `unreachable!()` in the interpreter), a
    /// `pub main` ran, and a generic `main` ran under `--interp` but failed
    /// at JIT symbol lookup and at link.
    fn check_main_entry_signature(&mut self, f: &Function) {
        if f.is_pub {
            self.type_error(
                "error[E_MAIN_SIGNATURE]: `main()` is never `pub` (design.md § \
                 Entry Point). help: remove `pub`; `main`'s effects are inferred \
                 like any other private function's"
                    .to_string(),
                f.span,
                TypeErrorKind::MainSignature,
            );
        }
        if let Some(gp) = &f.generic_params {
            if !gp.params.is_empty() || !gp.effect_params.is_empty() {
                self.type_error(
                    "error[E_MAIN_SIGNATURE]: `main()` cannot be generic — the \
                     program entry point is called with no type arguments, so \
                     nothing could instantiate its parameters (design.md § Entry \
                     Point)"
                        .to_string(),
                    gp.span,
                    TypeErrorKind::MainSignature,
                );
            }
        }
        if let Some(first) = f.params.first() {
            self.type_error(
                "error[E_MAIN_SIGNATURE]: `main()` takes no parameters (design.md \
                 § The `main` function and exit codes). help: read command-line arguments with \
                 `env.args()`"
                    .to_string(),
                first.span,
                TypeErrorKind::MainSignature,
            );
        }
    }

    /// Phase-8 entry-point contract Slice C (design.md § Entry Point): the
    /// program's `main()` must return exactly one of `()` / `Unit`,
    /// `Result[(), E]` with `E: Display`, or `ExitCode`. Emits
    /// `E_MAIN_RETURN_TYPE` for any other shape and `E_MAIN_ERR_NOT_DISPLAY`
    /// for a conforming `Result` whose error type lacks `Display` (the
    /// runtime renders `Err(e)` as `Error: {e}` via that `Display`).
    fn check_main_entry_return_type(&mut self, return_type: &Type, f: &Function) {
        // Anchor diagnostics at the return-type annotation when present,
        // else at the function signature.
        let span = f
            .return_type
            .as_ref()
            .map(|t| t.span)
            .unwrap_or_else(|| f.span);

        // A return type that already carries an error elsewhere (e.g. an
        // undefined error-type name the resolver already flagged) must not
        // pile a second diagnostic on the same signature.
        if matches!(return_type, Type::Error) {
            return;
        }

        // `()` / `Unit`.
        if Self::is_entry_unit(return_type) {
            return;
        }
        // `ExitCode`.
        if matches!(return_type, Type::Named { name, args } if name == "ExitCode" && args.is_empty())
        {
            return;
        }
        // `Result[(), E]` — Ok arm must be unit; E must be `Display`.
        if let Type::Named { name, args } = return_type {
            if name == "Result" && args.len() == 2 && Self::is_entry_unit(&args[0]) {
                let err_ty = &args[1];
                // Don't double-report when the error type is itself an
                // already-flagged error.
                if !matches!(err_ty, Type::Error) && !self.type_supports_display(err_ty) {
                    let err_name = match err_ty {
                        Type::Named { name, .. } => name.clone(),
                        other => format!("{other:?}"),
                    };
                    self.type_error(
                        format!(
                            "error[E_MAIN_ERR_NOT_DISPLAY]: `main()` returns \
                             `Result[(), {err_name}]`, but `{err_name}` does not \
                             implement `Display` — the runtime prints a returned \
                             `Err(e)` as `Error: {{e}}` using its `Display` impl. \
                             help: add `#[derive(Display)]` to `{err_name}` (or \
                             write `impl Display for {err_name}`)"
                        ),
                        span,
                        TypeErrorKind::MainErrNotDisplay,
                    );
                }
                return;
            }
        }

        // Anything else is not a legal entry-point return type.
        self.type_error(
            "error[E_MAIN_RETURN_TYPE]: `main()` must return `()`, \
             `Result[(), E]` (with `E: Display`), or `ExitCode` \
             (design.md § The `main` function and exit codes)"
                .to_string(),
            span,
            TypeErrorKind::MainReturnType,
        );
    }

    /// Is `t` the abstract `Self` type, in either spelling it can take after
    /// lowering — `TypeParam("Self")` (when "Self" is an in-scope generic
    /// name) or the bare `Named { name: "Self", args: [] }` a `Self` type
    /// annotation lowers to?
    pub(super) fn is_self_type(t: &Type) -> bool {
        matches!(t, Type::TypeParam(n) if n == "Self")
            || matches!(t, Type::Named { name, args } if name == "Self" && args.is_empty())
    }

    /// Replace every `Self` leaf in `ty` with the concrete impl-target type
    /// `concrete`, recursing through the compound-type forms that can appear
    /// in a return position (`Option[Self]`, `Vec[Self]`, `(Self, Self)`,
    /// `ref Self`, `fn() -> Self`, …). Used to resolve a method's `-> Self`
    /// return type against the body's concrete tail expression. Exotic
    /// nestings not enumerated here pass through unchanged — the transform
    /// only ever *adds* resolution, so an unhandled shape degrades to the
    /// prior "leave `Self` abstract" behavior rather than miscompiling.
    /// A type annotation inside a method body. `Self` and `Self.Item` name
    /// the impl target and its binding there, as they do in the signature;
    /// a trait's default body (spliced into each impl) needs this to agree
    /// with the impl's own `next()`.
    pub(super) fn lower_body_type_expr(
        &mut self,
        ty_expr: &crate::ast::TypeExpr,
        scope: &[String],
    ) -> Type {
        // On the MIR pipeline the enclosing item's type parameters are in
        // scope, so `let out: Set[T]` names the parameter even where the
        // program declares a type `T` of its own; the appended library
        // source is generic over names a program may use.
        let declared = if self.library_methods_from_source {
            let mut scope = scope.to_vec();
            if let Some(frame) = self
                .node_generic_frames
                .get(self.current_generic_frame as usize)
            {
                scope.extend(frame.iter().cloned());
            }
            self.lower_type_expr(ty_expr, &scope)
        } else {
            self.lower_type_expr(ty_expr, scope)
        };
        match self.current_self_type.clone() {
            Some(st) if !Self::is_self_type(&st) => {
                self.resolve_assoc_projections(&Self::resolve_self_in_type(declared, &st))
            }
            _ => declared,
        }
    }

    pub(super) fn resolve_self_in_type(ty: Type, concrete: &Type) -> Type {
        if Self::is_self_type(&ty) {
            return concrete.clone();
        }
        let rec = |t: Type| Self::resolve_self_in_type(t, concrete);
        match ty {
            Type::Named { name, args } => Type::Named {
                name,
                args: args.into_iter().map(rec).collect(),
            },
            Type::Tuple(elems) => Type::Tuple(elems.into_iter().map(rec).collect()),
            Type::Slice { element, mutable } => Type::Slice {
                element: Box::new(rec(*element)),
                mutable,
            },
            Type::Array { element, size } => Type::Array {
                element: Box::new(rec(*element)),
                size,
            },
            Type::Ref(inner) => Type::Ref(Box::new(rec(*inner))),
            Type::MutRef(inner) => Type::MutRef(Box::new(rec(*inner))),
            Type::Weak(inner) => Type::Weak(Box::new(rec(*inner))),
            Type::Rc(inner) => Type::Rc(Box::new(rec(*inner))),
            Type::Arc(inner) => Type::Arc(Box::new(rec(*inner))),
            Type::Pointer { is_mut, inner } => Type::Pointer {
                is_mut,
                inner: Box::new(rec(*inner)),
            },
            Type::Function {
                params,
                return_type,
                cross_task,
            } => Type::Function {
                cross_task: crate::typechecker::types::CrossTaskMark(cross_task.0, cross_task.1),
                params: params.into_iter().map(rec).collect(),
                return_type: Box::new(rec(*return_type)),
            },
            Type::OnceFunction {
                params,
                return_type,
                cross_task,
            } => Type::OnceFunction {
                cross_task: crate::typechecker::types::CrossTaskMark(cross_task.0, cross_task.1),
                params: params.into_iter().map(rec).collect(),
                return_type: Box::new(rec(*return_type)),
            },
            // `Self.Item` names the impl's own associated type: the
            // projection's base becomes the impl target, and the caller's
            // `resolve_assoc_projections` reads the impl's binding.
            Type::AssocProjection {
                param,
                assoc,
                args,
                receiver_args,
                trait_name,
            } => match concrete {
                Type::Named {
                    name,
                    args: target_args,
                } if param == "Self" => Type::AssocProjection {
                    param: name.clone(),
                    assoc,
                    args: args.into_iter().map(rec).collect(),
                    receiver_args: target_args.clone(),
                    trait_name: trait_name.clone(),
                },
                _ => Type::AssocProjection {
                    param,
                    assoc,
                    args: args.into_iter().map(rec).collect(),
                    receiver_args: receiver_args.into_iter().map(rec).collect(),
                    trait_name,
                },
            },
            other => other,
        }
    }

    /// Collect the names in `generics` that appear in a SHAPE position
    /// (`[D]` / `[...S]`) anywhere inside `ty` — the dim params a body-level
    /// annotation must resolve (B-2026-07-13-5 leg B). Recursive walk over the
    /// annotation-nesting `TypeKind`s; `GenericArg::Shape` dims are the only
    /// shape carriers. A type param is never collected (it sits in a
    /// `GenericArg::Type` position, not a shape one), so its `Named` body
    /// spelling is preserved and the Named-vs-TypeParam trap is avoided.
    fn collect_shape_dim_generic_names(ty: &TypeExpr, generics: &[String], out: &mut Vec<String>) {
        fn note(name: &str, generics: &[String], out: &mut Vec<String>) {
            if generics.iter().any(|g| g == name) && !out.iter().any(|o| o == name) {
                out.push(name.to_string());
            }
        }
        if let TypeKind::Path(p) = &ty.kind {
            if let Some(args) = &p.generic_args {
                for arg in args {
                    match arg {
                        GenericArg::Type(t) => {
                            Self::collect_shape_dim_generic_names(t, generics, out)
                        }
                        GenericArg::Shape(shape) => {
                            for dim in &shape.dims {
                                match dim {
                                    ShapeDim::Const(e) => {
                                        if let ExprKind::Identifier(n) = &e.kind {
                                            note(n, generics, out);
                                        }
                                    }
                                    ShapeDim::Splice { name, .. } => note(name, generics, out),
                                    ShapeDim::Dynamic { .. } => {}
                                }
                            }
                        }
                        GenericArg::Const(_) => {}
                    }
                }
            }
        }
        match &ty.kind {
            TypeKind::Tuple(ts) => {
                for t in ts {
                    Self::collect_shape_dim_generic_names(t, generics, out);
                }
            }
            TypeKind::Array { element, .. }
            | TypeKind::Pointer { inner: element, .. }
            | TypeKind::Ref(element)
            | TypeKind::MutRef(element)
            | TypeKind::MutSlice(element)
            | TypeKind::Weak(element) => {
                Self::collect_shape_dim_generic_names(element, generics, out)
            }
            _ => {}
        }
    }

    /// Typecheck each `writes(R[k])` partition key in an effect clause against
    /// the type `effect resource R[key: T];` declared for it. B-2026-08-18-50.
    ///
    /// SILENT WHEN THE RESOURCE DECLARES NO KEY, which is deliberate and is the
    /// whole compatibility story. Until the declaration form parsed
    /// (B-2026-08-18-41) every parameterized program in the corpus declared its
    /// resource BARE and used it keyed, because that was the only spelling that
    /// worked — so making a keyed use of an unparameterized resource an error
    /// would break every one of them. That direction needs a migration, not a
    /// rider on this check; only the type MISMATCH is reported here, and a
    /// mismatch is unreachable for a resource that declares no type.
    ///
    /// A WRONG KEY IS NEVER A WRONG ANSWER TODAY, which is why this is a
    /// diagnostic rather than a soundness fix: `apply_parameterized_keys`
    /// records a conflict key only for a compile-time literal and leaves
    /// everything else `None` = unproven = conservatively conflicting, so an
    /// ill-typed key degrades to the safe side. What it costs is silence — a
    /// partition keyed on the wrong variable serializes more than the author
    /// intended and nothing says so.
    fn check_effect_partition_keys(&mut self, effects: Option<&EffectList>, gp: &[String]) {
        let Some(list) = effects else {
            return;
        };
        for item in &list.items {
            let EffectItem::Verb(verb) = item else {
                continue;
            };
            for res in &verb.resources {
                let Some(key_expr) = &res.param else {
                    continue;
                };
                // The resource is named by its last path segment, matching how
                // `apply_parameterized_keys` joins and compares them.
                let Some(name) = res.path.last() else {
                    continue;
                };
                let Some(declared_te) = self.resource_key_types.get(name).cloned() else {
                    continue;
                };
                let declared = self.lower_type_expr(&declared_te, gp);
                let actual = self.infer_expr(key_expr);
                // `Type::Error` means the key expression already produced its
                // own diagnostic; a second one about the key would name a type
                // the author never wrote.
                if matches!(actual, Type::Error)
                    || crate::typechecker::types::types_compatible(&actual, &declared)
                {
                    continue;
                }
                let (want, got) = (
                    crate::typechecker::types::type_display(&declared),
                    crate::typechecker::types::type_display(&actual),
                );
                self.type_error(
                    format!(
                        "partition key for `{name}` has type '{got}', but \
                         `effect resource {name}[...]` declares its key as '{want}'"
                    ),
                    key_expr.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
    }

    /// v2 core §5: a reference points into something the caller lent, so a
    /// function declared `-> ref T` cannot return a value it makes (a
    /// struct, tuple or array literal, or a literal). Return the value
    /// itself: `-> T`.
    fn check_core_fresh_ref_return(&mut self, f: &Function) {
        let (Some(ret), Some(tail)) = (&f.return_type, &f.body.final_expr) else {
            return;
        };
        let (TypeKind::Ref(inner) | TypeKind::MutRef(inner)) = &ret.kind else {
            return;
        };
        let fresh = matches!(
            tail.kind,
            ExprKind::StructLiteral { .. }
                | ExprKind::Tuple(_)
                | ExprKind::ArrayLiteral(_)
                | ExprKind::PrefixCollectionLiteral { .. }
                | ExprKind::RepeatLiteral { .. }
                | ExprKind::MapLiteral { .. }
                | ExprKind::Integer(..)
                | ExprKind::Float(..)
                | ExprKind::StringLit(_)
                | ExprKind::InterpolatedStringLit(_)
                | ExprKind::Bool(_)
                | ExprKind::CharLit(_)
        );
        if !fresh || inner.span.offset <= ret.span.offset {
            return;
        }
        // A value that itself holds a borrow (`struct Holder { r: ref
        // String }`) still points into the body's locals once the `ref` is
        // dropped, so the rewrite trades this error for a dangling-borrow one
        // (B-2026-11-16-291): explain it, and attach no machine fix.
        if self.type_expr_holds_borrow(inner) {
            self.type_error(
                format!(
                    "'{}' is declared to return a reference, but its body makes a new value: a \
                     reference points into something the caller lent (core semantics §5). \
                     Dropping the `ref` is not enough here, since the value holds a borrow \
                     itself: return owned data, or build the value from what a parameter lends",
                    f.name
                ),
                tail.span,
                TypeErrorKind::ReturnTypeMismatch,
            );
            return;
        }
        self.type_error_with_fix_it(
            format!(
                "'{}' is declared to return a reference, but its body makes a new value: a \
                 reference points into something the caller lent (core semantics §5). \
                 Return the value itself: drop the `ref`",
                f.name
            ),
            tail.span,
            TypeErrorKind::ReturnTypeMismatch,
            FixIt {
                span: Span {
                    offset: ret.span.offset,
                    length: inner.span.offset - ret.span.offset,
                    line: ret.span.line,
                    column: ret.span.column,
                },
                replacement: String::new(),
            },
        );
    }

    /// Whether a value of the written type holds a borrow: a `ref` /
    /// `mut ref` anywhere in it, through tuples, arrays, slices, type
    /// arguments and the fields of the structs it names.
    fn type_expr_holds_borrow(&self, t: &TypeExpr) -> bool {
        match &t.kind {
            TypeKind::Ref(_) | TypeKind::MutRef(_) => true,
            TypeKind::Tuple(ts) => ts.iter().any(|e| self.type_expr_holds_borrow(e)),
            TypeKind::Array { element, .. } => self.type_expr_holds_borrow(element),
            TypeKind::Path(p) => {
                let args = p.generic_args.as_deref().unwrap_or(&[]).iter().any(|a| {
                    matches!(a, crate::ast::GenericArg::Type(te) if self.type_expr_holds_borrow(te))
                });
                let mut seen = HashSet::new();
                args || p
                    .segments
                    .last()
                    .is_some_and(|n| self.named_type_holds_borrow(n, &mut seen))
            }
            _ => false,
        }
    }

    fn named_type_holds_borrow(&self, name: &str, seen: &mut HashSet<String>) -> bool {
        if !seen.insert(name.to_string()) {
            return false;
        }
        let Some(info) = self.env.structs.get(name) else {
            return false;
        };
        let fields: Vec<Type> = info.fields.iter().map(|(_, t, _)| t.clone()).collect();
        fields.iter().any(|t| self.type_holds_borrow(t, seen))
    }

    fn type_holds_borrow(&self, t: &Type, seen: &mut HashSet<String>) -> bool {
        match t {
            Type::Ref(_) | Type::MutRef(_) | Type::Slice { .. } => true,
            Type::Tuple(ts) => ts.iter().any(|e| self.type_holds_borrow(e, seen)),
            Type::Array { element, .. } => self.type_holds_borrow(element, seen),
            Type::Named { name, args } => {
                args.iter().any(|a| self.type_holds_borrow(a, seen))
                    || self.named_type_holds_borrow(name, seen)
            }
            _ => false,
        }
    }

    /// Whether every value `g` returns (its tail and each `return e`) is a
    /// struct literal whose type may cross tasks. Anything else is not known
    /// here, and reads as `false`.
    fn returned_values_cross_task(&self, g: &Function) -> bool {
        let crosses = |v: &Expr| match &v.kind {
            ExprKind::StructLiteral { path, .. } => path.last().is_some_and(|name| {
                crate::cross_task_safe::is_cross_task_safe_with(
                    &Type::Named {
                        name: name.clone(),
                        args: Vec::new(),
                    },
                    &self.env.structs,
                    &self.env.enums,
                )
                .is_ok()
            }),
            _ => false,
        };
        let mut seen = g.body.final_expr.is_some();
        let mut all = g.body.final_expr.as_deref().is_none_or(crosses);
        crate::span_visitor::for_each_expr_in_block(&g.body, &mut |e| {
            if let ExprKind::Return(Some(v)) = &e.kind {
                seen = true;
                all &= crosses(v);
            }
        });
        seen && all
    }

    fn check_function(
        &mut self,
        f: &Function,
        self_type: Option<&Type>,
        enclosing_generics: &[String],
    ) {
        // The function's own lint levels cover its signature, lowered
        // below before the body's frame is pushed: `#[allow(deprecated)]
        // fn mk() -> Old` (design.md §17 Lint levels; B-2026-11-19-20).
        self.lint_override_stack.push(f.lint_overrides.clone());
        self.local_scope = LocalTypeScope::new();
        self.warn_return_clause_on_fn(
            f.return_type.as_ref(),
            f.effects.as_ref(),
            f.stdlib_origin,
            &f.lint_overrides,
        );

        // Variance markers are a property of (stdlib) nominal type
        // declarations — never legal on function generic params
        // (design.md § Variance).
        self.reject_user_variance_markers(&f.generic_params, false);
        self.lint_self_rebinding(f);

        let mut gp = enclosing_generics.to_vec();
        gp.extend(Self::generic_param_names(&f.generic_params));
        let saved_core_key = self.current_fn_core_key.take();
        self.current_fn_core_key = match self_type {
            None => Some(f.name.clone()),
            Some(Type::Named { name, .. }) => Some(format!("{name}.{}", f.name)),
            Some(_) => None,
        };
        // v2 typed HIR: every node recorded inside this body places its
        // generic parameters by position in `gp`.
        let saved_generic_frame = self.current_generic_frame;
        self.current_generic_frame = self.node_generic_frames.len() as u32;
        self.node_generic_frames.push(gp.clone());

        // Save outer bounds, merge in function-level bounds. Restored after
        // the body is checked so sibling functions don't see this fn's
        // generics. `merge` semantics: function-level entries shadow outer
        // entries with the same name (innermost wins, mirroring scope).
        let saved_bounds = self.enclosing_bounds.clone();
        let saved_param_sites = self.enclosing_param_sites.clone();
        self.note_param_sites(&f.generic_params);
        for (name, bounds) in Self::collect_param_bounds(&f.generic_params, &f.where_clause) {
            self.enclosing_bounds.insert(name, bounds);
        }
        // The frame's `T.Output` traits, read once its bounds are merged.
        let projs = self.proj_traits(self.enclosing_bounds.iter().map(|(p, bs)| {
            (
                p,
                bs.iter().filter_map(|b| b.path.last().cloned()).collect(),
            )
        }));
        self.node_generic_frame_proj_traits.push(projs);
        let saved_assoc_eqs = self.enclosing_assoc_eqs.clone();
        self.enclosing_assoc_eqs
            .extend(self.collect_assoc_eqs(&f.where_clause));
        let saved_proj_bounds = self.enclosing_proj_bounds.clone();
        self.enclosing_proj_bounds
            .extend(Self::collect_proj_bounds(&f.where_clause));
        // A projection of a bounded parameter takes the bounds its trait
        // declares (`B.Hasher: Hasher` from `trait BuildHasher { type
        // Hasher: Hasher; }`) as well as a where clause's, so a method on a
        // `B.Hasher` value dispatches (B-2026-10-25-32).
        for (key, bounds) in self.declared_proj_bounds() {
            self.enclosing_proj_bounds
                .entry(key)
                .or_default()
                .extend(bounds);
        }

        // Collect the DIM params used in shape positions in the signature (and
        // any `const` / `...S` params) so body-level annotations can resolve
        // them — `let p: Tensor[f32, [D]]` (B-2026-07-13-5 leg B). Type params
        // are excluded (they keep the `Named` body spelling). Saved/restored
        // around the body like `enclosing_bounds`.
        let mut body_dim_scope: Vec<String> = Vec::new();
        if let Some(gps) = &f.generic_params {
            for p in &gps.params {
                if (p.is_const || p.is_variadic_shape) && gp.iter().any(|g| g == &p.name) {
                    body_dim_scope.push(p.name.clone());
                }
            }
        }
        for param in &f.params {
            Self::collect_shape_dim_generic_names(&param.ty, &gp, &mut body_dim_scope);
        }
        if let Some(ret) = &f.return_type {
            Self::collect_shape_dim_generic_names(ret, &gp, &mut body_dim_scope);
        }
        let saved_body_dim_scope =
            std::mem::replace(&mut self.current_body_dim_scope, body_dim_scope);
        // A `const` parameter is a value of its declared type in the body
        // (B-2026-11-06-14).
        let mut const_params: Vec<(String, Type)> = self.current_impl_const_params.clone();
        if let Some(gps) = &f.generic_params {
            for p in &gps.params {
                if let (true, Some(ct)) = (p.is_const, &p.const_type) {
                    const_params.push((p.name.clone(), self.lower_type_expr(ct, &gp)));
                }
            }
        }
        let saved_const_params = std::mem::replace(&mut self.current_fn_const_params, const_params);

        // Validate default parameter values
        self.validate_default_params(&f.params, &gp);

        // Validate and bind parameters
        for param in &f.params {
            let mut ty = self.lower_type_expr(&param.ty, &gp);
            // B-2026-09-28-73 — a `Self`-typed parameter names the impl
            // target exactly as `self` and a `-> Self` return do (both
            // resolved below), so `fn pick(self, o: Self) -> Self { o }`
            // checks. A trait default body keeps `Self` abstract.
            if let Some(st) = self_type {
                if !Self::is_self_type(st) {
                    ty = self.resolve_assoc_projections(&Self::resolve_self_in_type(ty, st));
                }
            }
            // `E_TYPE_VALUE_AT_RUNTIME` (substrate 2): a `Type` value is
            // first-class only at comptime, so a runtime function may not
            // declare a `Type` parameter. Legal only when the parameter is
            // `comptime`-prefixed (`comptime T: Type`) or the whole function
            // is a `comptime fn`. Spec: deferred.md § Comptime — Types as
            // first-class values.
            // A bare parameter borrows (D5), so its type is `ref Type`.
            let bare = match &ty {
                Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
                other => other,
            };
            if !param.is_comptime
                && !f.is_comptime
                && matches!(bare, Type::Named { name, args } if name == "Type" && args.is_empty())
            {
                self.type_error(
                    "error[E_TYPE_VALUE_AT_RUNTIME]: a runtime function may not take a `Type` \
                     parameter; `Type` values are first-class only at compile time — mark the \
                     parameter `comptime` or the function `comptime fn` (deferred.md § Comptime \
                     — Types as first-class values)"
                        .to_string(),
                    param.ty.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
            self.check_param_irrefutable(param, &ty);
            self.bind_pattern_types(&param.pattern, &ty);
            // An `own` parameter owns its value, as a `let` of a fresh value
            // does (B-2026-10-19-24).
            if param.is_own && matches!(param.pattern.kind, PatternKind::Binding(_)) {
                self.owned_let_bindings
                    .insert(SpanKey::from_span(&param.pattern.span));
            }
        }

        // B-2026-08-18-50 — the PARTITION KEY of every `writes(R[k])` in this
        // signature, checked against the type `R`'s declaration gave it.
        //
        // HERE, and not in the effect checker, because the key expression names
        // a FUNCTION PARAMETER (`fn update(id: i64) -> i64 with
        // writes(UserDB[id])`) and this is the first point where the parameters
        // are bound. Effect verification runs later, in a phase with no local
        // scope at all.
        self.check_effect_partition_keys(f.effects.as_ref(), &gp);

        // Validate inline bounds and where clause (merged — both apply). A
        // method's `where Self: Clone` names the receiver's type, in scope
        // wherever there is one: a trait's default body copied into an impl
        // carries its trait's clause (B-2026-11-17-97).
        if self_type.is_some() && !gp.iter().any(|p| p == "Self") {
            let mut with_self = gp.clone();
            with_self.push("Self".to_string());
            self.validate_all_bounds(&f.generic_params, &f.where_clause, &with_self);
        } else {
            self.validate_all_bounds(&f.generic_params, &f.where_clause, &gp);
        }

        // The type `Self` names in the body, with or without a receiver
        // (B-2026-11-18-40).
        self.fn_self_type = self_type.cloned();
        // Bind self
        if f.self_param.is_some() {
            if let Some(st) = self_type {
                self.local_scope.insert("self".to_string(), st.clone());
                self.current_self_type = Some(st.clone());
                self.current_self_borrowed =
                    matches!(f.self_param, Some(SelfParam::Ref | SelfParam::MutRef));
                self.fn_self_types.insert(
                    (self.current_impl_span, SpanKey::from_span(&f.span)),
                    (st.clone(), self.current_generic_frame),
                );
            }
        }

        let mut return_type = f
            .return_type
            .as_ref()
            .map(|t| self.lower_type_expr(t, &gp))
            .unwrap_or(Type::Unit);
        // Resolve `Self` in the declared return type to the concrete impl
        // target so the body's tail expression (which has the concrete type,
        // e.g. `W` / `u8`) checks against `-> Self`. Inside a concrete `impl`,
        // `Self` names the target type; `lower_type_expr` leaves the annotation
        // as `Type::Named { name: "Self" }` (and, when "Self" is an in-scope
        // generic name, `Type::TypeParam("Self")`), neither of which the body's
        // concrete tail type is assignable to — so `fn m(self) -> Self { W { .. } }`
        // otherwise fails with "expected 'Self', found 'W'". For a trait's
        // *default* body the passed `self_type` is itself the abstract
        // `TypeParam("Self")`, so we leave `Self` abstract there.
        if let Some(st) = self_type {
            if !Self::is_self_type(st) {
                return_type =
                    self.resolve_assoc_projections(&Self::resolve_self_in_type(return_type, st));
            }
        }
        self.current_return_type = Some(return_type.clone());
        self.fn_return_types.insert(
            (self.current_impl_span, SpanKey::from_span(&f.span)),
            (return_type.clone(), self.current_generic_frame),
        );

        // Return-position `impl Trait` single-witness pinning (design.md §
        // `impl Trait`: "one concrete return per monomorphization"). Arm the
        // per-function witness collector when the declared return is an
        // existential; the end-of-body `check_impl_trait_single_witness`
        // rejects a body that yields two or more distinct concrete witnesses.
        // Saved/restored so a nested item (impl method, trait default body)
        // doesn't leak its parent's collector.
        let saved_impl_trait = self.current_return_impl_trait.take();
        let saved_impl_trait_witnesses = std::mem::take(&mut self.return_impl_trait_witnesses);
        self.current_return_impl_trait = match &return_type {
            Type::Existential {
                origin, trait_name, ..
            } => Some((*origin, trait_name.clone())),
            _ => None,
        };

        // FE-2 — `GpuSafe` structural check. A `#[gpu]` function may use
        // only the GPU-compatible type subset; reject heap / RC types (and
        // aggregates containing them) in its parameter and return types.
        // Local-binding types are checked from the body walk below. See
        // `gpu_safe.rs` and design.md § GPU Subset Constraints.
        if f.is_gpu {
            self.check_gpu_safe_signature(f, &gp);
        }

        // Phase-8 entry-point contract Slice C: the top-level `fn main`
        // must return exactly `()` / `Unit`, `Result[(), E: Display]`, or
        // `ExitCode` (design.md § Entry Point). Gated on a free function
        // named `main` — `self_type` / `self_param` exclude methods named
        // `main`, which are not entry points.
        if f.name == "main" && self_type.is_none() && f.self_param.is_none() {
            self.check_main_entry_signature(f);
            self.check_main_entry_return_type(&return_type, f);
        }

        // Contract clauses (design.md § Contracts): `requires` / `ensures`
        // predicates must be `bool`; an `ensures(result) …` binding types
        // `result` as the function's return type. Checked with the params in
        // scope (`requires` references params; `ensures` references `result`
        // and non-consumed params).
        let self_consumed = matches!(f.self_param, Some(SelfParam::Owned));
        self.check_contract_clauses(&f.requires, &f.ensures, &return_type, self_consumed);

        // `#[non_exhaustive]` slice 4 — track the current function's
        // origin so struct-literal sites can detect the cross-package
        // case (stdlib-defined non-exhaustive struct constructed from
        // user-origin code). Save / restore so nested item walks
        // (impl methods, trait default bodies) propagate the inner
        // function's origin while their bodies are checked.
        let saved_fn_stdlib_origin = self.current_fn_stdlib_origin;
        self.current_fn_stdlib_origin = f.stdlib_origin;
        // A bound answered for one function is asked again for the next
        // (B-2026-12-03-86).
        self.env.clear_bound_cache();
        let saved_open_enums = self.open_enums_for_current_fn();

        // Lint-level slice 4b — push this function's lint overrides
        // as the innermost cascade frame. Popped on exit so sibling
        // / outer items don't inherit it. (The signature's frame, pushed on
        // entry, stays as this one.)
        self.check_deprecated_trait_uses(f.generic_params.as_ref(), f.where_clause.as_ref(), None);

        // `impl Trait` slice 4 — compute the capture set for every
        // return-position existential declared in this function's
        // signature. Done after lowering so we know which `impl Trait`
        // occurrences actually survived to the typed level; the AST
        // walk inspects the source `TypeExpr` directly because the
        // lowered `Type::Existential` carries only the trait surface,
        // not the structural shape needed to apply the elision rule.
        if let Some(ref ret_ty) = f.return_type {
            self.record_impl_trait_captures(ret_ty, f, &gp);
        }

        // Type-check body — thread the expected return type through so that
        // a `.into()` in tail position can resolve against it.
        //
        // A `comptime fn` body is a comptime context (substrate 2): `Type`
        // pseudovalues and the reflection API are legal inside it, so bump
        // `comptime_depth` for the body check.
        let comptime_fn = f.is_comptime;
        if comptime_fn {
            self.comptime_depth += 1;
        }
        // FE-3c — flag the body as a `#[gpu]` context so the closure-capture
        // hook rejects host-capturing closures. Saved/restored so a non-gpu
        // sibling item is unaffected.
        let saved_fn_is_gpu = self.current_fn_is_gpu;
        self.current_fn_is_gpu = f.is_gpu;
        // B-2026-08-08-2 — this function's `frozen` parameters, saved and
        // restored on the same terms as the flag above so a nested item walk
        // (an impl method, a trait default body) does not inherit them.
        let saved_iter_lets = std::mem::take(&mut self.iter_lets);
        let saved_str_lit_lets = std::mem::take(&mut self.str_lit_lets);
        let saved_list_lit_lets = std::mem::take(&mut self.list_lit_lets);
        let saved_open_collection_lets = std::mem::take(&mut self.open_collection_lets);
        let saved_d5_ref_fills = std::mem::take(&mut self.d5_ref_fills);
        let saved_str_list_lets = std::mem::take(&mut self.str_list_lets);
        let saved_literal_lets = std::mem::take(&mut self.literal_lets);
        let saved_closure_tail_lets = std::mem::take(&mut self.closure_tail_lets);
        let saved_literal_tuple_pushes = std::mem::take(&mut self.literal_tuple_pushes);
        let saved_literal_tuple_sources = std::mem::take(&mut self.literal_tuple_sources);
        let saved_literal_tuple_lets = std::mem::take(&mut self.literal_tuple_lets);
        let saved_read_only_slice_lets = std::mem::take(&mut self.read_only_slice_lets);
        let saved_frozen_lets = std::mem::take(&mut self.current_fn_frozen_lets);
        let saved_closure_lets = std::mem::take(&mut self.current_fn_closure_lets);
        let saved_range_lets = std::mem::take(&mut self.range_let_sources);
        let markers: rustc_hash::FxHashMap<String, Span> = f
            .params
            .iter()
            .filter_map(|p| Some((p, self.fn_marker_point(&p.ty)?)))
            .flat_map(|(p, at)| p.pattern.binding_names().into_iter().map(move |n| (n, at)))
            .collect();
        let saved_fn_markers = std::mem::replace(&mut self.current_fn_fn_markers, markers);
        let saved_frozen_params = std::mem::replace(
            &mut self.current_fn_frozen_params,
            f.params
                .iter()
                .filter(|p| p.is_frozen)
                .filter_map(|p| p.name().map(str::to_string))
                .collect(),
        );
        // B-2026-09-01-4 — this signature's BORROWED parameters, on the same
        // save/restore terms as the frozen set above and for the same reason.
        // `ref self` / `mut ref self` join under the name `self`, matching how
        // codegen's own `signature_ref_params` roots a projection chain.
        let saved_ref_params = std::mem::replace(&mut self.current_fn_ref_params, {
            let mut set: rustc_hash::FxHashSet<String> = f
                .params
                .iter()
                .filter(|p| matches!(&p.ty.kind, TypeKind::Ref(_) | TypeKind::MutRef(_)))
                .filter_map(|p| p.name().map(str::to_string))
                .collect();
            if matches!(f.self_param, Some(SelfParam::Ref) | Some(SelfParam::MutRef)) {
                set.insert("self".to_string());
            }
            set
        });
        let saved_mut_self = std::mem::replace(
            &mut self.current_fn_mut_self,
            matches!(f.self_param, Some(SelfParam::MutRef)),
        );
        let saved_fn_is_pub = std::mem::replace(&mut self.current_fn_is_pub, f.is_pub);
        let saved_d5_params = std::mem::replace(
            &mut self.current_fn_d5_params,
            if self.cli_lint_overrides.strict_core && crate::d5_params::on() {
                crate::d5_params::implied_borrows(f)
            } else {
                Default::default()
            },
        );
        let saved_body_offset =
            std::mem::replace(&mut self.current_fn_body_offset, f.body.span.offset);
        let errors_before_body = self.errors.len();
        let cursor_mark = self.d5_cursor_steps.len();
        let literal_mark = self.body_literal_vars.len();
        let open_cast_mark = self.open_number_casts.len();
        let bounds_mark = self.deferred_call_bounds.len();
        if f.body.final_expr.is_some() {
            if self.cli_lint_overrides.strict_core && !f.stdlib_origin {
                self.check_core_fresh_ref_return(f);
            }
            if let Some(tail) = &f.body.final_expr {
                self.note_str_list_result(tail);
            }
            self.check_block_against(&f.body, &return_type);
        } else {
            // B-2026-08-16-6 — a tail-less body must still satisfy the
            // declared return type. `infer_block` answers `Never` when the
            // statement walk diverged on every path (explicit `return`s, a
            // `loop`, a both-arms-return `if`/`match`, `panic`) and `Unit`
            // when control can fall off the end — and a body that can fall
            // off the end produces no value, so a non-Unit declaration is
            // unsatisfiable. Without this arm the declared type was never
            // reconciled at all on this path: `fn f() -> String { }` passed
            // check, the interpreter handed back `()` (rendering `[()]` for
            // a String-typed call), and the AOT binary printed nothing.
            // `ReturnTypeMismatch` keeps it soft for `karac run`'s lenient
            // script path, same as every other return mismatch.
            let body_ty = self.infer_block(&f.body);
            if body_ty == Type::Unit && !matches!(return_type, Type::Unit | Type::Error) {
                let span = f.return_type.as_ref().map(|rt| rt.span).unwrap_or(f.span);
                let message = format!(
                    "function '{}' declares return type '{}' but its body can complete \
                     without producing a value — end it with a tail expression, `return` \
                     on every path, or declare no return type",
                    f.name,
                    type_display(&return_type)
                );
                // `{ a + b; }` under `-> i64`: the last statement is an
                // expression of exactly the return type, so the one repair
                // is deleting its `;` (B-2026-11-07-43).
                match self.semicolon_ending_tail_of(f, &return_type) {
                    Some((semi, shown)) => self.type_error_with_fix_it(
                        format!(
                            "{message}. Here the last statement `{shown};` has type '{}': \
                             remove the `;` to return it",
                            type_display(&return_type)
                        ),
                        semi,
                        TypeErrorKind::ReturnTypeMismatch,
                        FixIt {
                            span: semi,
                            replacement: String::new(),
                        },
                    ),
                    None => self.type_error(message, span, TypeErrorKind::ReturnTypeMismatch),
                }
            }
        }
        self.solve_collect_items_before_defaults(bounds_mark);
        self.default_literal_vars(literal_mark);
        self.lint_open_number_casts(open_cast_mark);
        if self.cli_lint_overrides.strict_core && !f.stdlib_origin {
            self.check_unsolved_call_results(&f.body, &gp, errors_before_body);
        }
        self.offer_unit_main_result_fix(f, self_type.is_none());
        self.offer_iter_let_fixes();
        self.offer_for_into_iter_fixes(f);
        self.offer_let_ref_fixes(f);
        self.offer_ref_list_annotations(f, errors_before_body);
        self.offer_literal_list_index_annotations(f, errors_before_body);
        self.offer_d5_fill_owns(f, errors_before_body);
        self.settle_d5_cursor_steps(cursor_mark, errors_before_body);
        self.iter_lets = saved_iter_lets;
        self.explain_str_lit_lets();
        self.str_lit_lets = saved_str_lit_lets;
        self.explain_list_lit_lets();
        self.list_lit_lets = saved_list_lit_lets;
        self.open_collection_lets = saved_open_collection_lets;
        self.d5_ref_fills = saved_d5_ref_fills;
        self.str_list_lets = saved_str_list_lets;
        self.literal_lets = saved_literal_lets;
        self.closure_tail_lets = saved_closure_tail_lets;
        self.literal_tuple_pushes = saved_literal_tuple_pushes;
        self.literal_tuple_sources = saved_literal_tuple_sources;
        self.literal_tuple_lets = saved_literal_tuple_lets;
        self.read_only_slice_lets = saved_read_only_slice_lets;
        self.current_fn_is_gpu = saved_fn_is_gpu;
        self.current_fn_frozen_params = saved_frozen_params;
        self.current_fn_frozen_lets = saved_frozen_lets;
        self.current_fn_closure_lets = saved_closure_lets;
        self.range_let_sources = saved_range_lets;
        self.current_fn_fn_markers = saved_fn_markers;
        self.current_fn_ref_params = saved_ref_params;
        self.current_fn_d5_params = saved_d5_params;
        self.current_fn_body_offset = saved_body_offset;
        self.current_fn_is_pub = saved_fn_is_pub;
        self.current_fn_mut_self = saved_mut_self;
        if comptime_fn {
            self.comptime_depth -= 1;
        }

        // FE-2b — `GpuSafe` local-binding check. Now that the body is checked
        // (so `expr_types` carries each binding's value type), reject any
        // `let` binding in a `#[gpu]` function whose type is GPU-incompatible.
        // Complements the FE-2 signature check above and FE-4's effect gate.
        if f.is_gpu {
            self.check_gpu_safe_bindings(&f.body, &gp);
        }

        // Reject a return-position `impl Trait` whose body yielded 2+ distinct
        // concrete witnesses (must run while `current_return_impl_trait` is
        // still armed, before the restore below).
        self.check_impl_trait_single_witness();
        self.current_return_impl_trait = saved_impl_trait;
        self.return_impl_trait_witnesses = saved_impl_trait_witnesses;

        self.current_return_type = None;
        self.current_self_type = None;
        self.current_self_borrowed = false;
        self.fn_self_type = None;
        self.enclosing_bounds = saved_bounds;
        self.enclosing_param_sites = saved_param_sites;
        self.enclosing_assoc_eqs = saved_assoc_eqs;
        self.enclosing_proj_bounds = saved_proj_bounds;
        self.current_body_dim_scope = saved_body_dim_scope;
        self.current_fn_const_params = saved_const_params;
        self.current_fn_stdlib_origin = saved_fn_stdlib_origin;
        self.env.open_enums = saved_open_enums;
        self.current_generic_frame = saved_generic_frame;
        self.current_fn_core_key = saved_core_key;
        self.lint_override_stack.pop();
    }

    /// A `?` in `fn main()` returning `()`: the fix declares
    /// `-> Result[(), AnyError]` (design.md §10: an `Err` exits 1 printing
    /// it) and ends the body with `Ok(())`, attached to the first such `?`
    /// (B-2026-11-07-43).
    fn offer_unit_main_result_fix(&mut self, f: &Function, top_level: bool) {
        let questions = std::mem::take(&mut self.unit_main_questions);
        let Some((first, _)) = questions.first() else {
            return;
        };
        let first = *first;
        if f.name != "main" || !top_level || f.return_type.is_some() {
            return;
        }
        // The error `main` declares: `AnyError` when every error converts
        // to it, else the one error type every `?` shares. A `?` whose
        // operand cannot pass up as that (an `Option`, or an error of
        // another type that is no `Error`) becomes `.unwrap()`.
        let errs: Vec<&(Type, bool)> = questions.iter().filter_map(|(_, e)| e.as_ref()).collect();
        let declared = if errs.iter().all(|(_, to_any)| *to_any) {
            "AnyError".to_string()
        } else {
            let shown = type_display(&errs[0].0);
            if errs.iter().all(|(e, _)| type_display(e) == shown) {
                shown
            } else {
                "AnyError".to_string()
            }
        };
        let mut edits = Vec::new();
        for (span, err) in &questions {
            let passes = match err {
                Some((_, true)) => declared == "AnyError",
                Some((e, false)) => type_display(e) == declared,
                None => false,
            };
            if !passes {
                edits.push(crate::resolver::TextEdit {
                    offset: span.offset + span.length.saturating_sub(1),
                    length: 1,
                    replacement: ".unwrap()".to_string(),
                });
            }
        }
        let body = &f.body.span;
        if errs.is_empty() || edits.len() == questions.len() {
            // Nothing passes up: the `.unwrap()`s are the whole fix.
            self.error_fix_diffs
                .insert(SpanKey::from_span(&first), edits);
            return;
        }
        edits.insert(
            0,
            crate::resolver::TextEdit {
                offset: body.offset,
                length: 0,
                replacement: format!("-> Result[(), {declared}] "),
            },
        );
        match &f.body.final_expr {
            Some(tail) => {
                let sep = if tail.span.line == body.line {
                    " ".to_string()
                } else {
                    format!("\n{}", " ".repeat(tail.span.column.saturating_sub(1)))
                };
                edits.push(crate::resolver::TextEdit {
                    offset: tail.span.offset + tail.span.length,
                    length: 0,
                    replacement: format!(";{sep}Ok(())"),
                });
            }
            None => {
                let one_line = f.body.stmts.last().is_none_or(|s| s.span.line == body.line);
                let indent = f.span.column.saturating_sub(1);
                let replacement = if one_line {
                    "Ok(()) ".to_string()
                } else {
                    format!("    Ok(())\n{}", " ".repeat(indent))
                };
                edits.push(crate::resolver::TextEdit {
                    offset: body.offset + body.length.saturating_sub(1),
                    length: 0,
                    replacement,
                });
            }
        }
        // A bare `return` in `main` must now return the `Ok(())` too, or
        // the fixed program fails with "expected return value". One inside
        // a closure returns from the closure and stays (B-2026-11-09-67).
        let mut closures: Vec<(usize, usize)> = Vec::new();
        let mut returns: Vec<Span> = Vec::new();
        crate::span_visitor::for_each_expr_in_block(&f.body, &mut |e| match &e.kind {
            crate::ast::ExprKind::Closure { .. } => {
                closures.push((e.span.offset, e.span.offset + e.span.length))
            }
            crate::ast::ExprKind::Return(None) => returns.push(e.span),
            _ => {}
        });
        for r in returns {
            if closures
                .iter()
                .any(|&(lo, hi)| lo <= r.offset && r.offset < hi)
            {
                continue;
            }
            edits.push(crate::resolver::TextEdit {
                offset: r.offset + r.length,
                length: 0,
                replacement: " Ok(())".to_string(),
            });
        }
        self.error_fix_diffs
            .insert(SpanKey::from_span(&first), edits);
    }

    /// For a tail-less body: the `;` of its last statement, with the
    /// statement's text, when that statement is an expression of exactly
    /// `return_type`, so deleting the `;` returns it (B-2026-11-07-43).
    fn semicolon_ending_tail_of(&self, f: &Function, return_type: &Type) -> Option<(Span, String)> {
        let last = f.body.stmts.last()?;
        let StmtKind::Expr(e) = &last.kind else {
            return None;
        };
        let key = SpanKey::from_span(&e.span);
        let semi = *self.program.expr_stmt_semis.get(&key)?;
        let ty = self.resolved_now(self.expr_types.get(&key)?);
        if ty != *return_type || matches!(ty, Type::Error | Type::Never) {
            return None;
        }
        let text = crate::formatter::render_expr(e);
        let shown = if text.len() <= 40 && !text.contains('\n') {
            text
        } else {
            "..".to_string()
        };
        Some((semi, shown))
    }

    /// Whether `object` is a builtin `Vec` / `VecDeque` / `Set` / `Map` (or
    /// a sorted twin), looking through references.
    pub(super) fn core_receiver_is_builtin_collection(&self, object: &Expr) -> bool {
        let Some((mut t, _)) = self.node_types.get(&object.id).cloned() else {
            return false;
        };
        loop {
            t = super::inference::resolve_type_var_top(&t, &self.env.substitutions);
            match t {
                Type::Ref(inner) | Type::MutRef(inner) => t = *inner,
                _ => break,
            }
        }
        matches!(
            &t,
            Type::Named { name, .. }
                if matches!(
                    name.as_str(),
                    "Vec" | "VecDeque" | "Set" | "Map" | "SortedSet" | "SortedMap"
                )
        )
    }

    /// v2 core §3.7, checked per instantiation (the rule §5.8 gives views):
    /// a generic body that moves a `T` out of a borrowed place moves only
    /// when `T` is not `Copy`. Report it at each call that instantiates `T`
    /// with a non-`Copy` type, naming the body's line.
    /// B-2026-11-07-35: an `Atomic[T]` a generic body builds is judged at each
    /// call that instantiates `T`, against library/concurrency.md's five. A
    /// call from another generic body that passes its own parameter on makes
    /// that body's parameter atomic too, so the judgement reaches the call
    /// that names a type.
    pub(super) fn emit_atomic_instance_errors(
        &mut self,
        node_call_subs: &rustc_hash::FxHashMap<
            crate::ids::NodeId,
            rustc_hash::FxHashMap<String, Type>,
        >,
    ) {
        if self.atomic_generic_params.is_empty() {
            return;
        }
        let sites = self.core_call_sites.clone();
        let callee_of = |this: &Self, node: &crate::ids::NodeId, free: &Option<String>| {
            free.clone()
                .filter(|n| this.atomic_generic_params.contains_key(n))
                .or_else(|| this.node_method_callees.get(node).cloned())
        };
        // Carry a parameter through generic callers until nothing changes.
        loop {
            let mut added: Vec<(String, String, Span)> = Vec::new();
            for (node, span, free) in &sites {
                let Some(key) = callee_of(self, node, free) else {
                    continue;
                };
                let (Some(params), Some(subs), Some(caller)) = (
                    self.atomic_generic_params.get(&key),
                    node_call_subs.get(node),
                    self.call_site_callers.get(node),
                ) else {
                    continue;
                };
                for (param, _) in params {
                    if let Some(Type::TypeParam(q)) = subs.get(param) {
                        let known = self
                            .atomic_generic_params
                            .get(caller)
                            .is_some_and(|v| v.iter().any(|(p, _)| p == q));
                        if !known && !added.iter().any(|(c, p, _)| c == caller && p == q) {
                            added.push((caller.clone(), q.clone(), *span));
                        }
                    }
                }
            }
            if added.is_empty() {
                break;
            }
            for (caller, q, span) in added {
                self.atomic_generic_params
                    .entry(caller)
                    .or_default()
                    .push((q, span));
            }
        }
        let mut seen: HashSet<SpanKey> = HashSet::new();
        for (node, span, free) in &sites {
            let Some(key) = callee_of(self, node, free) else {
                continue;
            };
            let (Some(params), Some(subs)) = (
                self.atomic_generic_params.get(&key),
                node_call_subs.get(node),
            ) else {
                continue;
            };
            let found: Vec<(String, Type, Span)> = params
                .iter()
                .filter_map(|(p, body)| {
                    let arg = subs.get(p)?;
                    (!matches!(arg, Type::TypeParam(_) | Type::TypeVar(_) | Type::Error)
                        && super::expr_call::atomic_ineligible_inner_kind(arg).is_some())
                    .then(|| (p.clone(), arg.clone(), *body))
                })
                .collect();
            if let Some((param, arg, body)) = found.into_iter().next() {
                if !seen.insert(SpanKey::from_span(span)) {
                    continue;
                }
                let kind = super::expr_call::atomic_ineligible_inner_kind(&arg).unwrap_or("");
                self.type_error(
                    format!(
                        "Atomic[{arg}] is not a valid atomic type: this call instantiates \
                         `{param}` with `{arg}`, and `{key}` puts a `{param}` in an `Atomic` at line \
                         {}:{}; {kind} cannot be operated on atomically. An atomic holds `bool` \
                         or one of the integers `i32`, `i64`, `u32` and `u64` \
                         (library/concurrency.md § Atomics); to share other data across tasks \
                         use `Mutex[T]`, which can guard any type",
                        body.line,
                        body.column,
                        arg = super::types::type_display(&arg),
                    ),
                    *span,
                    TypeErrorKind::AtomicInvalidInnerType,
                );
            }
        }
    }

    /// B-2026-11-10-28: a `BufReader` or `BufWriter` a generic body builds
    /// over a bare type parameter is judged at each call that instantiates
    /// it (E0297), as [`Self::emit_atomic_instance_errors`] judges an
    /// `Atomic`: a generic caller that passes its own parameter on carries
    /// the requirement up to the call that names a type.
    pub(super) fn emit_buf_instance_errors(
        &mut self,
        node_call_subs: &rustc_hash::FxHashMap<
            crate::ids::NodeId,
            rustc_hash::FxHashMap<String, Type>,
        >,
    ) {
        if self.buf_generic_params.is_empty() {
            return;
        }
        let sites = self.core_call_sites.clone();
        let callee_of = |this: &Self, node: &crate::ids::NodeId, free: &Option<String>| {
            free.clone()
                .filter(|n| this.buf_generic_params.contains_key(n))
                .or_else(|| this.node_method_callees.get(node).cloned())
        };
        loop {
            let mut added: Vec<(String, String, Span, bool)> = Vec::new();
            for (node, span, free) in &sites {
                let Some(key) = callee_of(self, node, free) else {
                    continue;
                };
                let (Some(params), Some(subs), Some(caller)) = (
                    self.buf_generic_params.get(&key),
                    node_call_subs.get(node),
                    self.call_site_callers.get(node),
                ) else {
                    continue;
                };
                for (param, _, reader) in params {
                    if let Some(Type::TypeParam(q)) = subs.get(param) {
                        let known = self
                            .buf_generic_params
                            .get(caller)
                            .is_some_and(|v| v.iter().any(|(p, _, r)| p == q && r == reader));
                        if !known
                            && !added
                                .iter()
                                .any(|(c, p, _, r)| c == caller && p == q && r == reader)
                        {
                            added.push((caller.clone(), q.clone(), *span, *reader));
                        }
                    }
                }
            }
            if added.is_empty() {
                break;
            }
            for (caller, q, span, reader) in added {
                self.buf_generic_params
                    .entry(caller)
                    .or_default()
                    .push((q, span, reader));
            }
        }
        let mut seen: HashSet<SpanKey> = HashSet::new();
        for (node, span, free) in &sites {
            let Some(key) = callee_of(self, node, free) else {
                continue;
            };
            let (Some(params), Some(subs)) =
                (self.buf_generic_params.get(&key), node_call_subs.get(node))
            else {
                continue;
            };
            let found = params.iter().find_map(|(p, body, reader)| {
                let arg = subs.get(p)?;
                if matches!(arg, Type::TypeParam(_) | Type::TypeVar(_) | Type::Error) {
                    return None;
                }
                let msg = super::exprs::buf_source_refusal(arg, *reader)?;
                Some((p.clone(), arg.clone(), *body, msg))
            });
            if let Some((param, arg, body, msg)) = found {
                if !seen.insert(SpanKey::from_span(span)) {
                    continue;
                }
                self.type_error(
                    format!(
                        "{msg}: this call instantiates `{param}` with `{arg}`, and `{key}` \
                         buffers a `{param}` at line {}:{}",
                        body.line,
                        body.column,
                        arg = super::types::type_display(&arg),
                    ),
                    *span,
                    TypeErrorKind::BufferedIoInvalidSource,
                );
            }
        }
    }

    pub(super) fn emit_core_generic_move_errors(
        &mut self,
        node_call_subs: &rustc_hash::FxHashMap<
            crate::ids::NodeId,
            rustc_hash::FxHashMap<String, Type>,
        >,
    ) {
        if self.core_generic_moves.is_empty() {
            return;
        }
        let sites = std::mem::take(&mut self.core_call_sites);
        let mut seen: HashSet<(SpanKey, SpanKey)> = HashSet::new();
        for (node, span, free) in sites {
            let key = free
                .filter(|n| self.core_generic_moves.contains_key(n))
                .or_else(|| self.node_method_callees.get(&node).cloned());
            let Some(moves) = key.as_ref().and_then(|k| self.core_generic_moves.get(k)) else {
                continue;
            };
            let Some(subs) = node_call_subs.get(&node) else {
                continue;
            };
            let mut found = Vec::new();
            for (param, body_span) in moves {
                let Some(arg) = subs.get(param) else {
                    continue;
                };
                if matches!(
                    arg,
                    Type::TypeParam(_)
                        | Type::TypeVar(_)
                        | Type::Error
                        | Type::Never
                        | Type::Ref(_)
                        | Type::Function { .. }
                ) || self.is_copy_type_during_check(arg)
                    || self.copy_is_only_an_rc_retain(arg)
                {
                    continue;
                }
                if seen.insert((SpanKey::from_span(&span), SpanKey::from_span(body_span))) {
                    found.push((param.clone(), super::types::type_display(arg), *body_span));
                }
            }
            let callee = key.unwrap_or_default();
            for (param, arg, body_span) in found {
                self.type_lint_warning_with_fix(
                    format!(
                        "cannot move a non-`Copy` value out of a borrowed place: this call \
                         instantiates `{param}` with `{arg}`, which is not `Copy`, and \
                         `{callee}` moves a `{param}` out of a borrow at line {}:{} \
                         (core-semantics.md §3.7, checked per instantiation). Write \
                         `.clone()` there under a `{param}: Clone` bound, or return a \
                         reference",
                        body_span.line, body_span.column
                    ),
                    span,
                    TypeErrorKind::TypeMismatch,
                    "borrow_projection_copy",
                    None,
                );
            }
        }
    }

    /// Each `#[repr(...)]` argument on a struct or enum is one v1 has, for
    /// that kind of item (design.md § `#[repr]`: ABI layout): `C` and
    /// `transparent` on both, an integer type (`u8` .. `u64`, `i8` .. `i64`)
    /// on an enum only. `packed` and `align(N)` are deferred to the systems
    /// track and say so. B-2026-11-14-39: `#[repr(frob)]`, `#[repr(u128)]`
    /// on a struct, `packed` and `align(8)` all passed silently, so a layout
    /// the program asked for was quietly not the one it got.
    fn check_repr_arguments(&mut self, kind: &str, attributes: &[Attribute], span: &Span) {
        const INTS: &[&str] = &["u8", "u16", "u32", "u64", "i8", "i16", "i32", "i64"];
        for attr in attributes {
            if !attr.is_bare("repr") {
                continue;
            }
            for arg in &attr.args {
                let (name, call) = match arg.value.as_ref().map(|e| &e.kind) {
                    Some(ExprKind::Identifier(n)) => (n.clone(), false),
                    Some(ExprKind::Call { callee, .. }) => match &callee.kind {
                        ExprKind::Identifier(n) => (n.clone(), true),
                        _ => (String::new(), true),
                    },
                    _ => (String::new(), false),
                };
                let at = arg.value.as_ref().map_or(*span, |e| e.span);
                let message = match name.as_str() {
                    "C" | "transparent" if !call => continue,
                    n if INTS.contains(&n) && !call && kind == "enum" => continue,
                    "packed" | "align" => format!(
                        "error[E_REPR_DEFERRED]: `#[repr({name}{})]` is not in v1: `packed` and \
                         `align(N)` are deferred to the systems track (design.md § `#[repr]`: \
                         ABI layout). v1's forms are `C`, an integer type on an enum, and \
                         `transparent`",
                        if name == "align" { "(N)" } else { "" }
                    ),
                    n if INTS.contains(&n)
                        || n == "u128"
                        || n == "i128"
                        || n == "usize"
                        || n == "isize" =>
                    {
                        if kind == "enum" {
                            format!(
                                "error[E_REPR_UNKNOWN]: `#[repr({n})]` is not a discriminant \
                                 representation v1 has; an enum's is one of `u8`, `u16`, \
                                 `u32`, `u64`, `i8`, `i16`, `i32` or `i64` (design.md § \
                                 `#[repr]`: ABI layout)"
                            )
                        } else {
                            format!(
                                "error[E_REPR_INT_ON_STRUCT]: `#[repr({n})]` fixes an enum's \
                                 discriminant, and a {kind} has none; a {kind} takes \
                                 `#[repr(C)]` or `#[repr(transparent)]` (design.md § `#[repr]`: \
                                 ABI layout)"
                            )
                        }
                    }
                    _ => {
                        let shown = if name.is_empty() {
                            "this argument".to_string()
                        } else {
                            format!("`{name}`")
                        };
                        let article = if kind.starts_with(['a', 'e', 'i', 'o', 'u']) {
                            "an"
                        } else {
                            "a"
                        };
                        let ints = if kind == "enum" {
                            ", an integer type (`u8` .. `u64`, `i8` .. `i64`)"
                        } else {
                            ""
                        };
                        format!(
                            "error[E_REPR_UNKNOWN]: {shown} is not a `#[repr]` form; {article} {kind} \
                             takes `C`{ints} or `transparent` (design.md § `#[repr]`: ABI \
                             layout)"
                        )
                    }
                };
                self.type_error(message, at, TypeErrorKind::ReprArgumentInvalid);
            }
        }
    }

    // ── `#[repr(transparent)]` carrier-shape validation ──────────────────
    // design.md § `#[repr(transparent)]` for distinct-type FFI. The wrapper
    // must be a single-data-field newtype so its ABI shape IS its inner
    // field's. Each rule is a focused `E_REPR_TRANSPARENT_*` diagnostic.

    /// Shared prologue: `true` iff `#[repr(transparent)]` is active, emitting
    /// `E_REPR_TRANSPARENT_EXCLUSIVE` when it is combined with any other repr.
    /// When it returns `false`, the carrier-specific checks are skipped.
    fn repr_transparent_active(&mut self, attributes: &[Attribute], span: &Span) -> bool {
        let names = super::repr_arg_head_names(attributes);
        if !names.iter().any(|n| n == "transparent") {
            return false;
        }
        if names.iter().any(|n| n != "transparent") {
            self.type_error(
                "error[E_REPR_TRANSPARENT_EXCLUSIVE]: `#[repr(transparent)]` cannot be \
                 combined with any other `#[repr(...)]` (`C` / `packed` / `align(N)` / \
                 `intN`) — `transparent` IS the layout claim, so another repr would \
                 either contradict it or duplicate the inner type's claim"
                    .to_string(),
                *span,
                TypeErrorKind::ReprTransparentInvalid,
            );
        }
        true
    }

    /// A zero-sized, alignment-one companion field permitted next to the single
    /// data field of a `transparent` struct (design.md: `PhantomData[T]`, `()`,
    /// `[T; 0]`, an empty unit struct). Structural for the first three; the
    /// empty-unit-struct case consults `struct_info` for a zero-field struct.
    fn is_zero_sized_companion(&self, ty: &TypeExpr) -> bool {
        match &ty.kind {
            // `()` — the unit type (parsed as `TypeKind::Unit`; a zero-element
            // tuple also collapses here defensively).
            TypeKind::Unit => true,
            TypeKind::Tuple(elems) => elems.is_empty(),
            // A zero-length array `[T; 0]` (when represented as `TypeKind::Array`).
            TypeKind::Array { size, .. } => {
                matches!(&size.kind, ExprKind::Integer(0, _))
            }
            TypeKind::Path(p) => {
                let head = p.segments.last().map(|s| s.as_str()).unwrap_or("");
                // `PhantomData[T]` carries no bytes by convention.
                if head == "PhantomData" {
                    return true;
                }
                // `Array[T, N]` is zero-sized only at `N == 0`; its library
                // entry has no fields, so the unit-struct test below would
                // take every array as a companion.
                if let Some((_, size)) = Self::array_path_parts(p) {
                    return size == Some(0);
                }
                // An empty unit struct (`struct Empty {}`) — zero fields.
                self.env
                    .structs
                    .get(head)
                    .map(|info| info.fields.is_empty())
                    .unwrap_or(false)
            }
            _ => false,
        }
    }

    /// `Array[T, N]` written as a path: its element type and, when `N` is an
    /// integer literal, its length.
    fn array_path_parts(p: &PathExpr) -> Option<(Option<&TypeExpr>, Option<i128>)> {
        if p.segments.len() != 1 || p.segments[0] != "Array" {
            return None;
        }
        let args = p.generic_args.as_ref()?;
        let elem = match args.first() {
            Some(GenericArg::Type(t)) => Some(t),
            _ => None,
        };
        let size = match args.get(1) {
            Some(GenericArg::Const(e)) => match &e.kind {
                ExprKind::Integer(n, _) => Some(*n),
                _ => None,
            },
            _ => None,
        };
        Some((elem, size))
    }

    /// `true` when a value of `ty` is aligned to 1 byte, so a zero-sized field
    /// of it beside a transparent struct's data field leaves the layout alone
    /// (B-2026-11-19-55: `Array[u64, 0]` is zero-sized but 8-aligned, and the
    /// wrapper took its alignment). Conservative: a type it cannot see through
    /// (a type parameter, a pointer, a wide integer) is not alignment-one.
    fn is_alignment_one(&self, ty: &TypeExpr, depth: u32) -> bool {
        if depth > 16 {
            return false;
        }
        match &ty.kind {
            TypeKind::Unit => true,
            TypeKind::Tuple(elems) => elems.iter().all(|e| self.is_alignment_one(e, depth + 1)),
            TypeKind::Array { element, .. } => self.is_alignment_one(element, depth + 1),
            TypeKind::Path(p) => {
                let head = p.segments.last().map(|s| s.as_str()).unwrap_or("");
                if p.segments.len() == 1 && matches!(head, "u8" | "i8" | "bool") {
                    return true;
                }
                if head == "PhantomData" {
                    return true;
                }
                if let Some((elem, _)) = Self::array_path_parts(p) {
                    return elem.is_some_and(|e| self.is_alignment_one(e, depth + 1));
                }
                // A struct of alignment-one fields (an empty one included),
                // unless a repr raises it.
                match self.env.structs.get(head) {
                    Some(info) => info.fields.iter().all(|(_, fty, _)| {
                        matches!(
                            fty,
                            Type::Unit
                                | Type::Bool
                                | Type::UInt(UIntSize::U8)
                                | Type::Int(IntSize::I8)
                        )
                    }),
                    None => false,
                }
            }
            _ => false,
        }
    }

    /// `true` iff `ty` is a bare generic type parameter of the carrier (a
    /// single-segment path naming a `gp` entry, no generic args). Such an inner
    /// makes the wrapper's size depend on `T`; without a `Sized` bound (which
    /// Kāra has no surface for) the layout is indeterminate — the
    /// `E_REPR_TRANSPARENT_REQUIRES_SIZED` case.
    fn is_bare_type_param(ty: &TypeExpr, gp: &[String]) -> bool {
        if let TypeKind::Path(p) = &ty.kind {
            return p.generic_args.is_none()
                && p.segments.len() == 1
                && gp.iter().any(|g| g == &p.segments[0]);
        }
        false
    }

    fn check_repr_transparent_struct(&mut self, s: &StructDef, gp: &[String]) {
        if !self.repr_transparent_active(&s.attributes, &s.span) {
            return;
        }
        let data_fields: Vec<&StructField> = s
            .fields
            .iter()
            .filter(|f| !self.is_zero_sized_companion(&f.ty))
            .collect();
        match data_fields.len() {
            0 => self.type_error(
                "error[E_REPR_TRANSPARENT_REQUIRES_FIELD]: a `#[repr(transparent)]` \
                 struct must have exactly one non-zero-sized field whose layout becomes \
                 the whole struct's layout; this struct has none"
                    .to_string(),
                s.span,
                TypeErrorKind::ReprTransparentInvalid,
            ),
            1 => {
                for f in s.fields.iter() {
                    if self.is_zero_sized_companion(&f.ty) && !self.is_alignment_one(&f.ty, 0) {
                        self.type_error(
                            format!(
                                "error[E_REPR_TRANSPARENT_NEIGHBOUR_ALIGN]: the zero-sized field \
                                 '{}' of a `#[repr(transparent)]` struct is aligned above one \
                                 byte, which would raise the wrapper's alignment above its \
                                 data field's; a neighbour must have size zero and alignment \
                                 one, such as `()`, `PhantomData[T]` or `Array[u8, 0]`",
                                f.name
                            ),
                            f.span,
                            TypeErrorKind::ReprTransparentInvalid,
                        );
                    }
                }
                if Self::is_bare_type_param(&data_fields[0].ty, gp) {
                    self.type_error(
                        format!(
                            "error[E_REPR_TRANSPARENT_REQUIRES_SIZED]: the single field of a \
                             `#[repr(transparent)]` struct is the bare type parameter \
                             '{}', so the wrapper's size depends on it and its layout is \
                             indeterminate; wrap a concrete or `Sized`-known type instead",
                            data_fields[0].name
                        ),
                        data_fields[0].span,
                        TypeErrorKind::ReprTransparentInvalid,
                    );
                }
            }
            _ => self.type_error(
                "error[E_REPR_TRANSPARENT_REQUIRES_SINGLE_FIELD]: a `#[repr(transparent)]` \
                 struct may have at most one non-zero-sized field (the rest must be \
                 zero-sized, alignment-one companions like `PhantomData[T]` / `()` / \
                 `[T; 0]`); this struct has more than one data field"
                    .to_string(),
                s.span,
                TypeErrorKind::ReprTransparentInvalid,
            ),
        }
    }

    fn check_repr_transparent_enum(&mut self, e: &EnumDef) {
        if !self.repr_transparent_active(&e.attributes, &e.span) {
            return;
        }
        // No enum is a transparent carrier, whatever its shape (review ruling
        // 2026-11-25 on B-2026-11-25-12): a single-variant one-field enum used
        // to pass here and was then laid out with a tag, so its "field's
        // layout" was silently wrong. A `distinct type` is the newtype form.
        self.type_error(
            format!(
                "error[E_REPR_TRANSPARENT_ON_ENUM]: `#[repr(transparent)]` is for a \
                 single-field struct or a `distinct type`, not the enum `{0}`. For a \
                 newtype with its field's layout, write `distinct type {0} = <field type>`; \
                 for a tagged enum at the C boundary, use an integer repr such as \
                 `#[repr(u8)]`",
                e.name
            ),
            e.span,
            TypeErrorKind::ReprTransparentInvalid,
        );
    }

    /// The inclusive `[min, max]` value range of a `#[repr(intN)]` head name,
    /// or `None` when `name` is not an integer repr. `u64`'s true upper bound
    /// exceeds `i64::MAX`; since discriminants are folded to `i64`, its range is
    /// capped at `i64::MAX` (a `u64` literal that big cannot survive the `i64`
    /// literal parse anyway).
    fn int_repr_range(name: &str) -> Option<(i64, i64)> {
        Some(match name {
            "i8" => (i8::MIN as i64, i8::MAX as i64),
            "i16" => (i16::MIN as i64, i16::MAX as i64),
            "i32" => (i32::MIN as i64, i32::MAX as i64),
            "i64" => (i64::MIN, i64::MAX),
            "u8" => (0, u8::MAX as i64),
            "u16" => (0, u16::MAX as i64),
            "u32" => (0, u32::MAX as i64),
            "u64" => (0, i64::MAX),
            _ => return None,
        })
    }

    /// Fold an explicit-discriminant expression to an `i64` — the v1 const
    /// surface: integer literals, unary negation, `+`/`-`/`*`/`/`/`%` + bitwise
    /// / shift arithmetic over them, and **references to module-level integer
    /// constants** (an immutable `let` binding or a `const` decl, resolved
    /// through `consts`). Overflow, a non-integer reference, an unknown name, or
    /// a reference cycle yields `None` (reported as `E_NON_CONSTANT_DISCRIMINANT`
    /// at the call site). `visiting` is the in-progress reference chain, so a
    /// cyclic `let A = B; let B = A` alias folds to `None` rather than looping.
    fn fold_int_const<'e>(
        expr: &'e Expr,
        consts: &HashMap<&'e str, &'e Expr>,
        visiting: &mut Vec<&'e str>,
    ) -> Option<i64> {
        match &expr.kind {
            // Past i64 is out of the discriminant surface: `None`, reported
            // at the call site, not a panic (B-2026-10-18-2).
            ExprKind::Integer(v, _) => i64::try_from(*v).ok(),
            ExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => Self::fold_int_const(operand, consts, visiting)?.checked_neg(),
            ExprKind::Binary { op, left, right } => {
                let l = Self::fold_int_const(left, consts, visiting)?;
                let r = Self::fold_int_const(right, consts, visiting)?;
                match op {
                    BinOp::Add => l.checked_add(r),
                    BinOp::Sub => l.checked_sub(r),
                    BinOp::Mul => l.checked_mul(r),
                    BinOp::Div => l.checked_div(r),
                    BinOp::Mod => l.checked_rem(r),
                    BinOp::BitAnd => Some(l & r),
                    BinOp::BitOr => Some(l | r),
                    BinOp::BitXor => Some(l ^ r),
                    BinOp::Shl => u32::try_from(r).ok().and_then(|s| l.checked_shl(s)),
                    BinOp::Shr => u32::try_from(r).ok().and_then(|s| l.checked_shr(s)),
                    _ => None,
                }
            }
            // A bare reference to a module-level constant — `= SOME_CONST`. It
            // parses as an `Identifier` or a single-segment `Path`. Resolve it
            // through `consts` and fold the referent (which may itself reference
            // another constant, so recurse under a cycle guard).
            ExprKind::Identifier(name) => Self::fold_const_ref(name, consts, visiting),
            ExprKind::Path {
                segments,
                generic_args: None,
            } if segments.len() == 1 => Self::fold_const_ref(&segments[0], consts, visiting),
            _ => None,
        }
    }

    /// Resolve a module-constant name to its folded `i64` value, guarding
    /// against a reference cycle (a name already on the `visiting` chain folds
    /// to `None`). Helper for [`Self::fold_int_const`].
    fn fold_const_ref<'e>(
        name: &'e str,
        consts: &HashMap<&'e str, &'e Expr>,
        visiting: &mut Vec<&'e str>,
    ) -> Option<i64> {
        let value = consts.get(name)?;
        if visiting.contains(&name) {
            return None; // cyclic alias — treat as non-constant
        }
        visiting.push(name);
        let folded = Self::fold_int_const(value, consts, visiting);
        visiting.pop();
        folded
    }

    /// Explicit discriminants on enum variants (design.md § Explicit
    /// Discriminants on Payload Variants). After folding each `= CONST_EXPR` to
    /// an `i64`, run four checks at the enum-decl site: (a) all-or-nothing, (b)
    /// range per `#[repr(intN)]` / `c_int`, (c) duplicate values, (d) `#[repr]`
    /// requirement on payload variants. The values are pure *declarations* —
    /// codegen does not treat them as layout commitments at v1. All findings use
    /// `E0804` (`DiscriminantInvalid`), disambiguated by the symbolic code in
    /// the message.
    /// Record the runtime discriminant surface of a C-LIKE (payload-free) enum
    /// for both backends — design.md § Enum Discriminant Runtime Surface
    /// (B-2026-08-21-10).
    ///
    /// Runs beside `check_enum_discriminants` rather than inside it because
    /// that function returns early when no variant declares a value, and an
    /// enum without declared values still HAS a discriminant surface: its
    /// variants take their declaration positions, exactly as C does.
    ///
    /// Payload-carrying enums are skipped, which is the spec's own v1
    /// restriction: the compiler may elide such an enum's discriminant, lay
    /// its variants out non-contiguously, or move the tag between versions, so
    /// exposing a reader would be a layout-stability commitment.
    fn record_enum_discriminant_surface(&mut self, e: &EnumDef) {
        if e.variants
            .iter()
            .any(|v| matches!(v.kind, VariantKind::Struct(_) | VariantKind::Tuple(_)))
        {
            return;
        }
        // `u32` when no `#[repr]` is declared — the spec's "conservative"
        // default. A `#[repr(align(N))]` head is not an integer repr and
        // leaves the default in place; `#[repr(C)]` takes `i32` below.
        let declared_repr = super::repr_arg_head_names(&e.attributes)
            .into_iter()
            .find(|n| {
                matches!(
                    n.as_str(),
                    "i8" | "i16" | "i32" | "i64" | "u8" | "u16" | "u32" | "u64"
                )
            });
        let repr_declared = declared_repr.is_some();
        let repr_c = super::repr_arg_head_names(&e.attributes)
            .iter()
            .any(|n| n == "C");
        // A bare `#[repr(C)]` enum is a C `int` (§15), so `discriminant()`
        // returns `i32` and `Red = -1` reads -1 (review-thread ruling
        // 2026-11-16, B-2026-11-16-247). `repr_declared` stays false: `#[repr(C)]` alone does
        // not opt into `try_from`.
        let repr = declared_repr.unwrap_or_else(|| if repr_c { "i32" } else { "u32" }.to_string());

        // Same constant environment `check_enum_discriminants` folds against,
        // so a declared `Audio = BASE + 1` resolves identically here and there.
        let program: &Program = self.program;
        let consts: HashMap<&str, &Expr> = program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::ConstDecl(c) => Some((c.name.as_str(), &c.value)),
                Item::ModuleBinding(b) if !b.is_mut => Some((b.name.as_str(), &b.value)),
                _ => None,
            })
            .collect();

        let mut values = Vec::with_capacity(e.variants.len());
        for (i, v) in e.variants.iter().enumerate() {
            // Declaration position is the fallback, and it is the ONLY value
            // for an enum with no declared discriminants. A declared value
            // that does not fold has already been reported by
            // `check_enum_discriminants`; falling back to the position here
            // keeps the table total rather than dropping the whole enum.
            let value = v
                .discriminant
                .as_ref()
                .and_then(|expr| Self::fold_int_const(expr, &consts, &mut Vec::new()))
                .unwrap_or(i as i64);
            values.push((v.name.clone(), value));
        }
        self.enum_discriminants.insert(
            e.name.clone(),
            crate::ast::EnumDiscriminants {
                repr,
                repr_declared,
                repr_c,
                values,
            },
        );
    }

    fn check_enum_discriminants(&mut self, e: &EnumDef) {
        // Nothing to check unless at least one variant declares `= value`.
        if e.variants.iter().all(|v| v.discriminant.is_none()) {
            return;
        }

        // Fold each variant's discriminant into owned data first, so the error
        // emission below doesn't hold an immutable borrow of `e` across the
        // `&mut self` `type_error` calls.
        struct Folded {
            name: String,
            value: Option<i64>,
            has_payload: bool,
            explicit: bool,
            span: Span,
        }
        // Module-level integer constants a discriminant may reference:
        // immutable `let` bindings and `const` decls. `let mut` is excluded
        // (reassignable → not a constant). Built from a copied-out `&Program`
        // reference so the map's borrows are the program's lifetime, not tied to
        // the later `&mut self` `type_error` calls. (No name collisions: the
        // resolver already rejects duplicate module-item names.)
        let program: &Program = self.program;
        let consts: HashMap<&str, &Expr> = program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::ConstDecl(c) => Some((c.name.as_str(), &c.value)),
                Item::ModuleBinding(b) if !b.is_mut => Some((b.name.as_str(), &b.value)),
                _ => None,
            })
            .collect();

        let mut folded: Vec<Folded> = Vec::with_capacity(e.variants.len());
        let mut nonconst: Vec<Span> = Vec::new();
        for v in &e.variants {
            let has_payload = matches!(v.kind, VariantKind::Struct(_) | VariantKind::Tuple(_));
            match &v.discriminant {
                None => folded.push(Folded {
                    name: v.name.clone(),
                    value: None,
                    has_payload,
                    explicit: false,
                    span: v.span,
                }),
                Some(expr) => {
                    let value = Self::fold_int_const(expr, &consts, &mut Vec::new());
                    if value.is_none() {
                        nonconst.push(expr.span);
                    }
                    folded.push(Folded {
                        name: v.name.clone(),
                        value,
                        has_payload,
                        explicit: true,
                        span: expr.span,
                    });
                }
            }
        }

        for span in nonconst {
            self.type_error_with_help(
                "error[E_NON_CONSTANT_DISCRIMINANT]: an enum discriminant must be a constant \
                 integer expression — an integer literal, arithmetic over such, or a reference to \
                 a module-level integer `const`; a function call, a non-integer or unknown \
                 name, or a reference cycle is not a constant here"
                    .to_string(),
                span,
                TypeErrorKind::DiscriminantInvalid,
                "write the value as an integer literal, or declare it as a module-level \
                 `const N: i64 = ...` and name that"
                    .to_string(),
            );
        }

        // (a) All-or-nothing: every variant declares a value, or none does.
        let first_explicit = folded.iter().find(|f| f.explicit);
        let first_implicit = folded.iter().find(|f| !f.explicit);
        if let (Some(fe), Some(fi)) = (first_explicit, first_implicit) {
            self.type_error(
                format!(
                    "error[E_PARTIAL_EXPLICIT_DISCRIMINANTS]: enum '{}' mixes explicit and \
                     implicit discriminants; declare a value on every variant or remove the \
                     explicit values and rely on declaration order (variant '{}' has one, '{}' \
                     does not)",
                    e.name, fe.name, fi.name
                ),
                fe.span,
                TypeErrorKind::DiscriminantInvalid,
            );
        }

        // (d) `#[repr]` requirement on payload variants.
        let head_names = super::repr_arg_head_names(&e.attributes);
        let int_repr = head_names
            .iter()
            .find_map(|n| Self::int_repr_range(n).map(|r| (n.clone(), r)));
        let has_repr_c = head_names.iter().any(|n| n == "C");
        let commits_discriminant = int_repr.is_some() || has_repr_c;
        if !commits_discriminant {
            if let Some(f) = folded.iter().find(|f| f.has_payload && f.explicit) {
                self.type_error(
                    format!(
                        "error[E_PAYLOAD_DISCRIMINANT_REQUIRES_REPR]: explicit discriminants on \
                         payload variants require '#[repr(intN)]' or '#[repr(C)]'; without one, \
                         the discriminant location is unspecified and the value commitment is \
                         unreachable (variant '{}')",
                        f.name
                    ),
                    f.span,
                    TypeErrorKind::DiscriminantInvalid,
                );
            }
        }

        // (b) Range check. `#[repr(intN)]` fixes the range; a bare `#[repr(C)]`
        // (no int companion) uses the platform `c_int` — signed `i32` on every
        // v1 target. Without any commitment repr there is no range constraint (a
        // field-less C-like enum's values just need to be constant + distinct).
        let range = int_repr.as_ref().map(|(n, r)| (n.clone(), *r)).or_else(|| {
            has_repr_c.then(|| ("c_int".to_string(), (i32::MIN as i64, i32::MAX as i64)))
        });
        if let Some((range_name, (lo, hi))) = range {
            for f in &folded {
                if let Some(val) = f.value {
                    if val < lo || val > hi {
                        self.type_error(
                            format!(
                                "error[E_DISCRIMINANT_OUT_OF_RANGE]: discriminant '{val}' on \
                                 variant '{}' does not fit in '{range_name}' (range '[{lo}, {hi}]')",
                                f.name
                            ),
                            f.span,
                            TypeErrorKind::DiscriminantInvalid,
                        );
                    }
                }
            }
        }

        // (c) Duplicate-value rejection over the *resolved* integer values (so
        // two variants folding to the same value collide even if written
        // differently).
        let mut seen: HashMap<i64, String> = HashMap::new();
        for f in &folded {
            if let Some(val) = f.value {
                if let Some(prev) = seen.get(&val) {
                    self.type_error(
                        format!(
                            "error[E_DUPLICATE_DISCRIMINANT]: variant '{}' has the same \
                             discriminant value '{val}' as variant '{}'",
                            f.name, prev
                        ),
                        f.span,
                        TypeErrorKind::DiscriminantInvalid,
                    );
                } else {
                    seen.insert(val, f.name.clone());
                }
            }
        }
    }

    fn check_repr_transparent_union(&mut self, u: &UnionDef) {
        if !self.repr_transparent_active(&u.attributes, &u.span) {
            return;
        }
        self.type_error(
            "error[E_REPR_TRANSPARENT_UNION_FORBIDDEN]: `#[repr(transparent)]` is not \
             permitted on a `union` — unions already give untagged byte reuse, so \
             layering `transparent` on top is incoherent"
                .to_string(),
            u.span,
            TypeErrorKind::ReprTransparentInvalid,
        );
    }

    fn check_repr_transparent_distinct(&mut self, d: &DistinctTypeDef) {
        if !self.repr_transparent_active(&d.attributes, &d.span) {
            return;
        }
        // A `distinct type Foo = Inner` is a single-field newtype by
        // construction, so the only shape rule is the unsized-generic guard.
        let gp = Self::generic_param_names(&d.generic_params);
        if Self::is_bare_type_param(&d.base_type, &gp) {
            self.type_error(
                format!(
                    "error[E_REPR_TRANSPARENT_REQUIRES_SIZED]: the base of a \
                     `#[repr(transparent)]` distinct type is the bare type parameter \
                     '{}', so the wrapper's size depends on it and its layout is \
                     indeterminate; wrap a concrete or `Sized`-known type instead",
                    match &d.base_type.kind {
                        TypeKind::Path(p) => p.segments.last().cloned().unwrap_or_default(),
                        _ => String::new(),
                    }
                ),
                d.base_type.span,
                TypeErrorKind::ReprTransparentInvalid,
            );
        }
    }

    /// Type-check a struct's `invariant` predicates (design.md § Contracts).
    /// Each invariant must be `bool`, evaluated with `self` bound to the
    /// struct's own type so `self.field` references resolve. No-op for a
    /// struct without invariants.
    /// Types a refinement's `where` predicate with `self` its base, so the
    /// builders that run it at a construction (`x as T`, `T.try_from(x)`,
    /// a distinct type's constructor) find its types recorded. The
    /// predicate already passed the constraint-language validation when the
    /// type was declared; any error typing it raises here is that
    /// validation's to report, so none is kept.
    fn type_refinement_predicate(&mut self, pred: &Expr, base: Option<Type>) {
        let Some(base) = base else {
            return;
        };
        let errors = self.errors.len();
        self.local_scope = LocalTypeScope::new();
        self.local_scope.insert("self".to_string(), base.clone());
        let saved_self = self.current_self_type.replace(base);
        self.check_expr(pred, &Type::Bool);
        self.current_self_type = saved_self;
        self.errors.truncate(errors);
    }

    fn check_struct_invariants(&mut self, s: &StructDef, gp: &[String]) {
        if s.invariants.is_empty() && s.impl_invariants.is_empty() {
            return;
        }
        let self_ty = Type::Named {
            name: s.name.clone(),
            args: gp.iter().map(|p| Type::TypeParam(p.clone())).collect(),
        };
        self.local_scope = LocalTypeScope::new();
        self.local_scope.insert("self".to_string(), self_ty.clone());
        let saved_self = self.current_self_type.take();
        self.current_self_type = Some(self_ty);
        for inv in s.invariants.iter().chain(s.impl_invariants.iter()) {
            self.check_expr(inv, &Type::Bool);
            self.reject_old_calls(inv, "invariant");
        }
        self.current_self_type = saved_self;
        // The v2 commands run what they check, and the v2 backends do not
        // check an invariant: contracts' `invariant` is in the verification
        // track, after 0.8 (design.md § Tracks; B-2026-10-31-23).
        if self.cli_lint_overrides.strict_core && !s.stdlib_origin {
            for (inv, form) in s
                .invariants
                .iter()
                .map(|i| (i, "invariant"))
                .chain(s.impl_invariants.iter().map(|i| (i, "impl invariant")))
            {
                self.type_error_with_help(
                    format!(
                        "`{form}` on `{}` is not available: struct invariants are contracts, \
                         which are in the verification track (deferred.md § Contracts) and \
                         not in 0.8",
                        s.name
                    ),
                    inv.span,
                    TypeErrorKind::DeferredToLaterTrack,
                    format!(
                        "remove the `{form}` and check the property where a `{}` is built, \
                         in a constructor that returns a `Result` or asserts it",
                        s.name
                    ),
                );
            }
        }
    }

    /// `mut` on a field of a plain (non-`shared`, non-`sync`) type
    /// (design.md §5 Structs, "Fields are mutable only through the
    /// binding"; B-2026-11-04-79). The keyword changes nothing there, since
    /// a plain value's fields are writable exactly when its binding is, so
    /// the spec makes it a compile error. In 0.8.x it is a `deprecated`
    /// warning whose machine-applicable fix deletes the keyword (from `mut`
    /// to the field name, so the space goes with it); it becomes the error
    /// at the next minor release, tracked by B-2026-11-04-79.
    fn warn_mut_field_of_plain_type(
        &mut self,
        kind: &str,
        type_name: &str,
        stdlib_origin: bool,
        fields: &[StructField],
        lint_overrides: &[crate::lints::LintLevelOverride],
    ) {
        if stdlib_origin || self.compiling_stdlib {
            return;
        }
        // The library compiled from source is not the program's to fix.
        let library = self.program.library_start.unwrap_or(usize::MAX);
        let mut pushed = false;
        for f in fields {
            let Some(m) = f.mut_keyword_span else {
                continue;
            };
            if m.offset >= library {
                continue;
            }
            if !pushed {
                self.lint_override_stack.push(lint_overrides.to_vec());
                pushed = true;
            }
            let mut strip = m;
            strip.length = f.name_span.offset.saturating_sub(m.offset);
            self.type_lint_warning_with_fix(
                format!(
                    "`mut` on field `{field}` of {kind} `{type_name}` is deprecated: a plain \
                     {kind}'s fields are mutable only through the binding (`let mut` or \
                     `mut ref`), so `mut` here changes nothing; it is valid only in a \
                     `shared` type (design.md §5 Structs). It becomes an error in the next \
                     minor release; `karac fix` deletes it",
                    field = f.name,
                ),
                m,
                TypeErrorKind::Deprecated,
                "deprecated",
                (strip.length > 0).then(|| FixIt {
                    span: strip,
                    replacement: String::new(),
                }),
            );
        }
        if pushed {
            self.lint_override_stack.pop();
        }
    }

    /// `sync struct` / `sync enum` definition-site field-constraint check
    /// (design.md § "Part 5b: Concurrent Shared Types" > Field constraints).
    ///
    /// A `par` type enforces concurrent safety structurally: immutable fields
    /// (`field: T`) are freely readable across tasks, but every `mut` field
    /// must be a concurrency primitive — `Atomic[T]` (lock-free) or `Mutex[T]`
    /// (locked, for compound mutation). A bare `mut val: i64` is a compile
    /// error here, at the definition site, unconditionally — the guarantee
    /// does not depend on any usage site or parallel-region boundary.
    ///
    /// `kind` is `"struct"` / `"enum"`; for `sync enum` this runs once per
    /// struct-shaped variant. Plain / `shared` types are skipped by the
    /// caller (it only invokes this for `is_par` definitions).
    fn check_par_field_constraints(&mut self, kind: &str, type_name: &str, fields: &[StructField]) {
        for f in fields {
            // `OnceCell[T]` is single-task; a `sync struct`/`sync enum` is
            // visible to every task, so a field whose type mentions
            // `OnceCell` anywhere in its tree breaks the structural
            // safety guarantee. Reject it (`OnceLock[T]` is the
            // cross-task-safe replacement). Checked ahead of the
            // `mut`-must-be-concurrent rule so an immutable `OnceCell`
            // field is caught too (it would otherwise pass the `!f.is_mut`
            // skip). `shared struct` fields accept `OnceCell` and never
            // reach here — the caller only invokes this for `is_par`.
            if Self::type_expr_mentions_type(&f.ty, "OnceCell") {
                self.type_error(
                    format!(
                        "error[E_ONCE_CELL_IN_PAR_TYPE]: field `{field}` of \
                         `sync {kind} {type_name}` has type `{ty}`, but `OnceCell[T]` \
                         is single-task; fields of a `sync {kind}` are visible to \
                         every task and must use the cross-task-safe `OnceLock[T]` \
                         instead. Replace `OnceCell` with `OnceLock` in the field \
                         type",
                        field = f.name,
                        ty = crate::formatter::render_type_expr(&f.ty),
                    ),
                    f.ty.span,
                    TypeErrorKind::ParFieldNotConcurrent,
                );
                continue;
            }
            if !f.is_mut {
                continue;
            }
            // Anchor at the `mut` keyword when the parser captured its span
            // (always present for `mut` fields), else the field type.
            let span = f.mut_keyword_span.unwrap_or(f.ty.span);
            if Self::is_concurrent_field_type(&f.ty) {
                // A `sync` type's fields are never `mut` (core semantics
                // §6.3, Amendment 7; B-2026-10-20-30): an `Atomic[T]` or
                // `Mutex[T]` field changes through methods that borrow, so
                // the `mut` only goes, from the keyword to the name.
                let message = format!(
                    "field `{field}` of `sync {kind} {type_name}` is declared `mut`, but a \
                     `sync {kind}`'s fields are never `mut`: its `{ty}` changes through \
                     methods that borrow it. Drop `mut`",
                    field = f.name,
                    ty = crate::formatter::render_type_expr(&f.ty),
                );
                match f.mut_keyword_span {
                    Some(m) => {
                        let mut strip = m;
                        strip.length = f.name_span.offset.saturating_sub(m.offset);
                        self.type_error_with_fix_it(
                            message,
                            span,
                            TypeErrorKind::ParFieldNotConcurrent,
                            FixIt {
                                span: strip,
                                replacement: String::new(),
                            },
                        );
                    }
                    None => self.type_error(message, span, TypeErrorKind::ParFieldNotConcurrent),
                }
                continue;
            }
            self.type_error(
                format!(
                    "`mut` field `{field}` of `sync {kind} {type_name}`: a `sync {kind}`'s \
                     fields are never `mut`, and state that changes lives in `Atomic[T]` \
                     or `Mutex[T]`. Drop `mut` and give the field type `Atomic[...]` for \
                     lock-free access or `Mutex[...]` for locked compound mutation, or \
                     just drop `mut` to make the field immutable (immutable fields are \
                     freely readable across tasks)",
                    field = f.name,
                ),
                span,
                TypeErrorKind::ParFieldNotConcurrent,
            );
        }
    }

    /// A `sync` type is visible to every task, so each field it holds must be
    /// `CrossTask` (core-semantics §6): a plain `shared` handle in a
    /// `sync struct Holder { p: Plain }` would cross with it, its count
    /// non-atomic (B-2026-10-25-42). `OnceCell` has its own error in
    /// [`Self::check_par_field_constraints`]. The library's own types are
    /// not re-checked.
    fn check_sync_fields_cross_task(
        &mut self,
        kind: &str,
        type_name: &str,
        decl: Span,
        fields: &[(String, &TypeExpr)],
        gp: &[String],
    ) {
        if decl.offset >= self.program.library_start.unwrap_or(usize::MAX) {
            return;
        }
        for (field, ty_expr) in fields {
            if Self::type_expr_mentions_type(ty_expr, "OnceCell") {
                continue;
            }
            let ty = self.lower_type_expr(ty_expr, gp);
            if let Err(path) = crate::cross_task_safe::is_cross_task_safe_with(
                &ty,
                &self.env.structs,
                &self.env.enums,
            ) {
                self.emit_cross_task_unsafe_value(
                    &format!("field `{field}` of `sync {kind} {type_name}`"),
                    &ty,
                    &path,
                    &ty_expr.span,
                );
            }
        }
    }

    /// True when `ty` is a `par`-field-legal concurrency primitive —
    /// `Atomic[...]` or `Mutex[...]` (matched on the final path segment, so
    /// `core.sync.Atomic[T]` qualifies too). Generic args are not inspected:
    /// the *wrapper* is what provides the synchronization, regardless of the
    /// inner type.
    fn is_concurrent_field_type(ty: &TypeExpr) -> bool {
        matches!(
            &ty.kind,
            TypeKind::Path(p)
                if matches!(
                    p.segments.last().map(String::as_str),
                    Some("Atomic") | Some("Mutex")
                )
        )
    }

    /// True when `target` appears as the final path segment of any type
    /// node anywhere in `ty`'s tree — `OnceCell[i64]`, `Vec[OnceCell[i64]]`,
    /// `(i64, OnceCell[T])`, `ref OnceCell[T]`, etc. Used by the
    /// single-task structural rules (`OnceCell` at module scope / in a
    /// `par`-type field) to reject a disallowed type wherever it is nested.
    /// Operates on the surface `TypeExpr` (pre-lowering), matching the
    /// last-segment convention of `is_concurrent_field_type`.
    /// design.md § Cycles and `weak`: `weak` is a back-edge between counted
    /// handles, so the type it points at must be a `shared` or `sync` type.
    /// On a plain value it has no count to skip and was accepted, then
    /// failed at its first use with unrelated borrow errors
    /// (B-2026-11-04-72). A type parameter is left to its instantiation.
    fn check_weak_field_targets(&mut self, fields: &[StructField], generic_params: &[String]) {
        for f in fields {
            // `Option[weak P]`: emptiness is already a state of every weak
            // handle, so the field is `weak P` (design.md § Cycles and
            // `weak`, Storing into a weak field). Accepted, it refused every
            // store with a bare mismatch (B-2026-11-19-18). The fix drops
            // the `Option[` and its `]`.
            if let TypeKind::Path(p) = &f.ty.kind {
                if let ([last], [crate::ast::GenericArg::Type(arg)]) = (
                    p.segments.as_slice(),
                    p.generic_args.as_deref().unwrap_or_default(),
                ) {
                    if last == "Option" && matches!(arg.kind, TypeKind::Weak(_)) {
                        let outer = f.ty.span;
                        let inner = arg.span;
                        self.type_error(
                            format!(
                                "field `{}` is `Option[weak ..]`, but a weak handle is already \
                                 optional: it may be empty, and reading it gives an `Option` \
                                 either way. Declare the field `weak ..`; `None` stores an empty \
                                 one and a strong handle converts on store (design.md § Cycles \
                                 and `weak`)",
                                f.name
                            ),
                            outer,
                            TypeErrorKind::TypeMismatch,
                        );
                        let outer_end = outer.offset + outer.length;
                        let inner_end = inner.offset + inner.length;
                        if inner.offset > outer.offset && outer_end > inner_end {
                            self.error_fix_diffs.insert(
                                SpanKey::from_span(&outer),
                                vec![
                                    crate::resolver::TextEdit {
                                        offset: outer.offset,
                                        length: inner.offset - outer.offset,
                                        replacement: String::new(),
                                    },
                                    crate::resolver::TextEdit {
                                        offset: inner_end,
                                        length: outer_end - inner_end,
                                        replacement: String::new(),
                                    },
                                ],
                            );
                        }
                        continue;
                    }
                }
            }
            let mut bad: Vec<(String, Span)> = Vec::new();
            crate::span_visitor::for_each_type_expr(&f.ty, &mut |x| {
                let TypeKind::Weak(inner) = &x.kind else {
                    return;
                };
                let TypeKind::Path(p) = &inner.kind else {
                    return;
                };
                let Some(name) = p.segments.last() else {
                    return;
                };
                if p.segments.len() == 1 && generic_params.contains(name) {
                    return;
                }
                let counted = self
                    .env
                    .structs
                    .get(name.as_str())
                    .map(|i| i.is_shared || i.is_par)
                    .or_else(|| {
                        self.env
                            .enums
                            .get(name.as_str())
                            .map(|i| i.is_shared || i.is_par)
                    });
                if counted == Some(false) {
                    bad.push((name.clone(), x.span));
                }
            });
            for (name, span) in bad {
                self.type_error(
                    format!(
                        "field `{field}` is `weak {name}`, but `{name}` is not a `shared` or \
                         `sync` type: `weak` is a back-edge between counted handles (design.md \
                         § Cycles and `weak`), and a plain value has no count to skip. Drop \
                         `weak`, or declare `{name}` as a `shared` type",
                        field = f.name,
                    ),
                    span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
    }

    fn type_expr_mentions_type(ty: &TypeExpr, target: &str) -> bool {
        match &ty.kind {
            TypeKind::Path(p) => {
                if p.segments.last().map(String::as_str) == Some(target) {
                    return true;
                }
                p.generic_args
                    .as_ref()
                    .is_some_and(|ga| ga.iter().any(|a| Self::generic_arg_mentions(a, target)))
            }
            TypeKind::Tuple(elems) => elems
                .iter()
                .any(|e| Self::type_expr_mentions_type(e, target)),
            TypeKind::Array { element, .. } => Self::type_expr_mentions_type(element, target),
            TypeKind::Pointer { inner, .. }
            | TypeKind::Ref(inner)
            | TypeKind::MutRef(inner)
            | TypeKind::MutSlice(inner)
            | TypeKind::Weak(inner)
            | TypeKind::Frozen(inner) => Self::type_expr_mentions_type(inner, target),
            TypeKind::FnType {
                params,
                return_type,
                ..
            } => {
                params
                    .iter()
                    .any(|p| Self::type_expr_mentions_type(p, target))
                    || return_type
                        .as_ref()
                        .is_some_and(|rt| Self::type_expr_mentions_type(rt, target))
            }
            TypeKind::ImplTrait {
                args,
                assoc_bindings,
                ..
            }
            | TypeKind::Dyn {
                args,
                assoc_bindings,
                ..
            } => {
                args.iter().any(|a| Self::generic_arg_mentions(a, target))
                    || assoc_bindings
                        .iter()
                        .any(|b| Self::type_expr_mentions_type(&b.ty, target))
            }
            TypeKind::Unit | TypeKind::Error => false,
        }
    }

    /// Recurse into a `GenericArg`'s type payload for
    /// [`Self::type_expr_mentions_type`]. Const / shape args carry no type
    /// tree to inspect.
    fn generic_arg_mentions(arg: &GenericArg, target: &str) -> bool {
        match arg {
            GenericArg::Type(t) => Self::type_expr_mentions_type(t, target),
            GenericArg::Const(_) | GenericArg::Shape(_) => false,
        }
    }

    /// Type-check a function's contract clauses (design.md § Contracts).
    /// Each `requires` predicate and each `ensures` body must have type
    /// `bool`; an `ensures(result) …` clause binds `result` to the return
    /// type for the duration of its body check. Callers invoke this with the
    /// function's parameters already bound in `local_scope`.
    fn check_contract_clauses(
        &mut self,
        requires: &[Expr],
        ensures: &[EnsuresClause],
        return_type: &Type,
        self_consumed: bool,
    ) {
        for req in requires {
            self.check_expr(req, &Type::Bool);
            // `old(...)` is only valid in `ensures` (design.md § Contracts
            // rule 4 — preconditions already run at entry, so pre-state is
            // just "state").
            self.reject_old_calls(req, "requires");
        }
        for ens in ensures {
            self.local_scope.push();
            if let Some(param) = &ens.param {
                self.local_scope.insert(param.clone(), return_type.clone());
            }
            let saved_ensures = std::mem::replace(&mut self.in_ensures, true);
            self.check_expr(&ens.body, &Type::Bool);
            self.in_ensures = saved_ensures;
            // Validate `old(...)` occurrences: `old(result)` is rejected
            // (result does not exist at entry) and the captured expression
            // must be `Clone` (design.md § Contracts rule 4).
            let mut olds = Vec::new();
            collect_old_calls(&ens.body, &mut olds);
            for (old_span, arg) in olds {
                if let (Some(param), ExprKind::Identifier(n)) = (&ens.param, &arg.kind) {
                    if n == param {
                        self.type_error(
                            "error[E_OLD_RESULT]: `old(result)` is invalid — `result` does \
                             not exist at function entry; `old(...)` captures pre-state only"
                                .to_string(),
                            old_span,
                            TypeErrorKind::TypeMismatch,
                        );
                        continue;
                    }
                }
                let arg_ty = self.infer_expr(&arg);
                if !matches!(arg_ty, Type::Error) && !self.type_supports_clone(&arg_ty) {
                    self.type_error(
                        format!(
                            "error[E_OLD_NOT_CLONE]: `old(...)` requires the captured \
                             expression to be Clone, but `{}` is not — capture a narrower \
                             Clone field (e.g. `old(self.field)`) instead",
                            type_display(&arg_ty)
                        ),
                        old_span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
            }
            // Consumed-parameter check (design.md § Contracts rule 4): a
            // bare-`self` (owned/consuming) receiver is moved by the time the
            // postcondition runs, so referencing `self` directly — outside an
            // `old(...)` capture — is an error.
            if self_consumed && references_self_outside_old(&ens.body) {
                self.type_error(
                    "error[E_CONSUMED_SELF_IN_ENSURES]: cannot reference consumed parameter \
                     `self` in an `ensures` clause — an `own self` receiver is moved by the \
                     time the postcondition runs; capture its pre-state with `old(self)` or \
                     `old(self.field)`"
                        .to_string(),
                    ens.body.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
            self.local_scope.pop();
        }
    }

    /// Emit an error for every `old(...)` occurrence inside a contract
    /// expression where `old` is not permitted (`requires` / `invariant`).
    fn reject_old_calls(&mut self, expr: &Expr, ctx: &str) {
        let mut olds = Vec::new();
        collect_old_calls(expr, &mut olds);
        for (old_span, _) in olds {
            self.type_error(
                format!(
                    "error[E_OLD_OUTSIDE_ENSURES]: `old(...)` is only valid inside an \
                     `ensures` clause, not in a {ctx} contract"
                ),
                old_span,
                TypeErrorKind::TypeMismatch,
            );
        }
    }

    /// Like `infer_block`, but type-checks the block's final expression
    /// against an expected type so expected-type threading (e.g. `.into()`)
    /// sees the target.
    pub(super) fn check_block_against(&mut self, block: &Block, expected: &Type) -> Type {
        self.note_end_mut_let_rewrites(block);
        self.lint_filled_list_literals(block);
        self.local_scope.push();
        let mut diverged = false;
        let saved_arm = self.braceless_arm_assign;
        self.braceless_arm_assign = Self::braceless_arm_block(block);
        for stmt in &block.stmts {
            diverged |= self.check_stmt(stmt) == Type::Never;
        }
        self.braceless_arm_assign = saved_arm;
        let ty = if let Some(ref expr) = block.final_expr {
            let t = self.check_expr(expr, expected);
            // B-2026-09-03-20 — a block's TAIL is its value, so `fn f() -> R {
            // w.r }` moves the field out exactly as `return w.r;` does. This
            // one site also covers every `if`/`match` arm whose tail produces
            // the construct's value, which is why the arm spellings needed no
            // hook of their own.
            self.warn_partial_move_of_drop_struct(expr, expected);
            self.note_view_tail(expr);
            // B-2026-09-06-31 — the borrowed-root twin. One site for the tail
            // and for every `if` / `match` arm that produces a value through it,
            // exactly as the owned rule's note above says. Measured: two bodies.
            self.warn_borrow_projection_copy(expr, expected);
            self.note_ref_result(expr);
            t
        } else if diverged {
            // Tail-less but diverging — bottom, not unit (see #12).
            Type::Never
        } else {
            Type::Unit
        };
        self.local_scope.pop();
        ty
    }

    /// `effect resource C: Provider[Request];` — the bound's generic-argument
    /// count must match the trait's declaration (B-2026-08-18-41).
    ///
    /// Checked at the DECLARATION rather than at each dispatch site for two
    /// reasons: the diagnostic points at the declaration that is actually
    /// wrong, and it fires for a resource that is declared but never called —
    /// a dispatch-site check is silent for exactly the program that never
    /// exercises the bound.
    ///
    /// A MISSING argument list counts as zero, which is what makes the bare
    /// `effect resource RequestCh: Channel;` against `trait Channel[T]` an
    /// error here. That form used to parse and then fail at every call site
    /// with "expected 'T', found 'i64'" — a complaint naming a type parameter
    /// the user never wrote, arriving nowhere near the declaration that owed it
    /// an argument. Now that `Channel[i64]` is expressible, the omission has a
    /// fix to name, so it is reported where the fix goes.
    ///
    /// Reuses `WrongNumberOfArgs` rather than minting a kind for one shape;
    /// the message carries the specificity.
    /// core-semantics.md §14.14: a program may declare its own default
    /// provider, `effect resource R: T = e;`, whose type implements every
    /// bound, as a `with_provider` provider must.
    fn check_resource_default(
        &mut self,
        r: &crate::ast::EffectResourceDecl,
        default: &Expr,
        ty: &Type,
    ) {
        let library = self.program.library_start.unwrap_or(usize::MAX);
        if r.span.offset >= library {
            return;
        }
        // §14.14: `e` is a constant expression, evaluated once before `main`.
        self.const_init_strict = true;
        self.const_init_resource_default = true;
        self.check_module_binding_init(default, &r.name);
        self.const_init_strict = false;
        self.const_init_resource_default = false;
        if matches!(ty, Type::Error | Type::TypeParam(_)) {
            return;
        }
        let declared = r
            .provider_bounds
            .iter()
            .map(|b| b.name.clone())
            .collect::<Vec<_>>()
            .join(" + ");
        for bound in &r.provider_bounds {
            if self.type_satisfies_bound(ty, &bound.name) {
                continue;
            }
            let shown = crate::typechecker::types::type_display(ty);
            self.type_error(
                format!(
                    "the default provider of type '{shown}' does not implement `{}`, a \
                     provider trait declared by `effect resource {}: {declared} = ...;` — \
                     add `impl {} for {shown} {{ ... }}`",
                    bound.name, r.name, bound.name
                ),
                default.span,
                TypeErrorKind::TraitBoundNotSatisfied,
            );
        }
    }

    /// B-2026-10-22-21: the export surfaces that went to the archive with
    /// the legacy backend at M3 are refused by name, so a program that uses
    /// one gets a diagnostic rather than a build that silently exports
    /// nothing. Two shapes: a `pub extern "C" fn` (the exported C ABI) and a
    /// `pub fn` positively tagged for a WASM target (a WASM module export,
    /// design.md § Entry point discovery). `main` is the entry point, not an
    /// export, and the library is exempt.
    pub(super) fn check_archived_exports(&mut self) {
        let library = self.program.library_start.unwrap_or(usize::MAX);
        let mut refusals = Vec::new();
        let mut exports = Vec::new();
        for item in &self.program.items {
            let Item::Function(f) = item else { continue };
            if f.span.offset >= library {
                continue;
            }
            // B-2026-12-02-16: a bodied `extern "C" fn`, `pub` or not, is a C
            // export, and exports are deferred (docs/deferred.md § Exported C
            // ABI): no symbol is emitted, so a private one only looked like
            // an entry point C could call. The fix drops `extern "C"`, which
            // leaves the ordinary function every Kāra caller already got.
            if let Some(abi @ ("C" | "C-unwind")) = f.abi.as_deref() {
                let head = self
                    .program
                    .extern_export_heads
                    .iter()
                    .find(|h| h.offset + h.length == f.span.offset && h.length > 0)
                    .copied();
                exports.push((
                    format!(
                        "`{}extern \"{abi}\" fn {}` is not available: a body makes it an export \
                         to C, and exporting functions to C is deferred (docs/deferred.md § \
                         Exported C ABI) and not in 0.8 (calling C through an `unsafe extern \
                         \"C\"` import is). Drop `extern \"{abi}\"` to keep it an ordinary \
                         function",
                        if f.is_pub { "pub " } else { "" },
                        f.name
                    ),
                    f.span,
                    head,
                ));
                continue;
            }
            if !f.is_pub {
                continue;
            }
            if f.name == "main" {
                continue;
            }
            let wasm = crate::target::target_spec_of(&f.attributes).filter(|t| {
                !t.negated
                    && t.names
                        .iter()
                        .any(|n| n == "wasm_browser" || n == "wasm_wasi")
            });
            if wasm.is_some() {
                refusals.push((
                    format!(
                        "`pub fn {}` is a WASM export, which is not available: WASM component \
                         and browser bindings are not in 0.8. Drop `pub` to keep it a \
                         target-gated function",
                        f.name
                    ),
                    f.span,
                ));
            }
        }
        for (message, span) in refusals {
            self.type_error(message, span, TypeErrorKind::ArchivedWithLegacy);
        }
        for (message, span, head) in exports {
            match head {
                Some(head) => self.type_error_with_fix_it(
                    message,
                    span,
                    TypeErrorKind::ArchivedWithLegacy,
                    FixIt {
                        span: head,
                        replacement: String::new(),
                    },
                ),
                None => self.type_error(message, span, TypeErrorKind::ArchivedWithLegacy),
            }
        }
    }

    fn check_effect_resource_bounds(&mut self, r: &crate::ast::EffectResourceDecl) {
        // The default provider (§14.7) is typed like any expression, so a
        // call that falls back to it can be lowered.
        if let Some(d) = &r.default {
            let ty = self.infer_expr(d);
            self.check_resource_default(r, d, &ty);
        }
        self.check_effect_resource_bound_overlap(r);
        for bound in &r.provider_bounds {
            self.check_effect_resource_trait_arity(r, bound);
        }
    }

    /// A method name declared by TWO of a multi-bound resource's bounds
    /// (`effect resource R: A + B;` where both `A` and `B` declare `run`).
    ///
    /// design.md:7216 gives the multi-bound form no disambiguating syntax —
    /// there is no `R.(A::run)()` — so `R.run()` would have to pick one bound
    /// silently, and the pick would decide both the typechecked signature and
    /// the vtable slot codegen indexes. Rejecting at the declaration is what
    /// lets every downstream phase treat the union of the bounds' methods as a
    /// flat list keyed by name: `resource_dispatch_signature` takes the first
    /// bound declaring the name, and codegen lays the bounds' methods out
    /// end-to-end and dispatches by `position()`. Both are correct exactly
    /// because this check has already run. B-2026-08-19-3.
    fn check_effect_resource_bound_overlap(&mut self, r: &crate::ast::EffectResourceDecl) {
        if r.provider_bounds.len() < 2 {
            return;
        }
        // Method name -> the bound that first declared it. Reported at the
        // SECOND bound's span, which is the one that introduced the clash.
        let mut seen: HashMap<String, String> = HashMap::new();
        for bound in &r.provider_bounds {
            let Some(t) = self.find_trait_def(&bound.name) else {
                continue;
            };
            let names: Vec<String> = t
                .items
                .iter()
                .filter_map(|it| match it {
                    TraitItem::Method(m) => Some(m.name.clone()),
                    TraitItem::AssocType(_) => None,
                })
                .collect();
            for name in names {
                match seen.get(&name) {
                    Some(first) if *first != bound.name => {
                        self.type_error(
                            format!(
                                "effect resource '{}' declares bounds '{}' and '{}', which both \
                                 declare method '{}' — `{}.{}(..)` would be ambiguous, and there \
                                 is no syntax to disambiguate it; rename one method or split the \
                                 resource",
                                r.name, first, bound.name, name, r.name, name,
                            ),
                            bound.name_span,
                            TypeErrorKind::AmbiguousMethod,
                        );
                    }
                    Some(_) => {}
                    None => {
                        seen.insert(name, bound.name.clone());
                    }
                }
            }
        }
    }

    fn check_effect_resource_trait_arity(
        &mut self,
        r: &crate::ast::EffectResourceDecl,
        bound: &crate::ast::ProviderBound,
    ) {
        let trait_name = &bound.name;
        // An unknown trait is the RESOLVER's diagnostic (`resolve_effect_resource_def`);
        // reporting an arity against a trait that does not exist would bury it.
        let Some(t) = self.find_trait_def(trait_name) else {
            return;
        };
        let expected = Self::generic_param_names(&t.generic_params).len();
        let found = bound.args.as_ref().map_or(0, |a| a.len());
        if found == expected {
            return;
        }
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        // Name the unbound parameters rather than showing a literal
        // `Channel[T]` to write: `T` is the trait's own parameter name, not
        // anything in scope at the declaration, so echoing it as code would be
        // advice that does not compile.
        let fix = if found == 0 {
            let names = Self::generic_param_names(&t.generic_params)
                .iter()
                .map(|n| format!("'{}'", n))
                .collect::<Vec<_>>()
                .join(", ");
            format!("; supply a type argument for {}", names)
        } else {
            String::new()
        };
        self.type_error(
            format!(
                "effect resource '{}' passes {} generic argument{} to provider trait '{}', \
                 which declares {} type parameter{}{}",
                r.name,
                found,
                plural(found),
                trait_name,
                expected,
                plural(expected),
                fix,
            ),
            bound.name_span,
            TypeErrorKind::WrongNumberOfArgs,
        );
    }

    /// `docs/core-semantics.md` §4.7: an impl method may declare a parameter,
    /// its receiver included, with the trait method's mode or a weaker one
    /// (owned → `mut ref` → `ref`, and `mut Slice[T]` → `Slice[T]`), never a
    /// stronger one. A stronger impl would consume or mutate what a caller
    /// going through the trait only lent it. Reported under `karac check`
    /// (`strict_core`) while the v2 core is staged; the fix rewrites the impl
    /// to the trait's mode.
    /// B-2026-10-22-33: an impl defines every method its trait declares
    /// without a body. The operator traits `Index` / `IndexMut` /
    /// `IndexSet` are declared with their `Output` alone, since the
    /// compiler finds the method by name, so their method is named here.
    fn check_impl_defines_required_methods(&mut self, imp: &ImplBlock, trait_name: &str) {
        let mut required: Vec<String> = match trait_name {
            "Index" => vec!["index".to_string()],
            "IndexMut" => vec!["index_mut".to_string()],
            "IndexSet" => vec!["index_set".to_string()],
            _ => Vec::new(),
        };
        if let Some(t) = self.find_trait_def(trait_name) {
            for ti in &t.items {
                if let TraitItem::Method(m) = ti {
                    if m.body.is_none() && !required.contains(&m.name) {
                        required.push(m.name.clone());
                    }
                }
            }
        }
        let type_name = match &imp.target_type.kind {
            TypeKind::Path(p) => p.segments.last().cloned().unwrap_or_default(),
            _ => String::new(),
        };
        for name in required {
            let defined = imp
                .items
                .iter()
                .any(|it| matches!(it, ImplItem::Method(m) if m.name == name));
            if !defined {
                self.missing_required_methods
                    .push((type_name.clone(), name.clone()));
                self.type_error(
                    format!(
                        "impl of trait '{trait_name}' for '{type_name}' is missing method \
                         '{name}', which the trait declares without a default body"
                    ),
                    imp.span,
                    TypeErrorKind::MissingField,
                );
            }
        }
    }

    /// design.md §9 "An impl holds only the trait's items" (B-2026-11-15-98):
    /// a method the trait does not declare is an error, so a misspelled
    /// override cannot leave the trait's default running. (An associated
    /// type the trait does not declare is refused where the impl's types
    /// are bound.)
    fn check_impl_holds_only_trait_items(&mut self, imp: &ImplBlock, trait_name: &str) {
        let Some(t) = self.find_trait_def(trait_name) else {
            return;
        };
        let mut methods: Vec<String> = match trait_name {
            "Index" => vec!["index".to_string()],
            "IndexMut" => vec!["index_mut".to_string()],
            "IndexSet" => vec!["index_set".to_string()],
            _ => Vec::new(),
        };
        for ti in &t.items {
            if let TraitItem::Method(m) = ti {
                methods.push(m.name.clone());
            }
        }
        let type_name = match &imp.target_type.kind {
            TypeKind::Path(p) => p.segments.last().cloned().unwrap_or_default(),
            _ => String::new(),
        };
        for item in &imp.items {
            let ImplItem::Method(m) = item else {
                continue;
            };
            if methods.contains(&m.name) {
                continue;
            }
            let names: Vec<&str> = methods.iter().map(String::as_str).collect();
            // A name close to a trait method the impl does not already
            // hold is that method mistyped; one it already holds is an
            // extra method, and suggesting the held name misleads.
            let near = crate::edit_distance::suggest_similar(&m.name, &names).filter(|near| {
                !imp.items.iter().any(|it| {
                    matches!(it, ImplItem::Method(other) if other.name == *near
                        // Synthesized trait defaults lie outside impl span.
                        && other.span.offset >= imp.span.offset
                        && other.span.offset < imp.span.offset + imp.span.length)
                })
            });
            let help = match near {
                Some(near) => format!("did you mean '{near}'?"),
                None => format!("move it to an inherent `impl {type_name}`"),
            };
            // No rename fix: `Function` carries no name span, and the
            // method span starts at `fn`, so the name's offset is not
            // determined when spacing varies.
            self.type_error(
                format!(
                    "method '{}' is not a member of trait '{trait_name}': an impl of \
                     '{trait_name}' for '{type_name}' holds only the trait's items; {help}",
                    m.name
                ),
                m.span,
                TypeErrorKind::ExtraField,
            );
        }
    }

    fn check_impl_modes_not_stronger(&mut self, imp: &ImplBlock, trait_name: &str) {
        // Strength rank: lower is stronger.
        fn param_rank(ty: &TypeExpr) -> (u8, &'static str) {
            match &ty.kind {
                TypeKind::Ref(_) => (2, "ref"),
                TypeKind::MutRef(_) => (1, "mut ref"),
                TypeKind::MutSlice(_) => (1, "mut Slice"),
                TypeKind::Path(p) if p.segments.last().is_some_and(|s| s == "Slice") => {
                    (2, "Slice")
                }
                _ => (0, "owned"),
            }
        }
        fn self_rank(sp: &SelfParam) -> (u8, &'static str) {
            match sp {
                SelfParam::Owned => (0, "own self"),
                SelfParam::MutRef => (1, "mut ref self"),
                // A bare `self` borrows (D5) and reads `ref self` here.
                SelfParam::Ref => (2, "self"),
            }
        }
        // The prefix that spells a mode, for the fix.
        fn mode_prefix(mode: &str) -> Option<&'static str> {
            match mode {
                "ref" => Some("ref "),
                "mut ref" => Some("mut ref "),
                "owned" => Some(""),
                _ => None,
            }
        }
        let type_name = match &imp.target_type.kind {
            TypeKind::Path(p) => p.segments.last().cloned().unwrap_or_default(),
            _ => String::new(),
        };
        // This impl's own methods that write their receiver: a call of one
        // on `self` is a write through it.
        let mut_self_methods: HashSet<String> = imp
            .items
            .iter()
            .filter_map(|it| match it {
                ImplItem::Method(m) if matches!(m.self_param, Some(SelfParam::MutRef)) => {
                    Some(m.name.clone())
                }
                _ => None,
            })
            .collect();
        let mut found = Vec::new();
        // Only this program's own trait can take the `own` its impl wants
        // (B-2026-11-18-66).
        let local_trait =
            self.program.items.iter().any(
                |i| matches!(i, Item::TraitDef(t) if t.name == trait_name && !t.stdlib_origin),
            );
        // A bare parameter: written with no mode, which D5 reads as a borrow
        // whose `ref` carries the span of the type it wraps.
        let bare = |p: &Param| {
            !p.is_own
                && match &p.ty.kind {
                    TypeKind::Ref(inner) => inner.span == p.ty.span,
                    TypeKind::MutRef(_) | TypeKind::MutSlice(_) => false,
                    _ => true,
                }
        };
        let mut locked = Vec::new();
        for item in &imp.items {
            let ImplItem::Method(method) = item else {
                continue;
            };
            let tm = self.find_trait_method(trait_name, &method.name);
            if let Some(tm) = tm {
                for (tp, ip) in tm.params.iter().zip(&method.params) {
                    if !ip.is_own && !tp.is_own {
                        let trait_at = (local_trait && bare(tp)).then_some(tp.ty.span.offset);
                        locked.push((ip.ty.span.offset, trait_at));
                    }
                }
            }
            // `Clone` is built in, with no trait declaration to read: its one
            // method is `clone(self)` (design.md §9; B-2026-11-06-27 item 10).
            let builtin_clone = SelfParam::Ref;
            let trait_self = match tm {
                Some(tm) => tm.self_param.as_ref(),
                None if trait_name == "Clone" && method.name == "clone" => Some(&builtin_clone),
                None => continue,
            };
            if let (Some(t), Some(i)) = (trait_self, &method.self_param) {
                let (tr, tw) = self_rank(t);
                let (ir, iw) = self_rank(i);
                if ir < tr {
                    let span = method.self_span.unwrap_or(method.span);
                    // A body that writes through `self` would be refused once
                    // the receiver is weakened (B-2026-11-16-293): no fix then.
                    let writes = matches!(i, SelfParam::MutRef)
                        && body_writes_through(
                            &method.body,
                            &|e| matches!(e.kind, ExprKind::SelfValue),
                            &mut_self_methods,
                        );
                    // A library module is not D5-migrated: its bare `self`
                    // is still owned, so the borrow is spelled `ref self`.
                    let tw = if method.stdlib_origin && tw == "self" {
                        "ref self"
                    } else {
                        tw
                    };
                    let fix = method.self_span.filter(|_| !writes).map(|span| FixIt {
                        span,
                        replacement: tw.to_string(),
                    });
                    let advice = if writes {
                        format!(
                            ". The body writes through `self`, so declaring `{tw}` alone \
                             does not compile: move the write out of this method, or \
                             give the trait method a `mut ref self` receiver"
                        )
                    } else {
                        format!(". Declare `{tw}`")
                    };
                    found.push((
                        format!(
                            "impl method '{type_name}.{name}' takes its receiver as `{iw}`, but \
                             '{trait_name}.{name}' declares `{tw}`: an impl's mode may be \
                             weaker than the trait's, never stronger (core-semantics.md \
                             §4.7){advice}",
                            name = method.name,
                        ),
                        span,
                        fix,
                    ));
                }
            }
            let Some(tm) = tm else {
                continue;
            };
            for (tp, ip) in tm.params.iter().zip(&method.params) {
                // A bare parameter borrows (D5, core-semantics.md §4.1; a
                // `Copy` one is a copy, which is no stronger), so it ranks
                // with `ref`; only `own` takes the value. Read by its type
                // alone, a bare `other: i64` against `PartialEq`'s `other:
                // ref Rhs` was refused as by-value (B-2026-11-17-20).
                let rank = |p: &Param| {
                    if p.is_own {
                        (0, "owned")
                    } else {
                        match param_rank(&p.ty) {
                            (0, _) => (2, "ref"),
                            r => r,
                        }
                    }
                };
                let (tr, tw) = rank(tp);
                let (ir, iw) = rank(ip);
                if ir >= tr {
                    continue;
                }
                let pname = ip.name().unwrap_or("_").to_string();
                // A `mut ref` parameter the body writes through keeps the
                // write's refusal after the rewrite (B-2026-11-16-293).
                let writes = matches!(ip.ty.kind, TypeKind::MutRef(_) | TypeKind::MutSlice(_))
                    && body_writes_through(
                        &method.body,
                        &|e| matches!(&e.kind, ExprKind::Identifier(n) if *n == pname),
                        &mut_self_methods,
                    );
                // Rewrite only the mode prefix: the span from the impl type's
                // start up to its inner type, or an insertion when the impl
                // parameter is owned.
                let fix = match (&ip.ty.kind, mode_prefix(tw)) {
                    (TypeKind::MutRef(inner), Some(prefix)) => Some(FixIt {
                        span: Span {
                            length: inner.span.offset.saturating_sub(ip.ty.span.offset),
                            ..ip.ty.span
                        },
                        replacement: prefix.to_string(),
                    }),
                    (TypeKind::Ref(_) | TypeKind::MutRef(_) | TypeKind::MutSlice(_), _) => None,
                    // `s: own String` against a borrowed `s`: the `own` goes
                    // (a bare parameter borrows, §4.1), or becomes `mut ref`.
                    // Inserting before the type would leave `own ref String`.
                    (_, Some(prefix)) if ip.is_own && ip.ty.span.offset >= 4 => Some(FixIt {
                        span: Span {
                            offset: ip.ty.span.offset - 4,
                            length: 4,
                            column: ip.ty.span.column.saturating_sub(4),
                            ..ip.ty.span
                        },
                        replacement: if prefix == "ref " {
                            String::new()
                        } else {
                            prefix.to_string()
                        },
                    }),
                    (_, Some(prefix)) => Some(FixIt {
                        span: Span {
                            length: 0,
                            ..ip.ty.span
                        },
                        replacement: prefix.to_string(),
                    }),
                    (_, None) => None,
                }
                .filter(|_| !writes);
                // A bare parameter borrows, and reads as `ref` here.
                let show = |m: &str, it: &str| match m {
                    "owned" => format!("takes {it} by value (`own`)"),
                    "ref" => format!("borrows {it}"),
                    m => format!("takes {it} as `{m}`"),
                };
                found.push((
                    format!(
                        "impl method '{type_name}.{name}' {}, but '{trait_name}.{name}' {}: \
                         an impl's mode may be weaker than the trait's, never stronger \
                         (core-semantics.md §4.7)",
                        show(iw, &format!("'{pname}'")),
                        show(tw, "it"),
                        name = method.name,
                    ),
                    ip.ty.span,
                    fix,
                ));
            }
        }
        self.trait_locked_params.extend(locked);
        for (message, span, fix) in found {
            match fix {
                Some(fix) => self.type_error_with_fix_it(
                    message,
                    span,
                    TypeErrorKind::ImplModeStrongerThanTrait,
                    fix,
                ),
                None => self.type_error(message, span, TypeErrorKind::ImplModeStrongerThanTrait),
            }
        }
    }

    /// B-2026-10-27-9: an impl method's signature is the trait method's, read
    /// at this impl: `Self` is the impl's type, `Self.A` the impl's own
    /// `type A = …`, the trait's generics the impl's trait arguments, and the
    /// method's generics the impl method's, by position. A caller going
    /// through a bound types the call from the trait, so an impl that returns
    /// or takes something else is unsound (an `Option[i64]` read as an
    /// `Option[bool]`). Modes are §4.7's check; this one compares the types
    /// under them, and only where both sides are known, so a projection or an
    /// `impl Trait` against a concrete type is left alone. An impl's
    /// associated type the trait does not declare is refused here too.
    fn check_impl_signatures_match_trait(
        &mut self,
        imp: &ImplBlock,
        trait_name: &str,
        full_target: &Type,
        gp: &[String],
    ) {
        let Some(tdef) = self.find_trait_def(trait_name).cloned() else {
            return;
        };
        let type_name = match &imp.target_type.kind {
            TypeKind::Path(p) => p.segments.last().cloned().unwrap_or_default(),
            _ => String::new(),
        };
        let declared: Vec<String> = tdef
            .items
            .iter()
            .filter_map(|it| match it {
                TraitItem::AssocType(a) => Some(a.name.clone()),
                _ => None,
            })
            .collect();
        let mark = (self.errors.len(), self.warnings.len());
        let mut bindings: Vec<(String, Type)> = Vec::new();
        let mut found: Vec<(String, Span)> = Vec::new();
        for item in &imp.items {
            let ImplItem::AssocType(b) = item else {
                continue;
            };
            if !declared.contains(&b.name) {
                // A name close to a declared associated type the
                // impl does not already bind is that type mistyped;
                // name it. No rename fix: the binding carries no
                // name span to anchor one.
                let names: Vec<&str> = declared.iter().map(String::as_str).collect();
                let near = crate::edit_distance::suggest_similar(&b.name, &names).filter(|near| {
                    !imp.items
                        .iter()
                        .any(|it| matches!(it, ImplItem::AssocType(other) if other.name == *near))
                });
                let help = match near {
                    Some(near) => format!("; did you mean '{near}'?"),
                    None => String::new(),
                };
                found.push((
                    format!(
                        "impl of trait '{trait_name}' for '{type_name}' defines associated \
                         type '{}', which '{trait_name}' does not declare{help}",
                        b.name
                    ),
                    b.span,
                ));
            } else if b.generic_params.is_none() {
                // `type Output = Self` is the impl's type.
                let mut scope = gp.to_vec();
                scope.push("Self".to_string());
                let ty = self.lower_type_expr(&b.ty, &scope);
                bindings.push((b.name.clone(), ty));
            }
        }
        let trait_gp = Self::generic_param_names(&tdef.generic_params);
        let trait_args: Vec<Type> = imp
            .trait_name
            .as_ref()
            .and_then(|p| p.generic_args.as_ref())
            .map(|args| {
                args.iter()
                    .filter_map(|a| match a {
                        GenericArg::Type(t) => Some(self.lower_type_expr(t, gp)),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        // `impl From for Out { fn from(a: A) }` names its source in the
        // method rather than as the trait's argument: it is `From[A]`.
        let mut trait_args = trait_args;
        if trait_args.is_empty() && trait_gp.len() == 1 {
            let method = match trait_name {
                "From" => Some("from"),
                "TryFrom" => Some("try_from"),
                _ => None,
            };
            let source = method.and_then(|m| {
                imp.items.iter().find_map(|it| match it {
                    ImplItem::Method(f) if f.name == m => f.params.first().map(|p| p.ty.clone()),
                    _ => None,
                })
            });
            if let Some(te) = source {
                let t = self.lower_type_expr(&te, gp);
                trait_args.push(peel_mode(&t).clone());
            }
        }
        // Each comparison, with what to add when it fails.
        let mut checks: Vec<(String, Span, Type, Type, String)> = Vec::new();
        for item in &imp.items {
            let ImplItem::Method(method) = item else {
                continue;
            };
            let Some(tm) = tdef.items.iter().find_map(|it| match it {
                TraitItem::Method(m) if m.name == method.name => Some(m),
                _ => None,
            }) else {
                continue;
            };
            let name = &method.name;
            if tm.params.len() != method.params.len() {
                found.push((
                    format!(
                        "impl method '{type_name}.{name}' takes {} parameter(s), but \
                         '{trait_name}.{name}' declares {}",
                        method.params.len(),
                        tm.params.len(),
                    ),
                    method.span,
                ));
                continue;
            }
            let tm_gp = Self::generic_param_names(&tm.generic_params);
            let im_gp = Self::generic_param_names(&method.generic_params);
            let mut trait_scope: Vec<String> = vec!["Self".to_string()];
            trait_scope.extend(trait_gp.iter().cloned());
            trait_scope.extend(tm_gp.iter().cloned());
            let mut impl_scope: Vec<String> = gp.to_vec();
            impl_scope.extend(im_gp.iter().cloned());
            impl_scope.push("Self".to_string());
            let mut subs: HashMap<String, SubstValue> = HashMap::new();
            subs.insert("Self".to_string(), SubstValue::Type(full_target.clone()));
            for (p, a) in trait_gp.iter().zip(&trait_args) {
                subs.insert(p.clone(), SubstValue::Type(a.clone()));
            }
            // An omitted trait argument is its parameter's default, read at
            // this impl (`impl Add for M` is `impl Add[M] for M`).
            let omitted = tdef.generic_params.iter().flat_map(|g| &g.params);
            let mut defaulted: Vec<&str> = Vec::new();
            for param in omitted.skip(trait_args.len()) {
                if let Some(d) = &param.default {
                    defaulted.push(&param.name);
                    let lowered = self.lower_type_expr(d, &trait_scope);
                    let arg = at_impl(&lowered, &bindings, &subs);
                    subs.insert(param.name.clone(), SubstValue::Type(arg));
                }
            }
            for (p, q) in tm_gp.iter().zip(&im_gp) {
                subs.insert(p.clone(), SubstValue::Type(Type::TypeParam(q.clone())));
            }
            let read_trait = |this: &mut Self, t: &TypeExpr| {
                let lowered = this.lower_type_expr(t, &trait_scope);
                at_impl(&lowered, &bindings, &subs)
            };
            let read_impl = |this: &mut Self, t: &TypeExpr| {
                let lowered = this.lower_type_expr(t, &impl_scope);
                at_impl(&lowered, &bindings, &subs)
            };
            for (tp, ip) in tm.params.iter().zip(&method.params) {
                let want = read_trait(self, &tp.ty);
                let got = read_impl(self, &ip.ty);
                let pname = ip.name().unwrap_or("_").to_string();
                // A parameter typed by an omitted trait argument
                // (`rhs: own Rhs` under `impl Add for I`) takes another
                // type when the impl names it (`impl Add[D] for I`).
                let hint = match &tp.ty.kind {
                    TypeKind::Path(p)
                        if p.segments.len() == 1
                            && p.generic_args.is_none()
                            && defaulted.contains(&p.segments[0].as_str()) =>
                    {
                        let got = type_display(peel_mode(&got));
                        format!(". To take a `{got}`, implement `{trait_name}[{got}]`")
                    }
                    _ => String::new(),
                };
                checks.push((
                    format!("parameter '{pname}' of impl method '{type_name}.{name}'"),
                    ip.ty.span,
                    want,
                    got,
                    hint,
                ));
            }
            let want = tm
                .return_type
                .as_ref()
                .map_or(Type::Unit, |t| read_trait(self, t));
            let got = method
                .return_type
                .as_ref()
                .map_or(Type::Unit, |t| read_impl(self, t));
            let span = method.return_type.as_ref().map_or(method.span, |t| t.span);
            checks.push((
                format!("the return type of impl method '{type_name}.{name}'"),
                span,
                want,
                got,
                String::new(),
            ));
        }
        // Re-lowering for the comparison must not repeat what the trait's and
        // the impl's own lowering already reported.
        self.errors.truncate(mark.0);
        self.warnings.truncate(mark.1);
        for (what, span, want, got, hint) in checks {
            let (want, got) = (peel_mode(&want), peel_mode(&got));
            if sig_types_differ(want, got) {
                found.push((
                    format!(
                        "{what} is `{}`, but trait '{trait_name}' declares `{}` there: an impl \
                         method's signature is the trait's{hint}",
                        type_display(got),
                        type_display(want),
                    ),
                    span,
                ));
            }
        }
        for (message, span) in found {
            self.type_error(message, span, TypeErrorKind::TypeMismatch);
        }
    }

    /// The binding a missing `type A` takes when a trait method returns
    /// `Self.A` and the impl's method of that name writes its return type
    /// (an operator impl written before the operator traits declared their
    /// `Output`, B-2026-10-27-13): `type A = <that type>;`, inserted before
    /// the impl's first item.
    fn missing_assoc_type_fix(
        &mut self,
        imp: &ImplBlock,
        trait_name: &str,
        assoc: &str,
        gp: &[String],
    ) -> Option<FixIt> {
        let tdef = self.find_trait_def(trait_name)?;
        let returns_assoc = |m: &&TraitMethod| {
            matches!(
                m.return_type.as_ref().map(|t| &t.kind),
                Some(TypeKind::Path(p))
                    if p.segments.len() == 2 && p.segments[0] == "Self" && p.segments[1] == assoc
            )
        };
        let names: Vec<String> = tdef
            .items
            .iter()
            .filter_map(|it| match it {
                TraitItem::Method(m) => Some(&**m),
                _ => None,
            })
            .filter(returns_assoc)
            .map(|m| m.name.clone())
            .collect();
        let ret = imp.items.iter().find_map(|i| match i {
            ImplItem::Method(f) if names.contains(&f.name) => f.return_type.as_ref(),
            _ => None,
        })?;
        let first = imp.items.first().map(|i| match i {
            ImplItem::Method(f) => f.span,
            ImplItem::AssocType(b) => b.span,
        })?;
        let (errors, warnings) = (self.errors.len(), self.warnings.len());
        let ty = self.lower_type_expr(ret, gp);
        self.errors.truncate(errors);
        self.warnings.truncate(warnings);
        if matches!(ty, Type::Error | Type::AssocProjection { .. }) {
            return None;
        }
        let indent = " ".repeat(first.column.saturating_sub(1));
        Some(FixIt {
            span: Span { length: 0, ..first },
            replacement: format!("type {assoc} = {};\n{indent}", type_display(&ty)),
        })
    }

    /// Whether a bound of `method`'s `where` clause on a projection of
    /// `Self` (`where Self.Item: Ord`) fails for `self_type`. A projection
    /// that does not resolve to a concrete type counts as met.
    fn copied_default_bound_unmet(&mut self, method: &Function, self_type: &Type) -> bool {
        let Some(wc) = &method.where_clause else {
            return false;
        };
        let scope = vec!["Self".to_string()];
        let subs: HashMap<String, SubstValue> =
            std::iter::once(("Self".to_string(), SubstValue::Type(self_type.clone()))).collect();
        for constraint in &wc.constraints {
            // `where Self: Clone` (`Iterator.cycle`, B-2026-11-17-97): an
            // implementor that is not `Clone` has no `cycle`.
            if let WhereConstraint::TypeBound {
                type_name, bounds, ..
            } = constraint
            {
                if type_name == "Self"
                    && bounds.iter().any(|b| {
                        b.path
                            .last()
                            .is_some_and(|name| !self.type_satisfies_bound(self_type, name))
                    })
                {
                    return true;
                }
                continue;
            }
            let WhereConstraint::ProjectionBound {
                projection, bounds, ..
            } = constraint
            else {
                continue;
            };
            let lowered = self.lower_type_expr(projection, &scope);
            let resolved = self.resolve_assoc_projections(&substitute_type_params(&lowered, &subs));
            if matches!(
                resolved,
                Type::AssocProjection { .. } | Type::TypeParam(_) | Type::TypeVar(_) | Type::Error
            ) || super::types::contains_type_param(&resolved)
            {
                continue;
            }
            for bound in bounds {
                if let Some(name) = bound.path.last() {
                    if !self.type_satisfies_bound(&resolved, name) {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn check_impl_block(&mut self, imp: &ImplBlock) {
        let saved_impl_span = self
            .current_impl_span
            .replace(SpanKey::from_span(&imp.span));
        self.check_impl_block_inner(imp);
        self.current_impl_span = saved_impl_span;
    }

    /// v2 core §4.3: a `shared` type's methods take a borrowed `self` only.
    /// A handle is never consumed by a call, and its `mut` fields are written
    /// through any handle (§6.2), so `own self` and `mut ref self` have
    /// nothing to say. A trait impl keeps the trait's modes (§4.7). A `sync`
    /// type's methods take a borrowed `self` "for the same reason" (design.md
    /// § `sync struct`, B-2026-11-04-72); its `mut ref self` has its own
    /// error (`ParMutSelfReceiver`), so only `own self` is reported here.
    fn check_core_shared_receivers(&mut self, imp: &ImplBlock, type_name: &str) {
        let shared = self.env.structs.get(type_name).is_some_and(|s| s.is_shared)
            || self.env.enums.get(type_name).is_some_and(|e| e.is_shared);
        let sync = self.env.structs.get(type_name).is_some_and(|s| s.is_par)
            || self.env.enums.get(type_name).is_some_and(|e| e.is_par);
        if !shared && !sync {
            return;
        }
        let kind = if sync { "sync" } else { "shared" };
        for item in &imp.items {
            let ImplItem::Method(f) = item else { continue };
            if f.stdlib_origin {
                continue;
            }
            let written = if f.self_is_own {
                "own self"
            } else if !sync && matches!(f.self_param, Some(SelfParam::MutRef)) {
                "mut ref self"
            } else {
                continue;
            };
            let Some(span) = f.self_span else { continue };
            let why = if sync {
                "a call never consumes a handle, and state changes through `Atomic[T]` and \
                 `Mutex[T]` fields, whose methods take a borrowed `self` (design.md § `sync \
                 struct`)"
            } else {
                "a call never consumes a handle, and `mut` fields are written through any \
                 handle (core semantics §4.3)"
            };
            self.type_error_with_fix_it(
                format!(
                    "method '{}' of the {kind} type '{type_name}' takes `{written}`, but a \
                     {kind} type's methods take a borrowed `self` only: {why}. Write `self`",
                    f.name
                ),
                span,
                TypeErrorKind::TypeMismatch,
                FixIt {
                    span,
                    replacement: "self".to_string(),
                },
            );
        }
    }

    fn check_impl_block_inner(&mut self, imp: &ImplBlock) {
        // Variance markers are legal only on stdlib struct/enum
        // declarations (design.md § Variance) — never on impl blocks.
        self.reject_user_variance_markers(&imp.generic_params, false);

        // Through a non-generic alias to the type it names: `impl Wrap` on
        // `type Wrap = W` is `W`'s, and its `self` a `W` (B-2026-11-04-50).
        let type_name = match &imp.target_type.kind {
            TypeKind::Path(p) => {
                self.unaliased_type_name(&p.segments.last().cloned().unwrap_or_default())
            }
            // A trait impl for a tuple, registered under `Tuple`
            // (B-2026-11-21-30); an inherent one is refused there.
            TypeKind::Tuple(_) if imp.trait_name.is_some() => "Tuple".to_string(),
            // A trait impl for a raw pointer, registered under `*mut` /
            // `*const` (B-2026-11-21-81); an inherent one is refused there.
            TypeKind::Pointer { is_mut, .. } if imp.trait_name.is_some() => {
                if *is_mut { "*mut" } else { "*const" }.to_string()
            }
            _ => return,
        };
        // Slice 1b: `env_add_impl` already emitted
        // `E_OPAQUE_TYPE_NO_INHERENT_OR_TRAIT_IMPLS` for impls on opaque
        // foreign types and skipped registration. Silently skip method-body
        // checking here too so the user sees one focused diagnostic, not a
        // cascade of `self`-argument REQUIRES_INDIRECTION + missing-supertrait
        // noise from the unregistered impl.
        if self.env.opaque_foreign_types.contains(&type_name) {
            return;
        }
        // Lint-level slice 4b — push the impl block's lint overrides
        // so per-method `check_function` calls inherit the impl's
        // overrides via the cascade, and so they cover the impl's own
        // header, lowered below: `#[allow(deprecated)] impl Old`
        // (B-2026-11-19-20). Popped at the end of the impl.
        self.lint_override_stack.push(imp.lint_overrides.clone());
        if self.cli_lint_overrides.strict_core && imp.trait_name.is_none() {
            self.check_core_shared_receivers(imp, &type_name);
        }
        // Validate inline bounds and where clause on the impl block itself
        let gp = Self::generic_param_names(&imp.generic_params);

        // `impl Tr for u8 { fn m(self) -> Self { self + self } }` — a trait
        // impl on a PRIMITIVE target. Hand-building `Named { name: "u8" }`
        // leaves `self` non-numeric inside the body, so `self + self` errors
        // "arithmetic operator requires numeric type, found 'u8'". Lower the
        // target type instead: for a scalar primitive that yields
        // `Type::UInt(U8)` / `Type::Int(I64)` / `Type::Float(_)` / … so the
        // body's `self` is recognized as numeric. Struct / enum / generic
        // targets keep the by-name `Named { type_name }` shape they relied on
        // (lowering a generic target would fold in `target_args` and shift
        // existing behavior). B-2026-07-03-5.
        //
        // S6c-12: a CONCRETE handle-backed container target (`impl Trait for
        // Column[i64]` / `Tensor[i64, [n]]`) is the one exception that KEEPS
        // its element args. The Column/Tensor reduction intercepts in
        // `infer_method_call` key on `args.len() == 1` to compute a builtin
        // method's return type; with `self` erased to `Column[]` a body call
        // like `self.sum()` misses the intercept and stays the abstract trait
        // return `T`, so `self.sum() + self.sum()` errors "found 'T'". Scoped
        // to fully-concrete Column/Tensor so user-struct/enum/generic impls
        // (whose empty-args shape the comment above protects) are untouched.
        let self_type = {
            let lowered = self.lower_type_expr(&imp.target_type, &gp);
            match &lowered {
                // `String` too: its own variant, which the `Named` fallback
                // below would replace with a type no `String` annotation
                // names (`Chars { s: self }` in `impl String` then failed
                // "expected 'ref String', found 'String'").
                Type::Int(_)
                | Type::UInt(_)
                | Type::Float(_)
                | Type::Bool
                | Type::Char
                | Type::Str => lowered,
                // A CONCRETE BUILTIN CONTAINER head keeps its args, because
                // for a container the args ARE the element types the body
                // needs: `impl Trait for Column[i64]` must keep `i64` or the
                // reduction intercept in `infer_method_call` misses and
                // `self.sum()` stays the abstract trait return `T`; `impl
                // Trait for Vec[i64]` must keep it or `for x in self` types
                // the element `T` and the fold errors "cannot mix i64 and T";
                // `impl Trait for Slice[i64]` must keep it or `self[0]` is
                // rejected outright (B-2026-08-17-44).
                //
                // `impl_head_keeps_type_args` is shared with
                // `make_impl_method_function`, which synthesizes the `self`
                // param codegen registers its side-tables from — the two used
                // to carry hand-mirrored name lists and had drifted. Read its
                // doc before adding a head here.
                Type::Named { name, args }
                    if crate::impl_dispatch::impl_head_keeps_type_args(name)
                        && !args.is_empty()
                        && args.iter().all(type_is_fully_concrete) =>
                {
                    lowered.clone()
                }
                // The three builtin containers that lower to a DEDICATED
                // `Type` variant instead of to `Named` — `Slice[i64]`,
                // `Array[i64, 3]`, `Vector[f32, 4]`. For these the fallback
                // did more than erase args: it replaced the VARIANT with
                // `Named { name: "Slice" }`, so every consumer that matches
                // on the variant (the index rule, slice method dispatch,
                // element-type reads) stopped recognizing `self` as a slice
                // at all. Same concreteness guard; the three names are in the
                // shared list too, for the by-name codegen half.
                Type::Slice { .. } | Type::Array { .. } | Type::Vector { .. }
                    if type_is_fully_concrete(&lowered) =>
                {
                    lowered.clone()
                }
                // The library's `impl[T] Slice[T]`, on the MIR pipeline only
                // (`env_add_impl` registers it there alone).
                Type::Slice { .. } if self.library_methods_from_source => lowered.clone(),
                // A trait impl for a fixed array over its own params
                // (`impl[T, const N: i64] Sum for Array[T, N]`): `self` is
                // the array, whose element and length the body reads
                // (B-2026-11-26-68).
                Type::Array { .. }
                    if self.library_methods_from_source && imp.trait_name.is_some() =>
                {
                    lowered.clone()
                }
                // B-2026-08-07-8 — a `shared`/`par` target keeps its
                // `Type::Shared`. `lower_type_expr` already produced it (the
                // bare struct name of a `shared struct S` lowers to
                // `Type::Shared(S)`, deliberately distinct from
                // `Type::Named { name: "S" }` so consumers can match
                // shared-ness off the type); the fallback below then
                // overwrote it with the `Named` form, so `self` was typed as
                // a DIFFERENT type from every annotation naming the same
                // struct.
                //
                // The two render identically — `Type::Shared(n)` displays as
                // `n` — which is why the symptom reads as the nonsense
                // "expected 'Inner', found 'Inner'" when the parameter is
                // by-value, and as "expected 'ref Inner', found 'Inner'"
                // when it is a borrow. Nothing about borrows was actually
                // involved.
                //
                // Safe to preserve here because the fallback exists to ERASE
                // GENERIC ARGS (so `impl Foo[T]`'s `self` is `Foo`, not
                // `Foo[T]`), and a shared struct is non-generic at v1 — see
                // `Type::Shared`'s own doc. There are no args to erase.
                Type::Shared(_) => lowered.clone(),
                // A concrete tuple is its own type (B-2026-11-21-30).
                // A generic tuple's too: its `self` is a tuple of the
                // impl's params, whose parts the body reads.
                Type::Tuple(_) => lowered.clone(),
                // So is a raw pointer to a concrete type (B-2026-11-21-81).
                Type::Pointer { inner, .. } if type_is_fully_concrete(inner) => lowered.clone(),
                // On the MIR pipeline, a generic target that NESTS its
                // params (`impl[T] Option[Option[T]]`) keeps its args. Erased
                // to `Option`, `self` gives a `match` binding no type at all,
                // so `Some(inner) => inner` checked against anything; the
                // erasure is a legacy-codegen protocol the MIR does not use.
                // A target whose args are all bare params (`Option[T]`) is
                // left to `current_impl_target` below, as before.
                Type::Named { args, .. }
                    if self.library_methods_from_source
                        && !args.is_empty()
                        && !args.iter().all(|a| matches!(a, Type::TypeParam(_)))
                        && !args.iter().all(type_is_fully_concrete) =>
                {
                    lowered.clone()
                }
                // On the MIR pipeline, a generic impl on a library collection
                // (`impl[T] Vec[T]`) keeps its args too: the collection's
                // method table reads its element type off them, so an erased
                // `Vec` has no `len`.
                Type::Named { name, args }
                    if self.library_methods_from_source
                        && !args.is_empty()
                        && !matches!(name.as_str(), "Option" | "Result")
                        && crate::impl_dispatch::impl_head_keeps_type_args(name) =>
                {
                    lowered.clone()
                }
                // The library's `impl[T] Mutex[T]`, on the MIR pipeline: its
                // `lock` stores `ref self` in a `MutexGuard[T]`, which an
                // erased `Mutex` does not match (B-2026-10-19-23). So do
                // `impl[T] Receiver[T]` and `Sender[T]`, whose `recv_timeout`
                // and `send_timeout` pass `self` to the `select` functions.
                Type::Named { name, args }
                    if self.library_methods_from_source
                        && matches!(name.as_str(), "Mutex" | "Receiver" | "Sender")
                        && !args.is_empty() =>
                {
                    lowered.clone()
                }
                // B-2026-09-27-115 / B-2026-10-01-48 — a CONCRETE impl on a
                // user generic type (`impl G[String]`, `impl Bx[R]`) keeps
                // its args. There is no impl param for the erasure to
                // protect, and the body needs them: erased to `G`, a payload
                // binding is the declared `T` (no `len`, no field, `let w = v`
                // cannot infer it) and `self.n()` misses the methods
                // registered on `G[String]`. The erasure was kept off the v2
                // pipelines for legacy codegen, deleted at M3; the checker
                // without the library kept it, and refused a default body's
                // `self.req()` that `karac check` accepts (B-2026-11-15-156).
                Type::Named { name, args }
                    if !args.is_empty()
                        && args.iter().all(type_is_fully_concrete)
                        && (self
                            .env
                            .enums
                            .get(name)
                            .is_some_and(|e| e.generic_params.len() == args.len())
                            || self
                                .env
                                .structs
                                .get(name)
                                .is_some_and(|s| s.generic_params.len() == args.len())) =>
                {
                    lowered.clone()
                }
                // A blanket impl's `self` is a value of the impl's own
                // parameter (`impl[S: Store] Counter for S`), so its methods
                // are the bounds' (B-2026-11-08-32). As `Named { "S" }` it
                // matched no impl and every call on it typed as an error in
                // silence.
                Type::TypeParam(p) if gp.contains(p) => lowered.clone(),
                // `impl Serialize for Str`: `self` is the view every `Str`
                // annotation names, not a `Named { "Str" }` none does
                // (B-2026-11-20-26).
                Type::Named { name, args } if name == "StringSlice" && args.is_empty() => {
                    lowered.clone()
                }
                _ => Type::Named {
                    name: type_name.clone(),
                    args: Vec::new(),
                },
            }
        };

        // B-2026-09-28-73 — the target WITH its args, for as long as the
        // fallback above erased them; see `current_impl_target`. Only for a
        // GENERIC impl, whose args are all the impl's own params: a concrete
        // `impl G[R]` keeps rejecting `return self` from `-> G[R]`, because
        // codegen's receiver protocol for that spelling fails module
        // verification (B-2026-09-27-115 withdrew the same widening).
        let full_target = self.lower_type_expr(&imp.target_type, &gp);
        let impl_target = match (&self_type, &full_target) {
            (
                Type::Named { name, args },
                Type::Named {
                    args: full_args, ..
                },
            ) if args.is_empty()
                && !full_args.is_empty()
                && full_args.iter().all(|a| matches!(a, Type::TypeParam(_)))
                && name == &type_name =>
            {
                Some(full_target.clone())
            }
            _ => None,
        };
        let saved_impl_target = std::mem::replace(&mut self.current_impl_target, impl_target);
        // B-2026-10-05-91 — the concrete half of the same erasure: `impl
        // Bx[i64]` erases `self` to `Bx` as well, and its field reads need
        // the `i64` back. Every arg must be concrete, so no impl parameter
        // can leak into a field's type through it.
        let concrete_impl_target = match (&self_type, &full_target) {
            (
                Type::Named { name, args },
                Type::Named {
                    args: full_args, ..
                },
            ) if args.is_empty()
                && !full_args.is_empty()
                && full_args.iter().all(type_is_fully_concrete)
                && name == &type_name =>
            {
                Some(full_target.clone())
            }
            _ => None,
        };
        let saved_concrete_impl_target =
            std::mem::replace(&mut self.current_concrete_impl_target, concrete_impl_target);

        self.validate_all_bounds(&imp.generic_params, &imp.where_clause, &gp);

        // Check that trait impls provide all required associated types,
        // and that all supertrait impls exist for the same target type.
        if let Some(ref trait_path) = imp.trait_name {
            let trait_name = trait_path.segments.last().cloned().unwrap_or_default();
            // `impl MarkerTrait for T { fn ... }` — the body of an impl
            // for a marker trait must be empty. Per design.md § Marker
            // Traits.
            if self.env.marker_traits.contains(&trait_name) {
                let has_items = imp
                    .items
                    .iter()
                    .any(|item| matches!(item, ImplItem::Method(_) | ImplItem::AssocType(_)));
                if has_items {
                    self.type_error(
                        format!(
                            "error[E_MARKER_IMPL_HAS_METHOD]: impl of marker trait \
                             '{trait_name}' cannot contain methods or items; \
                             the body must be empty"
                        ),
                        imp.span,
                        TypeErrorKind::TypeMismatch,
                    );
                }
            }
            // `impl TraitAlias for T` is rejected at v1: trait aliases are
            // not implementable directly. Per design.md § Trait Aliases —
            // implement each component trait separately. The bound list is
            // copy-pasted into the diagnostic so the user can apply the
            // workaround inline.
            if self.is_trait_alias(&trait_name) {
                let bound_list = self
                    .trait_alias_bound_list(&trait_name)
                    .unwrap_or_else(|| "<bounds>".to_string());
                self.type_error(
                    format!(
                        "error[E_IMPL_TRAIT_ALIAS]: cannot implement trait alias \
                         '{trait_name}'; implement each component trait \
                         separately: `{bound_list}`"
                    ),
                    imp.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
            if self.cli_lint_overrides.strict_core {
                self.check_impl_modes_not_stronger(imp, &trait_name);
                self.check_impl_defines_required_methods(imp, &trait_name);
                self.check_impl_holds_only_trait_items(imp, &trait_name);
                self.check_impl_signatures_match_trait(imp, &trait_name, &full_target, &gp);
            }
            if let Some(trait_info) = self.env.traits.get(&trait_name).cloned() {
                let provided: HashSet<String> = imp
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        ImplItem::AssocType(binding) => Some(binding.name.clone()),
                        _ => None,
                    })
                    .collect();
                for required in &trait_info.assoc_types {
                    if !provided.contains(required) {
                        let message = format!(
                            "impl of trait '{}' is missing associated type '{}'",
                            trait_name, required
                        );
                        match self.missing_assoc_type_fix(imp, &trait_name, required, &gp) {
                            Some(fix) => self.type_error_with_fix_it(
                                message,
                                imp.span,
                                TypeErrorKind::MissingField,
                                fix,
                            ),
                            None => self.type_error(message, imp.span, TypeErrorKind::MissingField),
                        }
                    }
                }
                // Supertrait constraint: every supertrait of `trait_name` must
                // have an impl for the same target type. Theme-4 deviation:
                // when `imp` is specialized (`impl Foo for Bar[i32]`), the
                // ideal supertrait check would require `impl SuperFoo for
                // Bar[i32]` specifically; currently we accept either a
                // matching specialized supertrait OR a generic-on-name
                // supertrait. Tightening is out of scope until a real
                // specialized-with-supertrait case appears.
                // A `#[derive(..)]` on the target counts: it generates the
                // impl at the type's definition (design.md § Derivable
                // Traits), so `#[derive(PartialEq, Eq)]` plus a hand-written
                // `impl PartialOrd` / `impl Ord` is a complete set.
                for supertrait in &trait_info.supertraits {
                    // `CrossTask` is computed, never implemented (design.md
                    // § `CrossTask`): the target must hold no task-local value.
                    if supertrait == "CrossTask" {
                        if let Err(path) = crate::cross_task_safe::is_cross_task_safe_with(
                            &self_type,
                            &self.env.structs,
                            &self.env.enums,
                        ) {
                            let at = if path.path.is_empty() {
                                String::new()
                            } else {
                                format!(" (through {})", path.path.join(", "))
                            };
                            self.type_error(
                                format!(
                                    "error[E_NOT_CROSS_TASK]: impl {trait_name} for {type_name} \
                                     requires `{type_name}: CrossTask`, but it holds `{}`{at}, \
                                     which cannot cross a task boundary",
                                    path.unsafe_leaf
                                ),
                                imp.span,
                                TypeErrorKind::MissingSupertrait,
                            );
                        }
                        continue;
                    }
                    let derived = |set: &HashSet<String>| set.contains(supertrait.as_str());
                    let has_impl = self.env.impls.iter().any(|info| {
                        info.trait_name.as_deref() == Some(supertrait.as_str())
                            && info.target_type == type_name
                    }) || self
                        .env
                        .structs
                        .get(&type_name)
                        .is_some_and(|info| derived(&info.derived_traits))
                        || self
                            .env
                            .enums
                            .get(&type_name)
                            .is_some_and(|info| derived(&info.derived_traits))
                        || self
                            .env
                            .distinct_types
                            .get(&type_name)
                            .is_some_and(|set| set.contains(supertrait.as_str()))
                        // A primitive or `String` has its builtin impls
                        // (`Clone`, `Copy`, `Display`, ...) with no entry in
                        // the impl table.
                        || (matches!(
                            self_type,
                            Type::Int(_)
                                | Type::UInt(_)
                                | Type::Float(_)
                                | Type::Bool
                                | Type::Char
                                | Type::Str
                        ) && self.type_satisfies_bound(&self_type, supertrait));
                    if !has_impl {
                        let message = format!(
                            "impl {} for {} requires impl {} for {}",
                            trait_name, type_name, supertrait, type_name
                        );
                        match Self::partial_ord_from_ord_fix(
                            imp,
                            &trait_name,
                            supertrait,
                            &type_name,
                        ) {
                            Some(fix) => self.type_error_with_fix_it(
                                format!(
                                    "{message}: the order `cmp` gives is the partial order \
                                     too, so `partial_cmp` returns `Some(self.cmp(other))`"
                                ),
                                imp.span,
                                TypeErrorKind::MissingSupertrait,
                                fix,
                            ),
                            None => {
                                self.type_error(message, imp.span, TypeErrorKind::MissingSupertrait)
                            }
                        }
                    }
                }
            }
        }

        // Store assoc type bindings so `resolve_assoc_projections` can look
        // them up when substituting `T.Item` after `T` is solved to this type.
        let gp = Self::generic_param_names(&imp.generic_params);

        // Save outer bounds, merge in impl-level bounds. Method bodies see
        // both the impl's generic params and their own; `check_function`
        // further merges method-level bounds and restores after each method.
        let saved_bounds = self.enclosing_bounds.clone();
        let saved_param_sites = self.enclosing_param_sites.clone();
        self.note_param_sites(&imp.generic_params);
        for (name, bounds) in Self::collect_param_bounds(&imp.generic_params, &imp.where_clause) {
            self.enclosing_bounds.insert(name, bounds);
        }
        // A blanket impl's parameter implements the impl's own trait inside
        // it: `self.tag()` in `impl[T: Display] Shout for T` is `Shout`'s
        // `tag`, beside the methods of `T`'s declared bounds
        // (B-2026-11-04-49, B-2026-11-08-32).
        let mut blanket_bound = None;
        if let (Some(tr), TypeKind::Path(p)) = (&imp.trait_name, &imp.target_type.kind) {
            if let [param] = p.segments.as_slice() {
                if gp.contains(param) && p.generic_args.is_none() {
                    blanket_bound = Some((
                        param.clone(),
                        crate::ast::TraitBound {
                            path: tr.segments.clone(),
                            generic_args: tr.generic_args.clone(),
                            assoc_bindings: Vec::new(),
                            fn_sig: None,
                            span: tr.span,
                        },
                    ));
                }
            }
        }
        let saved_blanket_bound = std::mem::replace(&mut self.blanket_impl_bound, blanket_bound);
        let saved_assoc_eqs = self.enclosing_assoc_eqs.clone();
        self.enclosing_assoc_eqs
            .extend(self.collect_assoc_eqs(&imp.where_clause));
        let saved_proj_bounds = self.enclosing_proj_bounds.clone();
        self.enclosing_proj_bounds
            .extend(Self::collect_proj_bounds(&imp.where_clause));

        self.check_deprecated_trait_uses(
            imp.generic_params.as_ref(),
            imp.where_clause.as_ref(),
            imp.trait_name.as_ref(),
        );

        // GAT slice 7: cache the trait's AssocTypeDecl bounds keyed by
        // assoc-type name so the binding loop can enforce them at impl
        // site without re-walking program.items per binding. Empty when
        // the impl is inherent (no trait) or the named trait is unknown.
        //
        // GAT slice 8b carry-forwards (b) + (c): also cache the GAT
        // decl's per-param inline-bound list and the GAT decl's
        // where-clause so `resolve_assoc_projections` can discharge
        // them at projection-resolution time.
        //
        // TWO SOURCES, and the second one is the fix for B-2026-08-22-28.
        // `program.items` carries only the USER program, so a trait BAKED
        // from stdlib source was never found here — every bound it declared
        // (`type Hasher: Hasher`) was accepted and then silently unenforced,
        // while the identical shape on a user-declared trait was correctly
        // rejected with `E_GAT_BOUND_NOT_SATISFIED`. Accepting a bound and
        // not enforcing it is worse than rejecting it, because every impl
        // downstream is entitled to rely on it. `env.traits` holds the baked
        // decls (`TraitInfo::assoc_type_decls`), so falling back to it closes
        // the gap for both surfaces at once.
        //
        // OWNED rather than borrowed: the user-program half could hand out
        // `&'a AssocTypeDecl` tied to `self.program`, but the baked half
        // borrows `self.env`, which the per-binding loop below needs mutably.
        // Cloning a handful of small decls per impl is the cheap way to keep
        // both sources in one map.
        let trait_assoc_decls: HashMap<String, AssocTypeDecl> = imp
            .trait_name
            .as_ref()
            .and_then(|tp| tp.segments.last())
            .map(|tn| {
                let from_program: Option<HashMap<String, AssocTypeDecl>> =
                    self.program.items.iter().find_map(|it| match it {
                        Item::TraitDef(t) if t.name == *tn => Some(
                            t.items
                                .iter()
                                .filter_map(|it| match it {
                                    TraitItem::AssocType(decl) => {
                                        Some((decl.name.clone(), (**decl).clone()))
                                    }
                                    _ => None,
                                })
                                .collect(),
                        ),
                        _ => None,
                    });
                from_program.unwrap_or_else(|| {
                    self.env
                        .traits
                        .get(tn)
                        .map(|info| {
                            info.assoc_type_decls
                                .iter()
                                .map(|d| (d.name.clone(), d.clone()))
                                .collect()
                        })
                        .unwrap_or_default()
                })
            })
            .unwrap_or_default();
        let trait_assoc_bounds: HashMap<String, Vec<TraitBound>> = trait_assoc_decls
            .iter()
            .map(|(name, decl)| (name.clone(), decl.bounds.clone()))
            .collect();

        // `sync struct` / `sync enum` methods may not declare a `mut ref self`
        // receiver (design.md § Part 5b > "`ref self` receivers only"): `par`
        // values are always Arc with potential multiple holders, so the
        // exclusive mutable borrow `mut ref self` is never available.
        // Consuming `self` (drop one Arc handle) and `ref self` (shared read)
        // remain legal; exclusive mutation goes through `lock` blocks on
        // `Mutex[T]` fields. Inherent impls only — a trait impl's receiver
        // shape is fixed by the trait declaration, so rejecting it here would
        // misattribute the error to the impl site.
        let target_is_par = imp.trait_name.is_none()
            && (self.env.structs.get(&type_name).is_some_and(|i| i.is_par)
                || self.env.enums.get(&type_name).is_some_and(|i| i.is_par));

        for item in &imp.items {
            match item {
                ImplItem::Method(method) => {
                    if target_is_par && method.self_param == Some(SelfParam::MutRef) {
                        self.type_error(
                            format!(
                                "method `{m}` of the sync type `{tn}` cannot take a `mut ref \
                                 self` receiver: methods of a sync type take a borrowed \
                                 `self`, since a sync value may have many holders across \
                                 tasks and exclusive access is never available. Write \
                                 `self`, and change state through `Atomic[T]` methods or a \
                                 `Mutex[T]` field's lock guard",
                                m = method.name,
                                tn = type_name,
                            ),
                            method.span,
                            TypeErrorKind::ParMutSelfReceiver,
                        );
                    }
                    // The impl block's own generic params are in scope for
                    // every method body, associated functions included. Passing
                    // `&[]` here left them out, so a type param mentioned in an
                    // ASSOCIATED fn's signature lowered as `Named { name: "T",
                    // args: [] }` rather than `Type::TypeParam("T")` — the same
                    // fallthrough the GAT arm below documents. An instance
                    // method masked the gap (its `self_type` supplies `T`
                    // already bound), which is why this only ever surfaced on
                    // the no-receiver form: inside `impl[T: Ord] W[T]`, a
                    // `fn make(x: Vec[T]) -> W[T]` that called any method on a
                    // local `W` was rejected with the impl's OWN bound reported
                    // unsatisfied ("`T` does not implement `Ord`"), because
                    // `first_unsatisfied_bound` skips a `TypeParam` arg but
                    // discharges a `Named` one against the impl table.
                    // A default method copied in from its trait keeps the
                    // trait's spans, so it lies outside the impl block. Its
                    // `self.m()` is written against `Self: Trait` and means
                    // that trait's `m` (B-2026-11-04-40).
                    let copied_default = imp.trait_name.as_ref().filter(|_| {
                        method.span.offset < imp.span.offset
                            || method.span.offset >= imp.span.offset + imp.span.length
                    });
                    // A copied default whose `where Self.Item: Ord` this impl
                    // does not meet (`min` and `max` on an iterator of
                    // structs) cannot be called on it, and its body is
                    // written against that bound, so it is not checked
                    // (kata 2095).
                    if copied_default.is_some()
                        && self.copied_default_bound_unmet(method, &self_type)
                    {
                        continue;
                    }
                    let saved = std::mem::replace(
                        &mut self.current_default_trait,
                        copied_default.and_then(|t| t.segments.last().cloned()),
                    );
                    let impl_consts: Vec<(String, Type)> = imp
                        .generic_params
                        .iter()
                        .flat_map(|g| &g.params)
                        .filter_map(|p| match (p.is_const, &p.const_type) {
                            (true, Some(ct)) => {
                                Some((p.name.clone(), self.lower_type_expr(ct, &gp)))
                            }
                            _ => None,
                        })
                        .collect();
                    let saved_consts =
                        std::mem::replace(&mut self.current_impl_const_params, impl_consts);
                    self.check_function(method, Some(&self_type), &gp);
                    self.current_impl_const_params = saved_consts;
                    self.current_default_trait = saved;
                }
                ImplItem::AssocType(binding) => {
                    // GAT slice 5: extend the generic scope with the GAT's
                    // own params so the binding RHS like `Wrapper[U]` lowers
                    // `U` as `Type::TypeParam("U")` instead of falling
                    // through as `Named { name: "U", args: [] }`. The
                    // template now references both impl-side params
                    // (from `gp`) and GAT-side params (from
                    // `binding.generic_params`) uniformly; the resolver
                    // distinguishes the two via the `gat_params` list
                    // stored alongside the template.
                    let gat_params = Self::generic_param_names(&binding.generic_params);
                    let mut combined_scope = gp.clone();
                    combined_scope.extend(gat_params.iter().cloned());
                    let bound_ty = self.lower_type_expr(&binding.ty, &combined_scope);

                    // GAT slice 7: impl-site bound enforcement.
                    // The trait's GAT declaration may carry bounds
                    // (`type Mapped[U]: Trait`). At every impl site,
                    // the binding's lowered RHS must satisfy each
                    // declared bound. Per design.md the proof is
                    // structural: the RHS is provable to satisfy
                    // `Trait` for arbitrary GAT-param instantiation
                    // when the RHS's head type carries a generic-on-
                    // name impl of the bound trait (e.g.,
                    // `Vec[U]: Clone` via `impl[T] Clone for Vec[T]`).
                    // The TypeParam-RHS shape (`type Mapped = T`)
                    // proves via the impl's own `enclosing_bounds`
                    // on T.
                    if let Some(bounds) = trait_assoc_bounds.get(&binding.name) {
                        for bound in bounds {
                            let bound_trait = bound.path.last().cloned().unwrap_or_default();
                            if !self.gat_rhs_satisfies_bound(&bound_ty, &bound_trait) {
                                self.type_error(
                                    format!(
                                        "error[E_GAT_BOUND_NOT_SATISFIED]: \
                                         binding `type {} = {}` does not satisfy \
                                         declared GAT bound `{}: {}`",
                                        binding.name,
                                        type_display(&bound_ty),
                                        binding.name,
                                        bound_trait,
                                    ),
                                    binding.span,
                                    TypeErrorKind::TypeMismatch,
                                );
                            }
                        }
                    }

                    // GAT slice 8b: capture the GAT decl's per-param
                    // inline bounds + where-clause for projection-time
                    // discharge.
                    let trait_decl = trait_assoc_decls.get(&binding.name);
                    let param_bound_traits: Vec<Vec<String>> =
                        match trait_decl.and_then(|d| d.generic_params.as_ref()) {
                            Some(gp) => gp
                                .params
                                .iter()
                                .map(|p| {
                                    p.bounds
                                        .iter()
                                        .filter_map(|tb| tb.path.last().cloned())
                                        .collect()
                                })
                                .collect(),
                            None => Vec::new(),
                        };
                    let where_clause_clone = trait_decl.and_then(|d| d.where_clause.clone());

                    // A blanket impl's target is its own parameter, not a
                    // type (see `preregister_impl_assoc_types`).
                    if gp.contains(&type_name) {
                        continue;
                    }
                    let entry = crate::typechecker::env::ImplAssocTypeEntry {
                        ty: bound_ty,
                        gat_params,
                        param_bound_traits,
                        where_clause: where_clause_clone,
                    };
                    let key = (type_name.clone(), binding.name.clone());
                    // The type-keyed table holds one `Item` per type, and a
                    // collection's is its `IntoIterator` one (`T`); its
                    // `Iterable` one (`ref T`) is read through the trait
                    // (`trait_impl_assoc`), so it never displaces another
                    // trait's (B-2026-10-27-28).
                    if Self::impl_trait_is_iterable(imp) {
                        self.env.impl_assoc_types.entry(key).or_insert(entry);
                    } else {
                        self.env.impl_assoc_types.insert(key, entry);
                    }
                }
            }
        }

        self.enclosing_bounds = saved_bounds;
        self.enclosing_param_sites = saved_param_sites;
        self.blanket_impl_bound = saved_blanket_bound;
        self.enclosing_assoc_eqs = saved_assoc_eqs;
        self.enclosing_proj_bounds = saved_proj_bounds;
        self.current_impl_target = saved_impl_target;
        self.current_concrete_impl_target = saved_concrete_impl_target;
        self.lint_override_stack.pop();
    }

    /// A constant whose value is a bare number (`const CC: u8 = 200;`,
    /// `let BB: u64 = 18446744073709551615;`) holds it at its declared type,
    /// in typed HIR too: a method called straight on the constant
    /// (`CC.leading_zeros()`) builds its receiver from the value, and read
    /// it at the literal's `i64` (B-2026-11-07-56).
    fn literal_value_at_declared_type(&mut self, value: &Expr, declared: &Type) {
        let fits = match (&value.kind, declared) {
            (ExprKind::Integer(_, None), Type::Int(_) | Type::UInt(_))
            | (ExprKind::Float(_, None), Type::Float(_)) => true,
            (
                ExprKind::Unary {
                    op: UnaryOp::Neg,
                    operand,
                },
                _,
            ) if matches!(
                (&operand.kind, declared),
                (ExprKind::Integer(_, None), Type::Int(_))
                    | (ExprKind::Float(_, None), Type::Float(_))
            ) =>
            {
                self.record_expr_type(&operand.span, declared);
                self.record_node_type(operand.id, declared);
                true
            }
            _ => false,
        };
        if fits {
            self.record_expr_type(&value.span, declared);
            self.record_node_type(value.id, declared);
        }
    }

    /// A constant's list literal at a `Slice` (or an `Array`) of
    /// constants: each item checked at the element type, and the literal
    /// itself an `Array` of its length (B-2026-12-03-25).
    fn check_const_slice_literal(&mut self, e: &Expr, ty: &Type) {
        if let ExprKind::ArrayLiteral(items) = &e.kind {
            let element = match ty {
                Type::Slice { element, .. } | Type::Array { element, .. } => Some(element),
                _ => None,
            };
            if let Some(element) = element {
                for item in items {
                    self.check_const_slice_literal(item, element);
                }
                let at = Type::Array {
                    element: element.clone(),
                    size: super::types::ConstArg::Literal(items.len() as i64),
                };
                self.record_expr_type(&e.span, &at);
                self.record_node_type(e.id, &at);
                return;
            }
        }
        self.check_expr(e, ty);
        self.literal_value_at_declared_type(e, ty);
    }

    fn check_const_decl(&mut self, c: &ConstDecl) {
        let declared_ty = self.lower_type_expr(&c.ty, &[]);
        // B-2026-10-06-41: CHECK the value against the declared type
        // rather than inferring it bare and comparing afterwards. A bracket
        // literal takes its form from the expected type (design.md § Standard
        // Data Structures: "annotation drives the form"), so inferring it with
        // no expectation always produced the `Vec` default, and
        // `const LINES: Array[i64, 3] = [1, 2, 3];` was refused with
        // "expected 'Array[i64, 3]', found 'Vec[i64]'" -- the form a local
        // `let` and a module-level `let` both accept.
        // A `Slice` of constants, nested to any depth, is read-only static
        // data (design.md § Constants, B-2026-12-03-25): each list
        // literal at a `Slice` is an `Array` of its own length, which the
        // constant's static holds and a use views.
        let static_slice = const_slice_of_constants(&c.value, &declared_ty);
        if static_slice {
            self.check_const_slice_literal(&c.value, &declared_ty);
        } else {
            self.check_expr(&c.value, &declared_ty);
            self.literal_value_at_declared_type(&c.value, &declared_ty);
        }
        // Rust's `const NAMES: &[&str] = &["a", "b"]`, which `karac fix`
        // writes `Slice[Str] = [..]`: a constant's list literal is an
        // `Array` (design.md § Constants, "Allowed initializers"), so the
        // fix names its length (B-2026-11-15-14). The same holds for a list
        // literal at a `Slice` inside the constant's type, Rust's `const
        // FOLLOWS: [&[usize]; 5] = [&[1], &[0, 2], ..]`: rows of one length
        // make an `Array` of `Array`s, and rows that differ have no
        // constant form (B-2026-11-18-62).
        let shape = if static_slice {
            ConstSliceType::Same(String::new())
        } else {
            const_slice_literal_type(&c.ty, &c.value)
        };
        match shape {
            ConstSliceType::Same(_) => {}
            ConstSliceType::Array(array) => {
                let what = if matches!(c.value.kind, ExprKind::ByteStringLit(_)) {
                    "byte-string"
                } else {
                    "list"
                };
                self.type_error_with_fix_it(
                    format!(
                        "a constant's {what} literal is an `Array`, not a `Slice` (design.md \
                         § Constants): each use builds the value, and a `Slice` only views \
                         one; write `{array}`"
                    ),
                    c.ty.span,
                    TypeErrorKind::TypeMismatch,
                    FixIt {
                        span: c.ty.span,
                        replacement: array,
                    },
                );
            }
            ConstSliceType::Ragged(lengths) => {
                self.type_error(
                    format!(
                        "a constant's list literal is an `Array`, not a `Slice` (design.md \
                         § Constants): each use builds the value, and a `Slice` only views \
                         one; the lists inside `{}` differ in length ({lengths}), so no \
                         `Array` type holds them all and the table cannot be a constant: \
                         build it as {} with a `let` in the function that uses it",
                        c.name,
                        {
                            let owned = owned_type_text(&c.ty);
                            let article = if owned.starts_with(['A', 'E', 'I', 'O', 'U']) {
                                "an"
                            } else {
                                "a"
                            };
                            format!("{article} `{owned}`")
                        }
                    ),
                    c.ty.span,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
        // A constant has a value only when its initializer reaches one
        // without coming back to it (design.md § Constants,
        // B-2026-11-06-19): a cycle is refused once, at the first-declared
        // constant on it, before anything tries to build the value.
        if let Some((cycle, at)) = self.const_cycle(c) {
            if let Some(first) = cycle.first().filter(|f| **f == c.name) {
                let shown = cycle
                    .iter()
                    .map(|n| format!("`{n}`"))
                    .collect::<Vec<_>>()
                    .join(" -> ");
                self.type_error(
                    format!(
                        "constant `{first}` is defined through itself ({shown}), so it has \
                         no value; give one of them a value that does not name the others"
                    ),
                    at,
                    TypeErrorKind::TypeMismatch,
                );
            }
            return;
        }
        // The initializer is evaluated at compile time (design.md
        // § Constants), so one that overflows, divides by zero or shifts out
        // of range has no value and is refused here rather than panicking
        // at every use (B-2026-11-06-20). Shapes the evaluator does not fold
        // (floats, aggregates, casts) are left to the checks above.
        if matches!(
            declared_ty,
            Type::Int(_) | Type::UInt(_) | Type::Bool | Type::Char
        ) {
            if let Err(e) = self.eval_const_expr(&c.value, &declared_ty) {
                use super::const_eval::ConstEvalError as E;
                if matches!(
                    e,
                    E::Overflow { .. }
                        | E::UnaryOverflow { .. }
                        | E::DivByZero { .. }
                        | E::OutOfRange { .. }
                ) {
                    self.emit_const_eval_error(e);
                }
            }
        }
        // B-2026-10-22-19: the initializer must be a compile-time constant
        // (design.md § Constants, "Allowed initializers"). The module-binding
        // walker checks the shape; the flag turns off its special forms,
        // which are calls the spec does not admit.
        if self.cli_lint_overrides.strict_core {
            // A cell is mutable global state, and a `const` would build a fresh
            // one at every use, so it gets the answer a module `let` of a cell
            // gets rather than a constness error about its constructor.
            let ty_text = crate::formatter::render_type_expr(&c.ty);
            let cell = ty_text
                .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                .any(|w| MODULE_CELL_TYPES.contains(&w));
            if cell {
                self.type_error(
                    format!(
                        "error[E_MODULE_LET]: module-level `const {}` (a `{ty_text}`) is a \
                         cell, which is mutable global state, and Kāra has no mutable \
                         globals; module cells are not in 0.8 \
                         (design.md § Constants, \"No mutable globals\"), and a `const` \
                         would build a fresh one at every use\nhelp: create the value \
                         in `main` and pass it down to the functions that use it, \
                         gathering several into a context struct",
                        c.name,
                    ),
                    c.ty.span,
                    TypeErrorKind::ModuleLet,
                );
                return;
            }
            if self.refuse_heap_typed_binding(&c.name, &c.ty, &c.value, &declared_ty, false, true) {
                return;
            }
            let before = self.errors.len();
            self.const_init_strict = true;
            self.check_module_binding_init(&c.value, &c.name);
            self.const_init_strict = false;
            // A `String` nested in an `Array`, tuple or `Option` allocates
            // as surely as a bare one. The edit swaps each for `Str`, offered
            // once the initializer is known to be constant (literals then
            // take the `Str` the new annotation expects).
            if Self::const_type_nests_string(&declared_ty) {
                let fixed = super::types::type_display(&Self::const_type_with_str(&declared_ty));
                let message = format!(
                    "error[E_MODULE_BINDING_HEAP_TYPE]: constant '{}' is declared \
                     with type '{}', which holds a heap-allocated 'String'; a \
                     constant lives in the binary as data (design.md § Constants) \
                     — use 'Str' for constant text: '{}'",
                    crate::block_consts::source_name(&c.name),
                    super::types::type_display(&declared_ty),
                    fixed,
                );
                if self.errors.len() == before {
                    self.type_error_with_fix_it(
                        message,
                        c.ty.span,
                        TypeErrorKind::ModuleBindingHeapType,
                        crate::typechecker::FixIt {
                            span: c.ty.span,
                            replacement: fixed,
                        },
                    );
                } else {
                    self.type_error(message, c.ty.span, TypeErrorKind::ModuleBindingHeapType);
                }
            } else if let Some((owner, field)) = self.const_struct_field_string(&declared_ty) {
                // A struct whose field holds a `String` allocates as surely
                // as the `String` would (B-2026-11-06-23). No edit is
                // offered: the struct's own field type is what changes.
                if self.errors.len() == before {
                    self.type_error(
                        format!(
                            "error[E_MODULE_BINDING_HEAP_TYPE]: constant '{}' is declared \
                             with type '{}', whose field '{owner}.{field}' holds a \
                             heap-allocated 'String'; a constant lives in the binary as \
                             data (design.md § Constants) — give the field type 'Str', or \
                             build the value in a function",
                            crate::block_consts::source_name(&c.name),
                            super::types::type_display(&declared_ty),
                        ),
                        c.ty.span,
                        TypeErrorKind::ModuleBindingHeapType,
                    );
                }
            }
        }
    }

    /// A cycle of constants through `c`'s initializer: the constants from
    /// the first-declared one on the cycle round to it again, and the
    /// span in `c`'s initializer of the name that starts it.
    fn const_cycle(&self, c: &ConstDecl) -> Option<(Vec<String>, Span)> {
        let consts: HashMap<&str, &ConstDecl> = self
            .program
            .items
            .iter()
            .filter_map(|i| match i {
                Item::ConstDecl(d) => Some((d.name.as_str(), d)),
                _ => None,
            })
            .collect();
        let names_in = |e: &Expr| {
            let mut out: Vec<(String, Span)> = Vec::new();
            crate::span_visitor::for_each_expr(e, &mut |x: &Expr| {
                if let ExprKind::Identifier(n) = &x.kind {
                    if consts.contains_key(n.as_str()) {
                        out.push((n.clone(), x.span));
                    }
                }
            });
            out
        };
        // Depth-first from each name `c` uses, looking for `c`.
        fn reaches<'p>(
            from: &str,
            target: &str,
            consts: &HashMap<&str, &'p ConstDecl>,
            names_in: &dyn Fn(&Expr) -> Vec<(String, Span)>,
            path: &mut Vec<String>,
            seen: &mut HashSet<String>,
        ) -> bool {
            if from == target {
                return true;
            }
            if !seen.insert(from.to_string()) {
                return false;
            }
            let Some(d) = consts.get(from) else {
                return false;
            };
            for (n, _) in names_in(&d.value) {
                path.push(n.clone());
                if reaches(&n, target, consts, names_in, path, seen) {
                    return true;
                }
                path.pop();
            }
            false
        }
        for (n, at) in names_in(&c.value) {
            let mut path = vec![c.name.clone(), n.clone()];
            let mut seen = HashSet::new();
            if reaches(&n, &c.name, &consts, &names_in, &mut path, &mut seen) {
                // Rotate so the first-declared constant leads.
                let ring = &path[..path.len() - 1];
                let lead = ring
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, n)| {
                        consts.get(n.as_str()).map_or(usize::MAX, |d| d.span.offset)
                    })
                    .map_or(0, |(i, _)| i);
                let mut cycle: Vec<String> =
                    ring[lead..].iter().chain(&ring[..lead]).cloned().collect();
                cycle.push(cycle[0].clone());
                return Some((cycle, at));
            }
        }
        None
    }

    /// The first `(struct, field)` of a struct in `ty` (directly, or
    /// inside an `Array`, tuple or `Option`) whose field holds a `String`,
    /// through nested structs and the struct's type arguments.
    fn const_struct_field_string(&self, ty: &Type) -> Option<(String, String)> {
        fn walk(
            tc: &super::TypeChecker<'_>,
            ty: &Type,
            seen: &mut HashSet<String>,
        ) -> Option<Option<(String, String)>> {
            match ty {
                Type::Str => Some(None),
                Type::Array { element, .. } => walk(tc, element, seen),
                Type::Tuple(ts) => ts.iter().find_map(|t| walk(tc, t, seen)),
                Type::Named { name, args } if name == "Option" => {
                    args.iter().find_map(|t| walk(tc, t, seen))
                }
                Type::Named { name, args } => {
                    let info = tc.env.structs.get(name)?;
                    if !seen.insert(name.clone()) {
                        return None;
                    }
                    for (field, fty, _) in &info.fields {
                        let fty = match fty {
                            Type::TypeParam(p) => info
                                .generic_params
                                .iter()
                                .position(|g| g == p)
                                .and_then(|i| args.get(i))
                                .unwrap_or(fty),
                            other => other,
                        };
                        if let Some(inner) = walk(tc, fty, seen) {
                            return Some(Some(
                                inner.unwrap_or_else(|| (name.clone(), field.clone())),
                            ));
                        }
                    }
                    None
                }
                _ => None,
            }
        }
        walk(self, ty, &mut HashSet::new()).flatten()
    }

    /// True when `ty` holds a `String` inside an `Array`, tuple or `Option`
    /// (B-2026-10-22-19). A bare `String` is reported by
    /// `refuse_heap_typed_binding`; a struct's fields are walked by
    /// `const_struct_field_string`.
    fn const_type_nests_string(ty: &Type) -> bool {
        fn holds(ty: &Type) -> bool {
            match ty {
                Type::Str => true,
                Type::Array { element, .. } => holds(element),
                Type::Tuple(ts) => ts.iter().any(holds),
                Type::Named { name, args } if name == "Option" => args.iter().any(holds),
                _ => false,
            }
        }
        !matches!(ty, Type::Str) && holds(ty)
    }

    /// `ty` with each `String` reached by `const_type_nests_string` made `Str`.
    fn const_type_with_str(ty: &Type) -> Type {
        match ty {
            Type::Str => Type::Named {
                name: "Str".to_string(),
                args: vec![],
            },
            Type::Array { element, size } => Type::Array {
                element: Box::new(Self::const_type_with_str(element)),
                size: size.clone(),
            },
            Type::Tuple(ts) => Type::Tuple(ts.iter().map(Self::const_type_with_str).collect()),
            Type::Named { name, args } if name == "Option" => Type::Named {
                name: name.clone(),
                args: args.iter().map(Self::const_type_with_str).collect(),
            },
            other => other.clone(),
        }
    }

    /// Slice 4 + 5 of design.md § Module-Level Bindings (§1280-1297,
    /// §1284). Walks the binding's initializer expression and rejects
    /// any sub-shape that requires runtime evaluation (slice 4); when
    /// the binding carries an explicit `: TYPE` annotation, checks the
    /// initializer's type against it and rejects bare `String` per
    /// §1297; when no annotation is present, infers the binding's type
    /// from the initializer and stashes it in `env.constants` for
    /// use-site resolution (slice 5).
    /// `module_mut_binding` (B-2026-08-21-2). design.md § Module-Level State,
    /// "Profile gating": a module-level `let mut` is a **Warning** under the
    /// `lib` (default) profile, "suppress with `#[allow(module_mut_binding)]`".
    ///
    /// Scoped to the DEFAULT profile exactly as the table words it. `embedded`
    /// PERMITS the form outright — MMIO, DMA and static buffers are where the
    /// feature's core justification lives — so firing there would be a lint
    /// beyond its documented trigger, which is its own defect (the same rule
    /// `warn_redundant_suffix` follows). The table's `app` row is a hard error
    /// rather than a lint, and no `app` variant exists in `CompileProfile`
    /// yet, so that row is left unimplemented rather than approximated here;
    /// `kernel` likewise specifies an error, not this warning.
    ///
    /// The binding's own `lint_overrides` are pushed as the innermost cascade
    /// frame for the emit and popped immediately, which is what makes the
    /// suppression PER-BINDING rather than module-wide, as the spec requires.
    /// Scoping the frame to the emit alone (rather than the whole function)
    /// keeps `check_module_binding`'s early returns from leaking it.
    ///
    /// Anchored on `name_span` so the diagnostic underlines the binding name
    /// the `#[allow]` would attach to, not the whole `let … = …;`.
    fn warn_module_mut_binding(&mut self, b: &ModuleBinding) {
        if !b.is_mut {
            return;
        }
        if self.profile_config.profile != crate::manifest::CompileProfile::Default {
            return;
        }
        self.lint_override_stack.push(b.lint_overrides.clone());
        // EVERY TYPE NAMED HERE MUST RESOLVE, AND MUST RUN. `LazyLock` was
        // pulled from this menu when it turned out to be a check-only phantom
        // (B-2026-08-26-3) — recommending it sent the reader straight into
        // `undefined type 'LazyLock'` on the parameter form and a codegen error
        // on `.get()`, which is worse than saying nothing: a diagnostic that
        // names a fix is trusted precisely because the compiler is the thing
        // that would know. It is back because the type now ships — prelude
        // entry, interpreter arm, and codegen through the shared once-cell
        // engine, verified byte-identical under `--interp`, `karac run` and
        // `karac build`. `tests/cli.rs::
        // every_type_the_module_mut_binding_warning_names_actually_runs`
        // compiles AND RUNS one module-scope program per name, so a
        // recommendation that only survives `karac check` cannot re-enter this
        // menu; a name-resolves check would not have caught the original.
        self.type_lint_warning(
            format!(
                "module-level `let mut {}` is mutable global state. Prefer a \
                 context struct, `Mutex`, `Atomic`, `#[thread_local]`, \
                 `LazyLock`, or `OnceLock`; suppress per-binding with \
                 `#[allow(module_mut_binding)]`",
                b.name
            ),
            b.name_span,
            TypeErrorKind::ModuleMutBinding,
            "module_mut_binding",
        );
        self.lint_override_stack.pop();
    }

    fn check_module_binding(&mut self, b: &ModuleBinding) {
        if self.cli_lint_overrides.strict_core {
            self.refuse_module_binding(b);
            return;
        }
        self.warn_module_mut_binding(b);
        self.check_module_binding_decl(b);
    }

    /// B-2026-10-22-8: under strict check a module-level `let` or `let mut`
    /// is an error. design.md § Constants: "`const NAME: T = e;` declares a
    /// constant. It is the only value declared at module scope", and "There
    /// is no module-level `let mut`". That subsumes the `module_mut_binding`
    /// warning, whose menu names the module cells the spec defers, so it
    /// does not fire here.
    ///
    /// The binding is still checked first, so its initializer's own
    /// diagnostics come out as before. A `let` whose check added nothing is
    /// already a constant, and its fix-it rewrites `let NAME` to
    /// `const NAME: T`, taking `T` from the inferred type when the
    /// annotation was elided. A `let mut` has no mechanical repair: the
    /// value moves into `main`, and the spec's `main`-and-context pattern
    /// is what the help names.
    fn refuse_module_binding(&mut self, b: &ModuleBinding) {
        let before = self.errors.len();
        self.check_module_binding_decl(b);
        // A cell is mutable state however it is bound, and `const` would
        // build a fresh one at every use, so it gets the `let mut` answer.
        let ty_text = match &b.ty {
            Some(t) => Some(crate::formatter::render_type_expr(t)),
            None => self
                .env
                .constants
                .get(&b.name)
                .map(super::types::type_display),
        };
        let cell = ty_text.as_deref().and_then(|t| {
            t.split(|c: char| !c.is_alphanumeric() && c != '_')
                .find(|w| MODULE_CELL_TYPES.contains(w))
                .map(str::to_string)
        });
        if b.is_mut || cell.is_some() {
            let what = match &cell {
                Some(_) if !b.is_mut => format!(
                    "`let {}` (a `{}`) is",
                    b.name,
                    ty_text.as_deref().unwrap_or_default()
                ),
                _ => format!("`let mut {}` is", b.name),
            };
            self.type_error(
                format!(
                    "error[E_MODULE_LET]: module-level {what} mutable global state, and Kāra \
                     has no mutable globals (design.md § Constants, \"No mutable \
                     globals\")\nhelp: create the value in `main` and pass it down to the \
                     functions that use it, gathering several into a context struct"
                ),
                b.name_span,
                TypeErrorKind::ModuleLet,
            );
            return;
        }
        // B-2026-11-17-125: an initializer computed at run time cannot be a
        // `const`, so the help points at what holds such a value instead.
        // Judged by the `const` rules the fix would put it under: the
        // module-binding rules also take `Vec.new()` and its kin, which a
        // `const` refuses (B-2026-11-18-67).
        let computed = self.errors[before..]
            .iter()
            .any(|e| matches!(e.kind, TypeErrorKind::ModuleBindingEffectfulInit))
            || self.const_rules_refuse(&b.value, &b.name);
        if computed {
            self.type_error(
                format!(
                    "error[E_MODULE_LET]: module-level `let {}`: a value at module scope is a \
                     constant (design.md § Constants: `const NAME: T = e;` is the only value \
                     declared at module scope), and this one is computed at run time\nhelp: \
                     build it in `main`, or in a `fn` that `main` calls, and pass it down; a \
                     service every function reaches is an `effect resource` whose provider \
                     `main` installs with `with_provider`",
                    b.name
                ),
                b.name_span,
                TypeErrorKind::ModuleLet,
            );
            return;
        }
        // A `const` is named in SCREAMING_SNAKE_CASE, so the fix renames the
        // binding, and its uses, in the same edit (B-2026-11-17-125). The
        // resolver computed the uses; it leaves no entry where it cannot
        // place them all, or where a `pub` name may be read elsewhere.
        let const_class = crate::lexer::classify_ident(&b.name) == crate::lexer::IdentClass::Const;
        let const_name = if const_class {
            Some(b.name.clone())
        } else {
            crate::lexer::suggest_name_for_class(&b.name, crate::lexer::IdentClass::Const)
        };
        let uses = if const_class {
            Some(Vec::new())
        } else {
            self.resolve_result
                .module_let_renames
                .get(&b.name_span.offset)
                .filter(|r| Some(&r.new_name) == const_name.as_ref())
                .map(|r| r.uses.clone())
        };
        let help = match &const_name {
            Some(n) if const_class => format!("declare it with `const`: `const {n}`"),
            Some(n) => format!("declare it `const {n}`: a constant's name is SCREAMING_SNAKE_CASE"),
            None => "declare it with `const`, under a SCREAMING_SNAKE_CASE name of more than \
                     one letter (a single-letter name is Type-class)"
                .to_string(),
        };
        let annotation = match &b.ty {
            Some(_) => Some(String::new()),
            None => self
                .env
                .constants
                .get(&b.name)
                .filter(|t| !matches!(t, Type::Error))
                .map(|t| format!(": {}", super::types::type_display(t))),
        };
        let message = format!(
            "error[E_MODULE_LET]: module-level `let {}`: a value at module scope is a \
             constant (design.md § Constants: `const NAME: T = e;` is the only value \
             declared at module scope)\nhelp: {help}",
            b.name
        );
        match (annotation, const_name, uses) {
            (Some(annotation), Some(name), Some(uses)) if self.errors.len() == before => {
                let end = b.name_span.offset + b.name_span.length;
                let decl = crate::typechecker::FixIt {
                    span: Span {
                        length: end - b.span.offset,
                        ..b.span
                    },
                    replacement: format!("const {name}{annotation}"),
                };
                if uses.is_empty() {
                    self.type_error_with_fix_it(
                        message,
                        b.name_span,
                        TypeErrorKind::ModuleLet,
                        decl,
                    );
                } else {
                    self.type_error(message, b.name_span, TypeErrorKind::ModuleLet);
                    let mut edits = vec![crate::resolver::TextEdit {
                        offset: decl.span.offset,
                        length: decl.span.length,
                        replacement: decl.replacement,
                    }];
                    edits.extend(uses);
                    self.error_fix_diffs
                        .insert(SpanKey::from_span(&b.name_span), edits);
                }
            }
            _ => self.type_error(message, b.name_span, TypeErrorKind::ModuleLet),
        }
    }

    /// Whether a `const` with initializer `e` would be refused as computed
    /// at run time (E_MODULE_BINDING_EFFECTFUL_INIT). Reports nothing.
    fn const_rules_refuse(&mut self, e: &Expr, name: &str) -> bool {
        let before = self.errors.len();
        let was = std::mem::replace(&mut self.const_init_strict, true);
        self.check_module_binding_init(e, name);
        self.const_init_strict = was;
        let refused = self.errors[before..]
            .iter()
            .any(|e| matches!(e.kind, TypeErrorKind::ModuleBindingEffectfulInit));
        self.errors.truncate(before);
        refused
    }

    fn check_module_binding_decl(&mut self, b: &ModuleBinding) {
        self.check_module_binding_init(&b.value, &b.name);

        if let Some(ref ty_expr) = b.ty {
            // `OnceCell[T]` is single-task; a module-level binding is
            // visible to every task, so it must be the cross-task-safe
            // `OnceLock[T]` instead. Checked on the surface type tree so a
            // nested occurrence (`Map[String, OnceCell[i64]]`) is caught
            // too. Reuses the cross-task-unsafe diagnostic family — this is
            // the same single-task-leaks-across-tasks violation the par /
            // spawn / channel escape check reports, just at declaration
            // scope.
            if Self::type_expr_mentions_type(ty_expr, "OnceCell") {
                self.type_error(
                    format!(
                        "error[E_ONCE_CELL_AT_MODULE_SCOPE]: module-level binding '{}' \
                         is declared with type '{}', but `OnceCell[T]` is single-task; \
                         module-level bindings are visible to every task and must use \
                         the cross-task-safe `OnceLock[T]` instead. Replace `OnceCell` \
                         with `OnceLock` in the binding's type",
                        b.name,
                        crate::formatter::render_type_expr(ty_expr),
                    ),
                    ty_expr.span,
                    TypeErrorKind::CrossTaskUnsafeCapture,
                );
                return;
            }
            let declared = self.lower_type_expr(ty_expr, &[]);
            if self
                .refuse_heap_typed_binding(&b.name, ty_expr, &b.value, &declared, b.is_mut, false)
            {
                return;
            }
            // §1284: at module scope, string literals have type
            // `StringSlice` rather than the function-body default of
            // `String`. The generic `check_expr` against a
            // `StringSlice`-typed expected does not coerce a
            // `StringLit` (which always infers as `String`), so a
            // bare `let X: StringSlice = "lit";` would falsely
            // mismatch.
            //
            // B-2026-08-17-22: the coercion follows the declared type into
            // COMPOSITE initializers, not just the top level. §1284 states
            // the rule for "string literals at module scope" without a
            // depth qualifier, and § Module-Level Bindings separately
            // admits struct / tuple / array literals built from constant
            // expressions — the intersection has to work. When the rule
            // reached only the outermost expression, `let CFG: Cfg = Cfg {
            // name: "karac", retries: 3 }` failed with "expected
            // 'StringSlice', found 'String'", and there was no other
            // spelling: declaring the field `String` is refused by
            // E_MODULE_BINDING_HEAP_TYPE, so a module constant carrying a
            // name, path, or message was unrepresentable.
            self.check_module_binding_value(&b.value, &declared);
            self.literal_value_at_declared_type(&b.value, &declared);
        } else {
            // No annotation — infer from the initializer. The const-init
            // walker above has already verified the value's shape, so any
            // type the inferer returns is rooted in a permitted form.
            let inferred = self.infer_expr(&b.value);
            // Same single-task rule as the annotated branch, for the
            // direct `let CFG = OnceCell.new()` form (a nested unannotated
            // occurrence isn't constructible as a const-init initializer).
            if matches!(&inferred, Type::Named { name, .. } if name == "OnceCell") {
                self.type_error(
                    format!(
                        "error[E_ONCE_CELL_AT_MODULE_SCOPE]: module-level binding '{}' \
                         was inferred as `OnceCell[T]`, which is single-task; \
                         module-level bindings are visible to every task and must use \
                         the cross-task-safe `OnceLock[T]` instead — annotate the \
                         binding as `: OnceLock[...]` and construct it with \
                         `OnceLock.new()`",
                        b.name,
                    ),
                    b.value.span,
                    TypeErrorKind::CrossTaskUnsafeCapture,
                );
                return;
            }
            // §1297: a heap-allocated `String` cannot live at module
            // scope. The §1284 sibling rule (string literals default to
            // `StringSlice` at module scope) is not yet automatic —
            // direct the programmer to the explicit annotation instead.
            if matches!(inferred, Type::Str) {
                let message = format!(
                    "error[E_MODULE_BINDING_HEAP_TYPE]: module-level binding '{}' \
                     was inferred as 'String' which is heap-allocated; module \
                     bindings live in the binary as constant data — annotate \
                     the binding as `: StringSlice` for static string data",
                    b.name,
                );
                // B-2026-07-31-31 — unannotated twin of the branch above. There
                // is no annotation span to rewrite, so the edit is an INSERTION
                // of `: StringSlice` immediately after the binding name
                // (`name_span` exists for exactly this kind of attachment). The
                // fix-it carries its own span, so it may sit at a different
                // offset than the diagnostic, which points at the initializer.
                //
                // Same literal-initializer gate as the annotated branch, for the
                // same reason: `let X = "lit";` → `let X: Str = "lit";`
                // hits the §1284 carve-out and typechecks.
                if matches!(b.value.kind, ExprKind::StringLit(_)) {
                    self.type_error_with_fix_it(
                        message,
                        b.value.span,
                        TypeErrorKind::ModuleBindingHeapType,
                        crate::typechecker::FixIt {
                            span: Span {
                                offset: b.name_span.offset + b.name_span.length,
                                length: 0,
                                ..b.name_span
                            },
                            replacement: ": Str".to_string(),
                        },
                    );
                } else {
                    self.type_error(message, b.value.span, TypeErrorKind::ModuleBindingHeapType);
                }
                return;
            }
            if !matches!(inferred, Type::Error) {
                self.env.constants.insert(b.name.clone(), inferred);
            }
        }
    }

    /// The heap-type half of the module-binding rules (design.md § Constants,
    /// "Anything that allocates"), shared by a module `let` and, under strict
    /// check, a `const` (B-2026-10-22-19): a `String`-typed value, or a `Vec` /
    /// `VecDeque` built from a non-empty literal, is refused, with a fix-it
    /// where applying it is known to typecheck. True when it reported.
    fn refuse_heap_typed_binding(
        &mut self,
        binding: &str,
        ty_expr: &TypeExpr,
        value: &Expr,
        declared: &Type,
        is_mut: bool,
        is_const: bool,
    ) -> bool {
        // A block's constant is hoisted under a fresh name (B-2026-11-08-60).
        let binding = crate::block_consts::source_name(binding);
        if matches!(declared, Type::Str) {
            let message = if is_const {
                format!(
                    "error[E_MODULE_BINDING_HEAP_TYPE]: constant '{binding}' is \
                     declared with type 'String', which is heap-allocated; a \
                     constant lives in the binary as data (design.md § Constants) \
                     — use 'Str' for constant text",
                )
            } else {
                format!(
                    "error[E_MODULE_BINDING_HEAP_TYPE]: module-level binding '{}' \
                     is declared with type 'String' which is heap-allocated; \
                     module bindings live in the binary as constant data — \
                     use 'StringSlice' for static string data",
                    binding,
                )
            };
            // B-2026-07-31-31 — the diagnostic already names the exact
            // replacement, so hand `karac fix` the edit: rewrite the
            // annotation span to `StringSlice`.
            //
            // Gated on a bare string-literal initializer, which is exactly
            // the condition the §1284 coercion carve-out below accepts for
            // a `StringSlice`-declared binding. That gate is what makes the
            // fix SAFE rather than merely plausible: applying it yields a
            // program that typechecks. A non-literal initializer (whose
            // `String` came from somewhere else) keeps the descriptive-only
            // diagnostic rather than getting an edit that trades one error
            // for another.
            if matches!(value.kind, ExprKind::StringLit(_)) {
                self.type_error_with_fix_it(
                    message,
                    ty_expr.span,
                    TypeErrorKind::ModuleBindingHeapType,
                    crate::typechecker::FixIt {
                        span: ty_expr.span,
                        // `Str`, the spelling a program writes: `StringSlice` is
                        // the library's internal name for it.
                        replacement: "Str".to_string(),
                    },
                );
            } else {
                self.type_error(message, ty_expr.span, TypeErrorKind::ModuleBindingHeapType);
            }
            return true;
        }
        // B-2026-10-06-42: a NON-EMPTY `Vec` / `VecDeque` literal is
        // heap data, which § Module-Level Bindings forbids for the same
        // reason it forbids `String` ("Anything requiring runtime heap
        // allocation"). It used to be accepted, and the two backends then
        // disagreed: the interpreter built a real Vec, while codegen's
        // constant-initializer path emitted the literal as an LLVM ARRAY
        // and read it back through a Vec header, so `V[2]` panicked out of
        // bounds and `for x in V` segfaulted. `Vec.new()` and an empty
        // `[]` allocate nothing and stay legal; a fixed table is an
        // `Array[T, N]`, which the module-scope path already lowers.
        if let Type::Named { name, args } = declared {
            let n_elems = match &value.kind {
                ExprKind::ArrayLiteral(elems) => Some(elems.len()),
                ExprKind::RepeatLiteral { .. } => None,
                _ => Some(0),
            };
            let is_heap_literal = matches!(value.kind, ExprKind::RepeatLiteral { .. })
                || n_elems.is_some_and(|n| n > 0);
            if (name == "Vec" || name == "VecDeque") && args.len() == 1 && is_heap_literal {
                let elem = &args[0];
                let elem_src = super::types::type_display(elem);
                let suggestion = match n_elems {
                    Some(n) => format!("Array[{elem_src}, {n}]"),
                    None => format!("Array[{elem_src}, N]"),
                };
                let message = if is_const {
                    format!(
                        "error[E_MODULE_BINDING_HEAP_TYPE]: constant '{}' is \
                         declared with type '{}' and a non-empty literal, whose \
                         elements are heap-allocated; a constant lives in the \
                         binary as data (design.md § Constants) — declare a fixed \
                         table as '{}', or build the `{}` in `main` and pass it down",
                        binding,
                        super::types::type_display(declared),
                        suggestion,
                        name,
                    )
                } else {
                    format!(
                        "error[E_MODULE_BINDING_HEAP_TYPE]: module-level binding '{}' \
                         is declared with type '{}' and a non-empty literal, whose \
                         elements are heap-allocated; module bindings live in the \
                         binary as constant data — declare a fixed table as '{}', or \
                         initialise the binding with `{}.new()` and fill it at startup",
                        binding,
                        super::types::type_display(declared),
                        suggestion,
                        name,
                    )
                };
                // The edit is offered only where applying it is known to
                // typecheck: an immutable binding (a `let mut` table is
                // there to be pushed to, which an `Array` cannot do) of a
                // plain array literal of primitive elements, where the
                // length is the literal's own and the element type is
                // constant data. A repeat literal's count may be a named
                // constant, so it keeps the descriptive diagnostic.
                let primitive_elem = matches!(
                    elem,
                    Type::Int(_) | Type::UInt(_) | Type::Float(_) | Type::Bool | Type::Char
                );
                if !is_mut && n_elems.is_some() && primitive_elem {
                    self.type_error_with_fix_it(
                        message,
                        ty_expr.span,
                        TypeErrorKind::ModuleBindingHeapType,
                        crate::typechecker::FixIt {
                            span: ty_expr.span,
                            replacement: suggestion,
                        },
                    );
                } else {
                    self.type_error(message, ty_expr.span, TypeErrorKind::ModuleBindingHeapType);
                }
                return true;
            }
        }
        false
    }

    /// `Type::Named { name: "StringSlice", args: [] }` predicate used
    /// by the §1284 literal-coercion carve-out in `check_module_binding`.
    fn module_binding_is_string_slice_named(ty: &Type) -> bool {
        matches!(ty, Type::Named { name, args } if name == "StringSlice" && args.is_empty())
    }

    /// Check a module binding's initializer against its declared type,
    /// applying the §1284 string-literal → `StringSlice` coercion at EVERY
    /// depth rather than only the outermost expression (B-2026-08-17-22).
    ///
    /// Structure-directed: it recurses only where the declared type and the
    /// initializer agree on shape (tuple/tuple, array/array-or-repeat,
    /// struct/struct-literal), and hands anything else — including every
    /// mismatch — straight to `check_expr`, so all existing diagnostics are
    /// produced by the same code as before, at the same spans. The recursion
    /// exists purely to carry the expected type inward far enough for the
    /// literal carve-out to apply; it deliberately does NOT re-implement
    /// assignability.
    ///
    /// Note this is about the module-scope literal DEFAULT, not a general
    /// `String`→`StringSlice` conversion: only a syntactic `StringLit` is
    /// accepted, exactly as the top-level carve-out did.
    fn check_module_binding_value(&mut self, value: &Expr, declared: &Type) {
        if Self::module_binding_is_string_slice_named(declared)
            && matches!(value.kind, ExprKind::StringLit(_))
        {
            // The literal coerces by §1284 — record the declared type so
            // downstream consumers (codegen's module-binding initializer
            // lowering) see `StringSlice`, not the `String` the literal
            // would otherwise infer.
            self.record_expr_type(&value.span, declared);
            self.record_node_type(value.id, declared);
            return;
        }
        match (declared, &value.kind) {
            (Type::Tuple(elem_tys), ExprKind::Tuple(elems)) if elem_tys.len() == elems.len() => {
                for (elem, ty) in elems.iter().zip(elem_tys) {
                    self.check_module_binding_value(elem, ty);
                }
                self.record_expr_type(&value.span, declared);
                self.record_node_type(value.id, declared);
            }
            (
                Type::Array {
                    element,
                    size: crate::typechecker::types::ConstArg::Literal(n),
                    ..
                },
                ExprKind::ArrayLiteral(elems),
            ) if *n >= 0 && *n as usize == elems.len() => {
                // Guarded on the length MATCHING: `check_expr` owns the
                // array-length rule ("array literal has 2 element(s),
                // expected 3"), and recursing past it would swallow that
                // diagnostic — the recursion must never be the reason an
                // error stops being reported. A non-literal size (a const
                // param) likewise stays on the general path.
                for elem in elems {
                    self.check_module_binding_value(elem, element);
                }
                self.record_expr_type(&value.span, declared);
                self.record_node_type(value.id, declared);
            }
            (Type::Array { element, .. }, ExprKind::RepeatLiteral { value: elem, .. }) => {
                self.check_module_binding_value(elem, element);
                self.record_expr_type(&value.span, declared);
                self.record_node_type(value.id, declared);
            }
            (Type::Named { name, args }, ExprKind::StructLiteral { fields, .. })
                if args.is_empty() =>
            {
                // Only the non-generic case: a generic struct's field types
                // need instantiation against `args`, which `check_expr`
                // already does correctly. A `StringSlice` field on a generic
                // struct at module scope stays on the old path.
                let Some(field_tys) = self.env.structs.get(name).map(|info| {
                    info.fields
                        .iter()
                        .map(|(fname, fty, _)| (fname.clone(), fty.clone()))
                        .collect::<Vec<_>>()
                }) else {
                    self.check_expr(value, declared);
                    return;
                };
                // Any unknown / missing / duplicated field is a real error
                // that `check_expr` reports with its own diagnostics — bail
                // to it rather than silently accepting a malformed literal.
                let shapes_match = fields.len() == field_tys.len()
                    && fields
                        .iter()
                        .all(|f| field_tys.iter().any(|(fname, _)| *fname == f.name));
                if !shapes_match {
                    self.check_expr(value, declared);
                    return;
                }
                for f in fields {
                    let ty = field_tys
                        .iter()
                        .find(|(fname, _)| *fname == f.name)
                        .map(|(_, fty)| fty.clone())
                        .expect("field presence verified above");
                    self.check_module_binding_value(&f.value, &ty);
                }
                self.record_expr_type(&value.span, declared);
                self.record_node_type(value.id, declared);
            }
            _ => {
                self.check_expr(value, declared);
            }
        }
    }

    /// Slice 5 of design.md § Module-Level Bindings. The assignment-LHS
    /// mutability check for module-level `let` / `let mut`: when the
    /// assignment target is an identifier that resolves to a
    /// module-level binding (looked up by scanning `self.program.items`
    /// — the resolver's symbol table classifies these as `Constant`-class
    /// per slice 3, so this is the authoritative source for the
    /// is_mut flag), an immutable binding rejects with
    /// `E_REASSIGN_TO_IMMUTABLE_MODULE_BINDING`. Mirrors the ownership
    /// checker's local-binding `ReassignToImmutable` rule but lives at
    /// the typechecker layer so use sites of module bindings are
    /// caught regardless of whether the assignment ever reaches the
    /// ownership pass (e.g. when earlier type errors cause the
    /// pipeline to short-circuit).
    pub(super) fn check_module_binding_assignment(&mut self, target: &Expr) {
        let ExprKind::Identifier(name) = &target.kind else {
            return;
        };
        // Local bindings shadow module bindings — if the name is in
        // the local scope, the module-binding check doesn't fire.
        if self.local_scope.lookup(name).is_some() {
            return;
        }
        let mut decl_span: Option<Span> = None;
        let mut is_mut = false;
        let mut found = false;
        for item in &self.program.items {
            if let Item::ModuleBinding(b) = item {
                if b.name == *name {
                    found = true;
                    is_mut = b.is_mut;
                    decl_span = Some(b.span);
                    break;
                }
            }
        }
        if !found || is_mut {
            return;
        }
        let decl_hint = match decl_span {
            Some(s) => format!(" (declared at line {}:{})", s.line, s.column),
            None => String::new(),
        };
        self.type_error(
            format!(
                "error[E_REASSIGN_TO_IMMUTABLE_MODULE_BINDING]: cannot assign to \
                 module-level binding '{}'{}: a value at module scope is a \
                 constant, and Kāra has no mutable globals (design.md § \
                 Constants); build state that changes in `main` and pass it down",
                name, decl_hint,
            ),
            target.span,
            TypeErrorKind::ReassignToImmutableModuleBinding,
        );
    }

    /// An assignment whose place is rooted at a constant (`XX = 5`,
    /// `TABLE[0] = 3`, `ORIGIN.x += 1`): a constant is a value, each use a
    /// fresh one (design.md § Constants), so the write could change nothing
    /// (B-2026-11-06-21).
    pub(super) fn check_const_assignment(&mut self, target: &Expr) {
        let mut root = target;
        let name = loop {
            match &root.kind {
                ExprKind::Identifier(n) => break n,
                ExprKind::Path { segments, .. } => break &segments[0],
                ExprKind::FieldAccess { object, .. }
                | ExprKind::TupleIndex { object, .. }
                | ExprKind::Index { object, .. } => root = object,
                _ => return,
            }
        };
        if self.local_scope.lookup(name).is_some() {
            return;
        }
        let is_const = self
            .program
            .items
            .iter()
            .any(|i| matches!(i, Item::ConstDecl(c) if c.name == *name));
        if !is_const {
            return;
        }
        let whole = std::ptr::eq(root, target)
            && !matches!(&root.kind, ExprKind::Path { segments, .. } if segments.len() > 1);
        let shown = crate::block_consts::source_name(name);
        let what = if whole {
            format!("constant `{shown}`")
        } else {
            format!("a part of constant `{shown}`")
        };
        self.type_error(
            format!(
                "error[E_REASSIGN_TO_IMMUTABLE_MODULE_BINDING]: cannot assign to {what}: a \
                 constant is a value, not a place, and each use builds a fresh one, so the \
                 write would change nothing (design.md § Constants); to change a copy, bind it \
                 first (`let mut v = {name};`), and build state that changes in `main` and pass \
                 it down"
            ),
            target.span,
            TypeErrorKind::ReassignToImmutableModuleBinding,
        );
    }

    /// B-2026-10-15-61 — an element of a read-only `Slice[T]` is not a
    /// writable place. `s.bytes()`, an unmarked range subscript `v[a..b]` and
    /// a `Slice[T]` parameter are views of another value's elements, and
    /// docs/library/collections.md says writing through a slice needs a
    /// `mut Slice[T]`. The in-place methods (`sort`, `swap`, `fill`) already
    /// asked; `t[i] = x` did not, so it wrote into the source's own buffer,
    /// a `String` literal's text included.
    ///
    /// Runs after the target was inferred, so each projection's type is
    /// recorded. A range subscript makes a fresh view of its object, so it
    /// passes the question on to that object; a handle (`shared`, `Rc`,
    /// `Arc`) or a reference decides for itself and other checks own it.
    /// A `*const T` has no write capability (design.md § Raw pointers): only
    /// `*mut T` writes, and adding the capability is the `unsafe` cast
    /// `*const T as *mut T`. `*p = v`, `*p += v` and `(*p).f = v` through a
    /// `*const T` were accepted and wrote, even into an immutable `let`
    /// (B-2026-11-26-95).
    fn check_const_pointer_write(&mut self, target: &Expr) {
        let mut cur = target;
        loop {
            match &cur.kind {
                ExprKind::FieldAccess { object, .. }
                | ExprKind::TupleIndex { object, .. }
                | ExprKind::Index { object, .. } => cur = object,
                ExprKind::Unary {
                    op: UnaryOp::Deref,
                    operand,
                } => {
                    if matches!(
                        self.expr_types.get(&SpanKey::from_span(&operand.span)),
                        Some(Type::Pointer { is_mut: false, .. })
                    ) {
                        self.type_error(
                            Self::const_pointer_write_message("this assignment"),
                            target.span,
                            TypeErrorKind::InvalidUnaryOp,
                        );
                        return;
                    }
                    cur = operand;
                }
                _ => return,
            }
        }
    }

    pub(super) fn const_pointer_write_message(what: &str) -> String {
        format!(
            "error[E_PTR_WRITE_THROUGH_CONST]: {what} writes through a `*const T`, which has \
             no write capability: only a `*mut T` writes. Take the pointer with `ptr.mut(place)`, or, when \
             the memory really is writable, cast it with `p as *mut T` inside `unsafe` \
             (design.md § Raw pointers)"
        )
    }

    fn check_read_only_slice_write(&mut self, target: &Expr) {
        // The core check reports the same write, naming the binding and
        // carrying its fix; reporting it here too printed it twice
        // (B-2026-11-08-64).
        if self.cli_lint_overrides.strict_core {
            return;
        }
        let mut cur = target;
        loop {
            let object = match &cur.kind {
                ExprKind::Index { object, index } => {
                    if !matches!(index.kind, ExprKind::Range { .. }) {
                        let ty = self
                            .expr_types
                            .get(&SpanKey::from_span(&object.span))
                            .cloned();
                        match ty {
                            Some(Type::Slice { mutable: false, .. }) => {
                                // A `mut ref self` method of `Slice[T]` holds
                                // a mutable view, as `sort` does
                                // (`clone_from_slice`; B-2026-10-21-30).
                                let mut_self = self.current_fn_mut_self
                                    && matches!(object.kind, ExprKind::SelfValue);
                                if !mut_self
                                    && !matches!(&object.kind, ExprKind::Index { index, .. }
                                    if matches!(index.kind, ExprKind::Range { .. }))
                                {
                                    let what = match &object.kind {
                                        ExprKind::Identifier(n) => format!("`{n}`"),
                                        _ => "this value".to_string(),
                                    };
                                    self.type_error(
                                        format!(
                                            "cannot assign through {what}: it is a read-only \
                                             `Slice`, a view of another value's elements, and \
                                             writing through a slice needs a `mut Slice[T]` \
                                             (docs/library/collections.md). Copy it with \
                                             `.to_vec()` to get a `Vec` of your own"
                                        ),
                                        target.span,
                                        TypeErrorKind::TypeMismatch,
                                    );
                                    return;
                                }
                            }
                            Some(Type::Slice { mutable: true, .. })
                            | Some(Type::Ref(_))
                            | Some(Type::MutRef(_))
                            | Some(Type::Shared(_))
                            | Some(Type::Rc(_))
                            | Some(Type::Arc(_)) => return,
                            _ => {}
                        }
                    }
                    object
                }
                ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
                    let handle = match self.expr_types.get(&SpanKey::from_span(&object.span)) {
                        Some(Type::Shared(_) | Type::Rc(_) | Type::Arc(_)) => true,
                        Some(Type::Named { name, .. }) => self
                            .env
                            .structs
                            .get(name)
                            .is_some_and(|s| s.is_shared || s.is_par),
                        _ => false,
                    };
                    if handle {
                        return;
                    }
                    object
                }
                _ => return,
            };
            cur = object;
        }
    }

    /// B-2026-10-04-61 — the left side of `=` or `op=` must be a PLACE: a
    /// binding, `self`, a field, an index, a tuple element or a `*`
    /// dereference, the shapes the interpreter's `assign_to_place` writes
    /// into. Neither assignment arm asked, so `(a, b) = (b, a)`, `a + 1 = 3`
    /// and `f() = 3` type-checked; the interpreter then hit its
    /// "should be caught by parser/typechecker" `unreachable!`, and the
    /// compiled backends dropped the write (the swap printed `1 2`, exit 0).
    ///
    /// Runs AFTER the target was inferred, so a call's recorded type is
    /// there to read: a call returning `mut ref T` is the one shape with a
    /// mechanical repair, the `*` that design.md § Deref as a place
    /// expression makes the assignable form (explicit assignment targets do
    /// not auto-deref), and it carries that as the fix-it.
    pub(super) fn check_assignment_target_is_place(&mut self, target: &Expr, value: Option<&Expr>) {
        match &target.kind {
            ExprKind::Identifier(_)
            | ExprKind::SelfValue
            | ExprKind::Path { .. }
            | ExprKind::FieldAccess { .. }
            | ExprKind::Index { .. }
            | ExprKind::TupleIndex { .. }
            | ExprKind::Unary {
                op: UnaryOp::Deref, ..
            }
            | ExprKind::Error => return,
            _ => {}
        }
        let returns_mut_ref = matches!(
            target.kind,
            ExprKind::Call { .. } | ExprKind::MethodCall { .. }
        ) && matches!(
            self.expr_types.get(&SpanKey::from_span(&target.span)),
            Some(Type::MutRef(_))
        );
        let (why, fix_it) = if returns_mut_ref {
            (
                "it is a call returning a `mut ref`; write `*` in front of it to assign \
                 through the reference",
                Some(super::FixIt {
                    span: Span {
                        length: 0,
                        ..target.span
                    },
                    replacement: "*".to_string(),
                }),
            )
        } else if let ExprKind::Tuple(places) = &target.kind {
            let braceless = self.braceless_arm_assign == Some(target.span.offset);
            (
                if braceless {
                    "a parenthesized tuple is a value, not a place; to assign several places at \
                     once, drop the parentheses, and as a `match` arm's body brace the statement \
                     (`=> { a, b = b, a; }`)"
                } else {
                    "a parenthesized tuple is a value, not a place; to assign several places at \
                     once, drop the parentheses (`a, b = b, a`)"
                },
                Self::unparenthesized_multi_assign_fix(target, places, value, braceless),
            )
        } else {
            (
                "only a binding, a field, an index, a tuple element or a `*` dereference \
                 can be assigned to",
                None,
            )
        };
        let end = value.map_or(target.span.offset + target.span.length, |v| {
            (v.span.offset + v.span.length).max(target.span.offset + target.span.length)
        });
        self.rejected_assign_spans.push(Span {
            length: end - target.span.offset,
            ..target.span
        });
        let kind = TypeErrorKind::AssignTargetNotPlace;
        self.errors.push(super::TypeError {
            message: format!(
                "error[E_ASSIGN_TARGET_NOT_PLACE]: this expression cannot be assigned to: {why}"
            ),
            span: target.span,
            class: super::class_for_type_error_kind(&kind),
            kind,
            lint_name: None,
            fix_it,
            expected: None,
            got: None,
            help: None,
        });
    }

    /// Recursive const-init structural walk for slice 4. Permits
    /// literals, references to other bindings (any `Path`/`Identifier`
    /// — the resolver already validated the reference resolves), and
    /// composite forms built from permitted sub-expressions; rejects
    /// every shape requiring runtime evaluation.
    pub(super) fn check_module_binding_init(&mut self, e: &Expr, binding_name: &str) {
        match &e.kind {
            // ── Always-permitted scalar literals ────────────────────
            ExprKind::Integer(_, _)
            | ExprKind::Float(_, _)
            | ExprKind::CharLit(_)
            | ExprKind::ByteLit(_)
            | ExprKind::ByteStringLit(_)
            | ExprKind::StringLit(_)
            | ExprKind::CStringLit { .. }
            | ExprKind::Bool(_) => {}

            // f"..." builds a String at runtime — heap-allocating and
            // therefore rejected.
            ExprKind::InterpolatedStringLit(_) => {
                self.reject_module_binding_init(e, binding_name, "string interpolation");
            }

            // ── References ──────────────────────────────────────────
            // The resolver has already verified that the path/ident
            // resolves to something visible; whether *that* something
            // is itself a compile-time constant is checked at the
            // resolved-symbol level by the rest of the typechecker
            // (and ultimately at codegen, where the const-init lowering
            // will fail loudly if a ref to a runtime entity slipped
            // through). Paths to free functions are technically
            // permitted as "function-pointer values" — the spec doesn't
            // exclude that and it composes naturally with the
            // `LazyLock.new(|| ...)` capture rule (slice 10).
            ExprKind::Identifier(_) | ExprKind::Path { .. } => {}
            ExprKind::SelfValue | ExprKind::SelfType => {
                self.reject_module_binding_init(e, binding_name, "`self` / `Self` reference");
            }

            // ── Operators over permitted forms ──────────────────────
            ExprKind::Binary { left, right, .. } => {
                self.check_module_binding_init(left, binding_name);
                self.check_module_binding_init(right, binding_name);
            }
            ExprKind::Unary { operand, .. } => {
                self.check_module_binding_init(operand, binding_name);
            }
            ExprKind::NilCoalesce { left, right } => {
                self.check_module_binding_init(left, binding_name);
                self.check_module_binding_init(right, binding_name);
            }

            // ── Composite literals ──────────────────────────────────
            ExprKind::Tuple(items) | ExprKind::ArrayLiteral(items) => {
                for it in items {
                    self.check_module_binding_init(it, binding_name);
                }
            }
            ExprKind::PrefixCollectionLiteral { type_name, items } => {
                // Only `Array[...]` is permitted at module scope; `Vec`,
                // `Set`, `Map` allocate on the heap.
                if type_name == "Array" {
                    for it in items {
                        self.check_module_binding_init(it, binding_name);
                    }
                } else {
                    self.reject_module_binding_init(
                        e,
                        binding_name,
                        &format!(
                            "'{}[...]' collection literal (heap-allocated; \
                             use 'Array[...]' for fixed-size data)",
                            type_name,
                        ),
                    );
                }
            }
            ExprKind::RepeatLiteral {
                type_name,
                value,
                count,
            } => match type_name.as_deref() {
                // Bare `[v; n]` is permitted (the binding's declared
                // type coerces it to `Array[T, N]` per §1288; if the
                // declared type forces a `Vec`, slice 5 / the
                // surrounding type-check will catch the heap form).
                // Explicit `Array[v; n]` is also fine; explicit
                // `Vec[v; n]` allocates on the heap and is rejected.
                None | Some("Array") => {
                    self.check_module_binding_init(value, binding_name);
                    self.check_module_binding_init(count, binding_name);
                }
                _ => {
                    self.reject_module_binding_init(
                        e,
                        binding_name,
                        "repeat literal (only 'Array[v; n]' or bare '[v; n]' \
                         in an 'Array'-typed binding is permitted at module scope)",
                    );
                }
            },
            ExprKind::MapLiteral { .. } => {
                self.reject_module_binding_init(e, binding_name, "Map literal (heap-allocated)");
            }
            ExprKind::StructLiteral { fields, spread, .. } => {
                for f in fields {
                    self.check_module_binding_init(&f.value, binding_name);
                }
                if let Some(s) = spread {
                    self.check_module_binding_init(s, binding_name);
                }
            }

            // ── Calls: enum-variant constructors + recognized
            // special forms only ────────────────────────────────────
            ExprKind::Call { callee, args } => {
                if self.module_binding_call_is_enum_variant(callee) {
                    for a in args {
                        self.check_module_binding_init(&a.value, binding_name);
                    }
                } else if !self.module_binding_call_is_special_form(callee, args, binding_name) {
                    self.reject_module_binding_init(e, binding_name, "function call");
                }
            }

            // ── Member access / index — permitted only insofar as the
            // base is itself a permitted form ───────────────────────
            ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
                self.check_module_binding_init(object, binding_name);
            }
            ExprKind::Index { object, index } => {
                self.check_module_binding_init(object, binding_name);
                self.check_module_binding_init(index, binding_name);
            }
            ExprKind::Cast { expr, .. } => {
                self.check_module_binding_init(expr, binding_name);
            }

            // ── Always-rejected runtime-only shapes ─────────────────
            ExprKind::MethodCall { .. } => {
                self.reject_module_binding_init(e, binding_name, "method call");
            }
            ExprKind::OptionalChain { .. } => {
                self.reject_module_binding_init(e, binding_name, "optional-chain call");
            }
            ExprKind::Closure { .. } => {
                self.reject_module_binding_init(e, binding_name, "closure");
            }
            ExprKind::Question(_) => {
                self.reject_module_binding_init(e, binding_name, "'?'-propagation");
            }
            ExprKind::Pipe { .. } | ExprKind::PipePlaceholder => {
                self.reject_module_binding_init(e, binding_name, "pipe expression");
            }
            // A `const` may be computed by a `comptime` block, which folds
            // to a literal before anything runs.
            ExprKind::Comptime(_) if self.const_init_strict => {}
            ExprKind::Block(_)
            | ExprKind::Comptime(_)
            | ExprKind::If { .. }
            | ExprKind::IfLet { .. }
            | ExprKind::Match { .. }
            | ExprKind::While { .. }
            | ExprKind::WhileLet { .. }
            | ExprKind::For { .. }
            | ExprKind::Loop { .. }
            | ExprKind::LabeledBlock { .. }
            | ExprKind::Return(_)
            | ExprKind::Break { .. }
            | ExprKind::Continue { .. } => {
                self.reject_module_binding_init(
                    e,
                    binding_name,
                    "block or control-flow expression",
                );
            }
            ExprKind::Range { .. } => {
                self.reject_module_binding_init(e, binding_name, "range expression");
            }
            ExprKind::Unsafe(_) => {
                self.reject_module_binding_init(e, binding_name, "'unsafe' block");
            }
            ExprKind::Try(_) => {
                self.reject_module_binding_init(e, binding_name, "'try' block");
            }
            ExprKind::Seq(_) | ExprKind::Par(_) => {
                self.reject_module_binding_init(e, binding_name, "'seq' / 'par' block");
            }
            ExprKind::Lock { .. } => {
                self.reject_module_binding_init(e, binding_name, "'lock' block");
            }
            ExprKind::Providers { .. } => {
                self.reject_module_binding_init(e, binding_name, "'providers' block");
            }
            // Compile-time intrinsic — evaluates to a `usize` at compile
            // time, so it's permissible.
            ExprKind::OffsetOf { .. } => {}
            // Parser already emitted an error for this node; suppress
            // the duplicate const-init rejection.
            ExprKind::Error => {}
        }
    }

    /// Recognize `EnumName.Variant(args...)` calls in init position.
    /// Looks up the leading segment in the env's enum table to decide
    /// — purely structural recognition isn't safe because the same
    /// shape is also used by associated-fn calls like `Foo.bar()`.
    fn module_binding_call_is_enum_variant(&self, callee: &Expr) -> bool {
        // A constant's initializer may also name a variant bare, `Some(42)`
        // being the spec's own example (design.md § Constants;
        // B-2026-10-22-19). A real binding of the name wins, as it does in
        // expression position. Gated to the strict `const` walk so the legacy
        // module-binding path keeps the shapes its codegen lowers.
        if let ExprKind::Identifier(name) = &callee.kind {
            if !self.const_init_strict {
                return false;
            }
            if Self::builtin_variant_owner(name).is_some() {
                return true;
            }
            return !self.name_shadows_variant(name)
                && self
                    .env
                    .enums
                    .values()
                    .any(|info| info.variants.iter().any(|(v, _)| v == name));
        }
        let ExprKind::Path { segments, .. } = &callee.kind else {
            return false;
        };
        if segments.len() != 2 {
            return false;
        }
        let enum_name = &segments[0];
        let variant_name = &segments[1];
        let Some(info) = self.env.enums.get(enum_name) else {
            return false;
        };
        info.variants.iter().any(|(vname, _)| vname == variant_name)
    }

    /// Recognize the compiler-recognized constant-init special forms
    /// per design.md §1280-1297. Returns true if the call shape matches;
    /// in that case sub-expression walks (for `Atomic.new(LIT)` /
    /// `Mutex.new(LIT)`) have already been performed.
    fn module_binding_call_is_special_form(
        &mut self,
        callee: &Expr,
        args: &[CallArg],
        binding_name: &str,
    ) -> bool {
        if self.const_init_strict {
            return false;
        }
        let ExprKind::Path { segments, .. } = &callee.kind else {
            return false;
        };
        if segments.len() != 2 || segments[1] != "new" {
            return false;
        }

        match segments[0].as_str() {
            // The closure body is permitted to be arbitrary — it runs
            // at first access, not at compile time. Slice 10 of the
            // module-binding work will gate captures to other
            // compile-time bindings only.
            "LazyLock" => args.len() == 1 && matches!(args[0].value.kind, ExprKind::Closure { .. }),
            "OnceLock" | "OnceCell" => args.is_empty(),
            // `Vec.new()` / `VecDeque.new()` lower to the canonical empty
            // `{ptr=null, len=0, cap=0}` aggregate at codegen — see
            // `assoc_call.rs`'s shared `Vec/VecDeque && method == "new"` arm,
            // and `module_bindings.rs`'s matching const-init lowering. The
            // null-ptr-cap-0 representation is the runtime invariant for
            // empty Vec, so no heap allocation is needed and the value is
            // a true compile-time constant.
            "Vec" | "VecDeque" => args.is_empty(),
            // `Map.new()` / `Set.new()` are NOT a zero-shaped aggregate
            // (unlike Vec): `runtime/src/map.rs::karac_map_new` installs
            // per-instance hash seeds + a vtable before any op can run.
            // The const-init walker therefore admits them only as a
            // structural permission; codegen emits a placeholder `null`
            // `ptr` global and fills it from a `__karac_static_init`
            // prologue (`karac_map_new(...)`) that runs before `main`'s
            // body — see `declare_module_bindings` /
            // `finalize_module_binding_static_init` in
            // `src/codegen/module_bindings.rs`. `Set[T]` reuses the same
            // runtime via `karac_map_new` with `val_size = 0`.
            "Map" | "Set" => args.is_empty(),
            // Atomic.new / Mutex.new take a single argument that must
            // itself be a permitted constant-init form.
            "Atomic" | "Mutex" => {
                if args.len() != 1 {
                    return false;
                }
                self.check_module_binding_init(&args[0].value, binding_name);
                true
            }
            _ => false,
        }
    }

    fn reject_module_binding_init(&mut self, e: &Expr, binding_name: &str, what: &str) {
        if self.const_init_strict {
            // §14.14: a resource's default is evaluated into a static, so it
            // is a constant expression too; run-time setup is an override.
            let (subject, help) = if self.const_init_serde_default {
                (
                    format!("`#[serde(default: ..)]` of field `{binding_name}`"),
                    "use `#[serde(default)]`, which takes the field type's `default()`, \
                     or a constant: a literal, a named constant, or a literal built from them \
                     (design.md §9)"
                        .to_string(),
                )
            } else if self.const_init_resource_default {
                (
                    format!("the default provider of `effect resource {binding_name}`"),
                    format!(
                        "a provider that needs run-time setup is built in `main` and \
                         installed with `with_provider[{binding_name}](p, || ..)` \
                         (core-semantics.md §14.14)"
                    ),
                )
            } else {
                (
                    format!("constant '{binding_name}' initializer"),
                    "build the value in `main`, or a function it calls, and pass it down"
                        .to_string(),
                )
            };
            self.type_error(
                format!(
                    "error[E_MODULE_BINDING_EFFECTFUL_INIT]: {subject} must be a compile-time \
                     constant; {what} requires run-time evaluation (design.md § Constants). \
                     Permitted forms: literals, arithmetic / boolean / comparison operations \
                     over constants, enum variants, struct and tuple literals of constants, \
                     list and repeat literals at an 'Array' type, and other constants\nhelp: \
                     {help}"
                ),
                e.span,
                TypeErrorKind::ModuleBindingEffectfulInit,
            );
            return;
        }
        self.type_error(
            format!(
                "error[E_MODULE_BINDING_EFFECTFUL_INIT]: module-level binding '{}' \
                 initializer must be a compile-time constant expression; {} requires \
                 runtime evaluation. Permitted forms: literals, references to other \
                 module-level bindings, arithmetic / boolean / comparison operations \
                 over permitted forms, struct / enum-variant constructors over \
                 permitted forms, tuple and fixed-size 'Array' literals, and the \
                 recognized special forms 'LazyLock.new(|| ...)', 'OnceLock.new()', \
                 'OnceCell.new()', 'Atomic.new(LITERAL)', 'Mutex.new(LITERAL)', \
                 'Vec.new()', 'VecDeque.new()', 'Map.new()', 'Set.new()'",
                binding_name, what,
            ),
            e.span,
            TypeErrorKind::ModuleBindingEffectfulInit,
        );
    }

    // ── Block & Statement ───────────────────────────────────────

    pub(super) fn infer_block(&mut self, block: &Block) -> Type {
        self.note_end_mut_let_rewrites(block);
        self.lint_filled_list_literals(block);
        self.local_scope.push();
        let mut diverged = false;
        let saved_arm = self.braceless_arm_assign;
        self.braceless_arm_assign = Self::braceless_arm_block(block);
        for stmt in &block.stmts {
            diverged |= self.check_stmt(stmt) == Type::Never;
        }
        self.braceless_arm_assign = saved_arm;
        let ty = if let Some(ref expr) = block.final_expr {
            let t = self.infer_expr(expr);
            // The un-annotated twin of the tail above: `let x = { w.r };`
            // reaches the `let` site as a BLOCK, so the initializer's own
            // check never sees the projection.
            self.warn_partial_move_of_drop_struct(expr, &t);
            // B-2026-09-06-31 — the borrowed-root twin of the un-annotated tail.
            self.warn_borrow_projection_copy(expr, &t);
            self.note_ref_result(expr);
            t
        } else if diverged {
            // A tail-less block whose body diverges (e.g. `{ return e; }`)
            // never falls through — it is bottom, not unit. See #12.
            Type::Never
        } else {
            Type::Unit
        };
        self.local_scope.pop();
        ty
    }

    /// Diagnose unsolved generic type parameters in a synthesis-mode
    /// inferred type. Currently called from `let x = e;` and
    /// `let pat = e else …` when the user supplied no type annotation:
    /// without a check-mode expected type to pin them, any `TypeParam(T)`
    /// in `inferred` that isn't an enclosing function/impl generic is
    /// unsolvable at this site. Item 131 sub-step 2a.
    /// Link a binding to the bare `[]` literal that left its type
    /// un-inferrable, so the diagnostic raised at the eventual USE can anchor
    /// its caret on the literal instead (B-2026-08-25-31).
    ///
    /// See [`TypeChecker::uninferrable_binding_origins`] for why this is
    /// recorded here and why it is exact-or-nothing. The `None` arm is
    /// load-bearing: without it a stale entry from an earlier binding of the
    /// same name could be read by a later, unrelated inference failure and
    /// produce a confidently wrong caret.
    fn record_uninferrable_binding_origin(
        &mut self,
        pattern: &Pattern,
        inferred: &Type,
        value: &Expr,
    ) {
        let PatternKind::Binding(name) = &pattern.kind else {
            return;
        };
        if !type_mentions_error(inferred) {
            return;
        }
        match sole_bare_empty_literal_span(value) {
            Some(span) => {
                self.uninferrable_binding_origins.insert(name.clone(), span);
            }
            None => {
                self.uninferrable_binding_origins.remove(name);
            }
        }
    }

    /// B-2026-08-29-39 — an ANNOTATED `let` whose RHS is a polymorphic literal
    /// records the literal's UNINSTANTIATED type, not the binding's.
    ///
    /// `check_expr(value, &declared)` verifies the RHS against the annotation
    /// but does not re-record it, so a bare `None` in
    /// `let x: Option[Node] = None;` leaves `expr_types[value.span]` holding
    /// `Option[TypeParam("T")]` where the binding is `Option[Shared("Node")]`.
    /// Measured, on exactly that program.
    ///
    /// That is not a cosmetic mismatch, because downstream passes read the
    /// RHS type as the BINDING's type. `use_classifier`'s `Let` arm keys
    /// `local_types` off `expr_types[value.span]`, and `is_copy_type` answers
    /// `Option[T]` by asking whether every argument is `Copy` — a bare
    /// `TypeParam` is not, so the binding was scored non-`Copy` and every
    /// later use became a `Consume`. For an RC type that is wrong twice over:
    /// `Option[Shared(_)]` IS `Copy` (a use bumps a refcount, it does not move
    /// the binding), so `f(x); f(x)` drew a spurious use-after-move, and
    /// `karac check` returned EXIT 1 on a program every backend compiles and
    /// runs correctly. The same annotation spelled `= Some(..)` was clean,
    /// because THAT RHS records the instantiated type.
    ///
    /// Narrow on purpose: it fires only when the annotation is fully concrete
    /// and the recorded RHS type is not, so it can only ever replace an
    /// unresolved type with the resolved one the annotation already committed
    /// to. A generic annotation (`let v: Vec[T] = Vec.new()` inside `fn f[T]`)
    /// is left exactly as it was.
    /// Whether `e` builds an enum variant: `None`, `Some(x)`, `Err(e)`,
    /// `Shape.Circle`, `Shape.Circle(r)`. Such a value is never a reference.
    fn is_variant_constructor(&self, e: &Expr) -> bool {
        let builtin = |n: &str| matches!(n, "Some" | "None" | "Ok" | "Err");
        let path = |segments: &[String]| match segments {
            [n] => builtin(n),
            [en, v] => self
                .env
                .enums
                .get(en)
                .is_some_and(|info| info.variants.iter().any(|(n, _)| n == v)),
            _ => false,
        };
        let names = |c: &Expr| match &c.kind {
            ExprKind::Identifier(n) => builtin(n),
            ExprKind::Path { segments, .. } => path(segments),
            _ => false,
        };
        match &e.kind {
            ExprKind::Call { callee, .. } => names(callee),
            _ => names(e),
        }
    }

    fn record_declared_type_for_polymorphic_rhs(&mut self, value: &Expr, declared: &Type) {
        if !type_is_fully_concrete(declared) {
            return;
        }
        let key = SpanKey::from_span(&value.span);
        match self.expr_types.get(&key) {
            Some(recorded) if !type_is_fully_concrete(recorded) => {
                self.expr_types.insert(key, declared.clone());
            }
            _ => {}
        }
    }

    /// design.md § Type inference: "An unsolved variable is an error at the
    /// end of the body". A call whose result keeps a type parameter nothing
    /// in the body fixes (the new error type of `r.or_else(|x| Ok(x * 2))`,
    /// used only through `.unwrap_or(0)`) has no layout, so it is refused
    /// here rather than in the MIR builder. A binding's own check already
    /// reports at the `let`, so a body that said it once says nothing more.
    fn check_unsolved_call_results(&mut self, body: &Block, gp: &[String], errors_before: usize) {
        if self.errors[errors_before..]
            .iter()
            .any(|e| matches!(e.kind, TypeErrorKind::CannotInferTypeParam))
        {
            return;
        }
        let in_scope: HashSet<&str> = gp
            .iter()
            .map(|s| s.as_str())
            .chain(self.enclosing_bounds.keys().map(|s| s.as_str()))
            .chain(["Self"])
            .collect();
        let mut found: Option<(Span, String, Type)> = None;
        // `it.collect() == v` with `v`'s type known: the collection named
        // at the call, `Vec[i64].from_iter(it) == v` (kata 2113).
        let mut from_iter: Option<(String, Vec<crate::resolver::TextEdit>)> = None;
        crate::span_visitor::for_each_expr_in_block(body, &mut |e| {
            if found.is_some() {
                return;
            }
            // The receiver of a method call: its type is final there, where
            // a call's own recorded type may predate the context that fixes
            // it (`s.chars().collect()` returned as a `Vec[char]`).
            // B-2026-10-29-36: an operand of a comparison or an arithmetic
            // operator whose type is a bare unsolved parameter is final there
            // too. `==` takes its own `Rhs` (`PartialEq[Rhs]`), so
            // `s.chars().collect() == t` fixes nothing. A nested one there
            // (`f(x) == Ok(true)`'s `Result[bool, E]`) is fixed by the other
            // side after the operand's type was recorded.
            // B-2026-11-18-10: an f-string hole, and an argument of `print` or
            // `println`, takes any `Display` value and fixes no type, so a
            // bare unsolved parameter there (`f"{it.collect()}"`) is final
            // too; it used to reach the MIR builder as "does not lower".
            let (operands, bare): (Vec<&Expr>, bool) = match &e.kind {
                // `i64.parse(it.collect())`: a number type's `parse` takes a
                // `Str`, and a view parameter fixes nothing about what
                // `collect` builds, so a bare unsolved parameter there is
                // final; it reached the MIR builder as "does not lower"
                // (B-2026-12-04-14). A plain function's `Str` parameter is
                // the same, in the `Call` arm below.
                ExprKind::MethodCall {
                    object,
                    method,
                    args,
                    ..
                } if matches!(method.as_str(), "parse" | "from_str_radix")
                    && matches!(&object.kind, ExprKind::Identifier(n)
                        if matches!(n.as_str(),
                            "i8" | "i16" | "i32" | "i64" | "i128" | "isize"
                            | "u8" | "u16" | "u32" | "u64" | "u128" | "usize"
                            | "f32" | "f64")) =>
                {
                    (args.iter().map(|a| &a.value).collect(), true)
                }
                ExprKind::MethodCall { object, .. } => (vec![object.as_ref()], false),
                ExprKind::Binary { op, left, right } if !matches!(op, BinOp::And | BinOp::Or) => {
                    (vec![left.as_ref(), right.as_ref()], true)
                }
                ExprKind::InterpolatedStringLit(parts) => (
                    parts
                        .iter()
                        .filter_map(|p| match p {
                            ParsedInterpolationPart::Expr(e, _) => Some(e.as_ref()),
                            _ => None,
                        })
                        .collect(),
                    true,
                ),
                // Not any call's argument: a parameter that fixes it
                // (`take(v: Vec[char])`, `Some(..)` under an annotated `let`)
                // leaves the argument's recorded type unsolved (B-2026-11-18-14).
                ExprKind::Call { callee, args, .. }
                    if matches!(&callee.kind, ExprKind::Identifier(n)
                        if matches!(n.as_str(), "print" | "println" | "eprint" | "eprintln")) =>
                {
                    (args.iter().map(|a| &a.value).collect(), true)
                }
                // An argument whose parameter is the callee's own bare `T`,
                // which no other parameter and not the result carries
                // (`show[T: Display](x: T)`): the call fixes nothing there,
                // and nothing else reaches the temporary, so it is final
                // (B-2026-11-18-14). A parameter of a fixed type, or a `T`
                // the result carries (`Some(..)`, `id(..)`), is left alone.
                ExprKind::Call { callee, args, .. } => {
                    let ExprKind::Identifier(n) = &callee.kind else {
                        return;
                    };
                    let Some(sig) = self.env.functions.get(n.as_str()) else {
                        return;
                    };
                    if sig.params.len() != args.len() {
                        return;
                    }
                    let mentions = |t: &Type, p: &str| {
                        let others: HashSet<&str> = sig
                            .generic_params
                            .iter()
                            .map(|g| g.as_str())
                            .filter(|g| *g != p)
                            .chain(["Self"])
                            .collect();
                        find_unbound_type_param(t, &others).is_some()
                    };
                    let mut lone: Vec<&Expr> = args
                        .iter()
                        .zip(&sig.params)
                        .filter(|(_, pt)| {
                            // A `Str` parameter is a view: it fixes nothing
                            // about what a `collect` argument builds
                            // (B-2026-12-04-14).
                            {
                                let pt = match pt {
                                    Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
                                    t => t,
                                };
                                matches!(pt, Type::Str)
                                    || matches!(pt, Type::Named { name, .. }
                                        if matches!(name.as_str(), "Str" | "StringSlice"))
                            }
                        })
                        .map(|(a, _)| &a.value)
                        .collect();
                    lone.extend(
                        args.iter()
                            .zip(&sig.params)
                            .enumerate()
                            .filter(|(i, (_, pt))| {
                                // A bare parameter borrows: `x: T` is a `ref T`.
                                let pt = match pt {
                                    Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
                                    t => t,
                                };
                                let Type::TypeParam(p) = pt else {
                                    return false;
                                };
                                sig.generic_params.contains(p)
                                    && !mentions(&sig.return_type, p)
                                    && !sig
                                        .params
                                        .iter()
                                        .enumerate()
                                        .any(|(j, o)| j != *i && mentions(o, p))
                            })
                            .map(|(_, (a, _))| &a.value),
                    );
                    (lone, true)
                }
                _ => return,
            };
            for operand in operands {
                if !matches!(
                    operand.kind,
                    ExprKind::MethodCall { .. } | ExprKind::Call { .. }
                ) {
                    continue;
                }
                // By node, not span: a method call's span is its
                // receiver's, so the span table can hold the receiver's
                // type where the call's own result is the unsolved
                // parameter (`show(text.chars().collect())`,
                // B-2026-12-04-14).
                let recorded = self
                    .node_types
                    .get(&operand.id)
                    .map(|(t, _)| t)
                    .or_else(|| self.expr_types.get(&SpanKey::from_span(&operand.span)));
                let fallback = Type::TypeParam("C".to_string());
                let t = match recorded {
                    Some(Type::Ref(t) | Type::MutRef(t)) => t.as_ref(),
                    Some(t) => t,
                    None => &fallback,
                };
                // A bare `collect` handed to a `Str` parameter: checked
                // against the view, its recorded type can spell the slot
                // (`Str`) or its receiver, never the unsolved `C` the MIR
                // builder later refuses. The position itself is the
                // evidence -- a view fixes nothing it builds
                // (B-2026-12-04-14).
                let collect_to_str = bare
                    && matches!(&operand.kind, ExprKind::MethodCall { method, args, .. }
                        if method == "collect" && args.is_empty())
                    && match &e.kind {
                        ExprKind::MethodCall {
                            object: recv,
                            method: m,
                            ..
                        } => {
                            matches!(m.as_str(), "parse" | "from_str_radix")
                                && matches!(&recv.kind, ExprKind::Identifier(_))
                        }
                        ExprKind::Call {
                            callee,
                            args: call_args,
                            ..
                        } => {
                            matches!(&callee.kind, ExprKind::Identifier(n)
                            if self.env.functions.get(n.as_str()).is_some_and(|sig| {
                                call_args.iter().zip(&sig.params).any(|(a, pt)| {
                                    std::ptr::eq(&a.value, operand)
                                        && {
                                            let pt = match pt {
                                                Type::Ref(inner) | Type::MutRef(inner) => {
                                                    inner.as_ref()
                                                }
                                                t => t,
                                            };
                                            matches!(pt, Type::Str)
                                                || matches!(pt, Type::Named { name, .. }
                                                    if matches!(
                                                        name.as_str(),
                                                        "Str" | "StringSlice"
                                                    ))
                                        }
                                })
                            }))
                        }
                        _ => false,
                    };
                if !collect_to_str
                    && (recorded.is_none()
                        || matches!(t, Type::Pointer { .. })
                        || bare != matches!(t, Type::TypeParam(_)))
                {
                    continue;
                }
                let unsolved = if collect_to_str {
                    Some("C")
                } else {
                    find_unbound_type_param(t, &in_scope)
                };
                if let Some(name) = unsolved {
                    found = Some((
                        operand.span,
                        name.to_string(),
                        if collect_to_str {
                            Type::TypeParam("C".to_string())
                        } else {
                            t.clone()
                        },
                    ));
                    if let (
                        ExprKind::Binary {
                            op: BinOp::Eq | BinOp::NotEq,
                            left,
                            right,
                        },
                        ExprKind::MethodCall {
                            object,
                            method,
                            args,
                            args_close_span,
                            ..
                        },
                    ) = (&e.kind, &operand.kind)
                    {
                        let other = if std::ptr::eq(left.as_ref(), operand) {
                            right
                        } else {
                            left
                        };
                        let other_ty = self.expr_types.get(&SpanKey::from_span(&other.span)).map(
                            |t| match t {
                                Type::Ref(t) | Type::MutRef(t) => t.as_ref().clone(),
                                t => t.clone(),
                            },
                        );
                        // The call ends at its `)`, and `.collect()` is the ten
                        // characters before it: the receiver's own span can stop
                        // short of its text (`(0..n)`, whose range ends before
                        // `n` and its paren; kata 1666).
                        let end = args_close_span.offset + args_close_span.length;
                        let from = end.saturating_sub(".collect()".len());
                        let end = if from >= object.span.offset { end } else { 0 };
                        if let Some(o) = other_ty.filter(|o| {
                            (matches!(o, Type::Named { .. } | Type::Str))
                                && type_is_fully_concrete(o)
                                && method == "collect"
                                && args.is_empty()
                                && end > from
                        }) {
                            let shown = type_display(&o);
                            from_iter = Some((
                                format!(
                                    "a comparison does not fix what `collect` builds -- name \
                                     the collection at the call, as the other side has it: \
                                     `{shown}.from_iter(it)`"
                                ),
                                vec![
                                    crate::resolver::TextEdit {
                                        offset: object.span.offset,
                                        length: 0,
                                        replacement: format!("{shown}.from_iter("),
                                    },
                                    crate::resolver::TextEdit {
                                        offset: from,
                                        length: end - from,
                                        replacement: ")".to_string(),
                                    },
                                ],
                            ));
                        }
                    }
                    // A `collect` of `char`s handed to a `Str` parameter
                    // (`i64.parse(it.collect())`, B-2026-12-04-14): the
                    // collection it wants is a `String`, named at the call.
                    if from_iter.is_none() {
                        if let ExprKind::MethodCall {
                            object,
                            method,
                            args,
                            args_close_span,
                            ..
                        } = &operand.kind
                        {
                            let end = args_close_span.offset + args_close_span.length;
                            let from = end.saturating_sub(".collect()".len());
                            let whole = Span {
                                length: end.saturating_sub(object.span.offset),
                                ..object.span
                            };
                            let char_items = self
                                .collect_items
                                .get(&SpanKey::from_span(&whole))
                                .is_some_and(|item| self.resolved_now(item) == Type::Char);
                            let str_arg = match &e.kind {
                                ExprKind::MethodCall {
                                    object: recv,
                                    method: m,
                                    ..
                                } => {
                                    matches!(m.as_str(), "parse" | "from_str_radix")
                                        && matches!(&recv.kind, ExprKind::Identifier(_))
                                }
                                ExprKind::Call {
                                    callee,
                                    args: call_args,
                                    ..
                                } => {
                                    let ExprKind::Identifier(n) = &callee.kind else {
                                        return;
                                    };
                                    let Some(sig) = self.env.functions.get(n.as_str()) else {
                                        return;
                                    };
                                    call_args.iter().zip(&sig.params).any(|(a, pt)| {
                                        std::ptr::eq(&a.value, operand) && {
                                            let pt = match pt {
                                                Type::Ref(inner) | Type::MutRef(inner) => {
                                                    inner.as_ref()
                                                }
                                                t => t,
                                            };
                                            matches!(pt, Type::Str)
                                                || matches!(pt, Type::Named { name, .. }
                                                if matches!(
                                                    name.as_str(),
                                                    "Str" | "StringSlice"
                                                ))
                                        }
                                    })
                                }
                                _ => false,
                            };
                            if str_arg
                                && char_items
                                && method == "collect"
                                && args.is_empty()
                                && from >= object.span.offset
                                && end > from
                            {
                                from_iter = Some((
                                    "a `Str` parameter does not fix what `collect` builds \
                                     -- name the collection at the call: \
                                     `String.from_iter(it)`"
                                        .to_string(),
                                    vec![
                                        crate::resolver::TextEdit {
                                            offset: object.span.offset,
                                            length: 0,
                                            replacement: "String.from_iter(".to_string(),
                                        },
                                        crate::resolver::TextEdit {
                                            offset: from,
                                            length: end - from,
                                            replacement: ")".to_string(),
                                        },
                                    ],
                                ));
                            }
                        }
                    }
                    return;
                }
            }
        });
        // B-2026-11-03-7: the operand of a `?` whose value a statement
        // discards (`Err(1)?;`, `g()?;`). Nothing after it can fix its
        // `Ok` type, so an unbound parameter there is final.
        let mut discarded: Option<(Span, String, Type, bool)> = None;
        if found.is_none() {
            crate::span_visitor::for_each_stmt_in_block(body, &mut |s| {
                if discarded.is_some() {
                    return;
                }
                let StmtKind::Expr(e) = &s.kind else { return };
                let ExprKind::Question(operand) = &e.kind else {
                    return;
                };
                let Some(t) = self.expr_types.get(&SpanKey::from_span(&operand.span)) else {
                    return;
                };
                if let Some(name) = find_unbound_type_param(t, &in_scope) {
                    let err_literal = matches!(&operand.kind, ExprKind::Call { callee, .. }
                        if matches!(&callee.kind, ExprKind::Identifier(n) if n == "Err"));
                    discarded = Some((operand.span, name.to_string(), t.clone(), err_literal));
                }
            });
        }
        if let Some((span, name, ty, err_literal)) = discarded {
            let fix = if err_literal {
                "to return the error, write `return Err(..)`"
            } else {
                "bind the result with a type annotation (`let v: <type> = ..?;`)"
            };
            self.type_error(
                format!(
                    "cannot infer type parameter '{name}' of `{}`, this `?` operand's \
                     type: the statement discards its value, so nothing in the body \
                     fixes it (design.md § Type inference); {fix}",
                    type_display(&ty)
                ),
                span,
                TypeErrorKind::CannotInferTypeParam,
            );
            return;
        }
        if let Some((span, name, ty)) = found {
            let of = if matches!(ty, Type::TypeParam(_)) {
                String::new()
            } else {
                format!(" of `{}`", type_display(&ty))
            };
            let advice = match &from_iter {
                Some((advice, _)) => advice.clone(),
                None => "bind the result with a type annotation".to_string(),
            };
            self.type_error(
                format!(
                    "cannot infer type parameter '{name}'{of}, this call's result: \
                     nothing in the body fixes it (design.md § Type inference); {advice}"
                ),
                span,
                TypeErrorKind::CannotInferTypeParam,
            );
            if let Some((_, edits)) = from_iter {
                self.error_fix_diffs
                    .insert(SpanKey::from_span(&span), edits);
            }
        }
    }

    /// B-2026-11-06-11: an assignment to a binding whose type still holds a
    /// variable (`best = Some(x)` after `let mut best = None;`) is the later
    /// use that solves it. The value's own unbound parameters (`T` of
    /// `Err("bad")`) are opened too, so the two unify; the value is then
    /// checked against the solved slot as before.
    /// The type of an assignment's target binding `target` (typed `t`) once
    /// the value assigned to it has had its say: a literal no use has fixed
    /// yet takes the value's number type, read through any borrow (`b = y`
    /// with `y: i32` or `ref i32`); anything else settles it to its default
    /// (B-2026-11-07-57).
    fn fix_literal_from_assigned(&mut self, target: &Expr, t: &Type, value: &Expr) -> Type {
        let Some((id, kind)) = self.unbound_literal_var(t) else {
            return t.clone();
        };
        let mark = (self.errors.len(), self.warnings.len());
        let value_ty = self.infer_expr_open(value);
        self.errors.truncate(mark.0);
        self.warnings.truncate(mark.1);
        let mut have = self.resolved_now(&value_ty);
        while let Type::Ref(inner) | Type::MutRef(inner) = have {
            have = *inner;
        }
        let same_kind_var = self
            .unbound_literal_var(&have)
            .is_some_and(|(_, k)| k == kind);
        if same_kind_var || (super::inference::literal_takes(kind, &have) && have != Type::Error) {
            super::inference::unify_types(
                &Type::TypeVar(id),
                &have,
                &mut self.env.substitutions,
                &mut self.env.const_substitutions,
            );
            return self.resolved_now(t);
        }
        let settled = self.settle_literals(t);
        self.record_expr_type(&target.span, &settled);
        self.record_node_type(target.id, &settled);
        settled
    }

    fn solve_open_slot_from(&mut self, value: &Expr, slot: Type) -> Type {
        let no_names: HashMap<super::types::TypeVarId, String> = HashMap::new();
        let no_consts: HashMap<super::types::ConstVarId, String> = HashMap::new();
        let resolve = |tc: &Self, t: &Type| {
            super::inference::resolve_type_vars(
                t,
                &tc.env.substitutions,
                &no_names,
                &tc.env.const_substitutions,
                &no_consts,
            )
        };
        let slot = resolve(self, &slot);
        // A target's literal the value already met (`fix_literal_from_assigned`)
        // stays open for the value's own literal, which inferred bare here
        // would settle to its default (`b = 5`).
        if !super::exprs::contains_type_var(&slot) || self.unbound_literal_var(&slot).is_some() {
            return slot;
        }
        let mark = (self.errors.len(), self.warnings.len());
        let value_ty = self.infer_expr(value);
        self.errors.truncate(mark.0);
        self.warnings.truncate(mark.1);
        if matches!(value_ty, Type::Error) {
            return slot;
        }
        let (value_ty, _) = self.open_unbound_params(value_ty);
        // A `ref` to a `Copy` value is read as the value where one is
        // expected (core-semantics §5.10), so `best = r` with `r: ref
        // (i64, i64)` solves the open `(0, 0)` slot as a tuple, not as a
        // reference (kata 2419, B-2026-11-21-44).
        let value_ty = match value_ty {
            Type::Ref(inner) | Type::MutRef(inner)
                if !matches!(slot, Type::Ref(_) | Type::MutRef(_))
                    && self.is_copy_type_during_check(&inner) =>
            {
                *inner
            }
            t => t,
        };
        super::inference::unify_types(
            &slot,
            &value_ty,
            &mut self.env.substitutions,
            &mut self.env.const_substitutions,
        );
        resolve(self, &slot)
    }

    /// B-2026-11-06-11: design.md § Type inference — `let mut best = None;`
    /// introduces a variable a later use solves (`best = Some(x)`). A type
    /// parameter the initializer leaves unbound (`T` of `None`, of
    /// `none_of()`, of `make()`) becomes a fresh variable in the binding's
    /// type, judged once the program has been checked
    /// (`report_unsolved_call_vars`). A pointer's pointee too; a sized
    /// pointer method before then is its own use-site check.
    /// A closure checked against a return type its call leaves open
    /// (`group.spawn(|| { .. Ok(x) })`, `spawn[T]`'s `T`) whose body leaves a
    /// parameter unbound (`Ok`'s `E`) opens it as a variable a later use
    /// solves (`let r: Result[i64, String] = h.join()`), as a `let` does
    /// (B-2026-11-06-11): the body's tail, the call's variable and the
    /// closure's own type all take it (B-2026-11-06-38).
    pub(super) fn open_unsolved_closure_tail(
        &mut self,
        expected_ret: &Type,
        body_ty: Type,
        body: &Expr,
    ) -> Type {
        // The variable the call's parameter was bound to, if the body bound
        // it.
        let mut root = None;
        let mut cur = expected_ret.clone();
        while let Type::TypeVar(id) = cur {
            match self.env.substitutions.get(&id) {
                Some(next) => {
                    root = Some(id);
                    cur = next.clone();
                }
                None => break,
            }
        }
        // A return type the callee leaves to its own parameter (`spawn[T]`'s
        // `T`), or a variable the body bound.
        if root.is_none() && !matches!(cur, Type::TypeParam(_) | Type::TypeVar(_)) {
            return body_ty;
        }
        let mut tail = body;
        while let ExprKind::Block(b) = &tail.kind {
            match &b.final_expr {
                Some(e) => tail = e,
                None => break,
            }
        }
        let opened = self.open_unsolved_let_params(body_ty.clone(), tail);
        if let (Some(root), true) = (root, opened != body_ty) {
            self.env.substitutions.insert(root, opened.clone());
        }
        opened
    }

    /// The type `other` is checked against in `v[a..b] = other`: the copy
    /// reads it as a slice, the conversion a call boundary makes (design.md
    /// § Index and IndexMut), so a `Vec` or an array of the range's element
    /// type is taken as it is, and a list literal builds one
    /// (B-2026-11-19-5). Anything else is checked against the range's
    /// slice type.
    fn range_assign_source_slot(&mut self, target: &Expr, value: &Expr, slot: Type) -> Type {
        let ExprKind::Index { index, .. } = &target.kind else {
            return slot;
        };
        if !matches!(index.kind, ExprKind::Range { .. }) {
            return slot;
        }
        let Type::Slice { element, .. } = &slot else {
            return slot;
        };
        if matches!(&value.kind, ExprKind::ArrayLiteral(es) if !es.is_empty()) {
            return Type::Named {
                name: "Vec".to_string(),
                args: vec![element.as_ref().clone()],
            };
        }
        let Some(found) = self
            .expr_types
            .get(&SpanKey::from_span(&value.span))
            .cloned()
        else {
            return slot;
        };
        let mut have = self.resolved_now(&found);
        while let Type::Ref(inner) | Type::MutRef(inner) = have {
            have = *inner;
        }
        let found_elem = match &have {
            Type::Named { name, args } if name == "Vec" && args.len() == 1 => &args[0],
            Type::Array { element, .. } => element.as_ref(),
            _ => return slot,
        };
        if self.resolved_now(found_elem) == self.resolved_now(element) {
            found
        } else {
            slot
        }
    }

    /// `v[a..b] = other` copies elements in, so it needs `T: Copy`
    /// (collections.md, `[a..b]=`); for any other `T` the spelling is
    /// `v[a..b].clone_from_slice(other)`, which `karac fix` writes
    /// (B-2026-11-06-30). The lowering's refusal was the only word.
    fn reject_range_assign_non_copy(&mut self, target: &Expr, value: &Expr, target_ty: &Type) {
        let ExprKind::Index { index, .. } = &target.kind else {
            return;
        };
        if !matches!(index.kind, ExprKind::Range { .. }) {
            return;
        }
        let elem = match target_ty {
            Type::Slice { element, .. } => element.as_ref(),
            _ => return,
        };
        if matches!(elem, Type::Error | Type::TypeVar(_)) || self.is_copy_type_during_check(elem) {
            return;
        }
        let target_end = target.span.offset + target.span.length;
        let value_end = value.span.offset + value.span.length;
        let span = Span {
            line: target.span.line,
            column: target.span.column,
            offset: target.span.offset,
            length: value_end.saturating_sub(target.span.offset),
        };
        self.type_error(
            format!(
                "assigning to a range copies elements in, which needs `{}: Copy`; \
                 clone them in with `clone_from_slice` instead (collections.md, `[a..b]=`)",
                type_display(elem)
            ),
            span,
            TypeErrorKind::TypeMismatch,
        );
        if value.span.offset > target_end {
            self.error_fix_diffs.insert(
                SpanKey::from_span(&span),
                vec![
                    crate::resolver::TextEdit {
                        offset: target_end,
                        length: value.span.offset - target_end,
                        replacement: ".clone_from_slice(".to_string(),
                    },
                    crate::resolver::TextEdit {
                        offset: value_end,
                        length: 0,
                        replacement: ")".to_string(),
                    },
                ],
            );
        }
    }

    pub(super) fn open_unsolved_let_params(&mut self, inferred: Type, value: &Expr) -> Type {
        // A pointer's pointee opens too (`let p = ptr.null();`): a later use
        // can fix it (`take(p)` with `take(p: *const u8)`), and one nothing
        // fixes is the inference error below rather than a type MIR cannot
        // lower (design.md §15, `ptr.null` takes `T` from the expected type).
        if matches!(inferred, Type::Error) {
            return inferred;
        }
        // A tuple literal of calls that each leave a parameter open
        // (`(a.collect(), b.collect())`, both `collect`'s `C`) opens each
        // element on its own: opened by name over the whole tuple, the two
        // `C`s became one variable, so the elements had to be one type
        // (kata 2353, B-2026-11-21-45).
        if let (ExprKind::Tuple(elems), Type::Tuple(tys)) = (&value.kind, &inferred) {
            if elems.len() == tys.len() && tys.iter().any(super::types::contains_type_param) {
                let opened = elems
                    .iter()
                    .zip(tys.clone())
                    .map(|(e, t)| self.open_unsolved_let_params(t, e))
                    .collect();
                let ty = Type::Tuple(opened);
                // The tuple's own node takes the opened type too, so it
                // lowers at what the elements solve.
                if let Some((_, frame)) = self.node_types.get(&value.id).cloned() {
                    self.node_types.insert(value.id, (ty.clone(), frame));
                }
                return ty;
            }
        }
        // A call whose whole type is a parameter it left open (`collect`'s
        // `C`, which the generic path keeps out of its frame) takes the
        // variable as that argument too (B-2026-11-09-56).
        let bare = match &inferred {
            Type::TypeParam(n) => Some(n.clone()),
            _ => None,
        };
        let (ty, mut vars) = self.open_unbound_params(inferred);
        // A variable the initializer left open itself (`Vec.new()`'s
        // element, a closure parameter nothing typed) is judged at the end
        // too, unless the call that made it already registered it (B-2026-11-06-15).
        let mut own = Vec::new();
        // A `comptime` block's type is the code it splices, known only then.
        if !matches!(value.kind, ExprKind::Comptime(_)) {
            super::exprs::visible_var_ids(&self.resolved_now(&ty), &mut own);
        }
        let closure = matches!(value.kind, ExprKind::Closure { .. });
        for id in own {
            let known = vars.iter().any(|(v, _)| *v == id)
                || self
                    .unsolved_call_vars
                    .iter()
                    .any(|(_, vs)| vs.iter().any(|(v, _)| *v == id));
            if !known {
                let name = if closure { "<closure>" } else { "T" };
                vars.push((id, name.to_string()));
            }
        }
        if !vars.is_empty() {
            vars.sort_by(|a, b| a.1.cmp(&b.1));
            self.note_collection_vars(&ty);
            self.unsolved_call_vars.push((value.span, vars.clone()));
            // The initializer's own node takes the opened type, so the type
            // the body solves is what the call's arguments are read off
            // (`resolved_node_tables`) and what `None` is built at.
            if let Some((_, frame)) = self.node_types.get(&value.id).cloned() {
                self.node_types.insert(value.id, (ty.clone(), frame));
            }
            // The call's own type arguments name the same parameter
            // (`spawn`'s `T = Result[i64, E]`): they take the variables too,
            // so the monomorph is the solved one (B-2026-11-06-38).
            let subs: HashMap<String, SubstValue> = vars
                .iter()
                .map(|(id, n)| (n.clone(), SubstValue::Type(Type::TypeVar(*id))))
                .collect();
            if let Some(frame) = self.node_call_subs.get_mut(&value.id) {
                for t in frame.values_mut() {
                    *t = substitute_type_params(t, &subs);
                }
                if let Some((id, name)) = vars.iter().find(|(_, n)| Some(n) == bare.as_ref()) {
                    frame.entry(name.clone()).or_insert(Type::TypeVar(*id));
                }
            }
            // A closure's result its body's last call left open (`|v|
            // v.iter().collect()`, `collect`'s `C`) is that call's: the call
            // takes the variable, so what a use of the closure solves is
            // what the call builds (B-2026-11-09-40).
            if let ExprKind::Closure { body, .. } = &value.kind {
                self.open_closure_tail_params(body, &vars, &subs);
            }
        }
        ty
    }

    /// A closure literal's type, called where it is written: each parameter
    /// its result leaves unbound becomes a variable the call's context
    /// solves, taken by the body's tail call too, and judged with the other
    /// open lets when nothing does (B-2026-11-10-18).
    pub(super) fn open_called_closure_result(
        &mut self,
        callee_ty: Type,
        body: &Expr,
        span: &Span,
    ) -> Type {
        let (Type::Function { return_type, .. } | Type::OnceFunction { return_type, .. }) =
            &callee_ty
        else {
            return callee_ty;
        };
        let (opened, vars) = self.open_unbound_params((**return_type).clone());
        if vars.is_empty() {
            return callee_ty;
        }
        let subs: HashMap<String, SubstValue> = vars
            .iter()
            .map(|(id, n)| (n.clone(), SubstValue::Type(Type::TypeVar(*id))))
            .collect();
        self.open_closure_tail_params(body, &vars, &subs);
        self.unsolved_call_vars.push((*span, vars));
        let mut callee_ty = callee_ty;
        if let Type::Function { return_type, .. } | Type::OnceFunction { return_type, .. } =
            &mut callee_ty
        {
            **return_type = opened;
        }
        callee_ty
    }

    /// The tail call of a closure body whose type names one of `vars`'
    /// parameters takes the variable, in its type and as its own type
    /// argument.
    pub(super) fn open_closure_tail_params(
        &mut self,
        body: &Expr,
        vars: &[(super::types::TypeVarId, String)],
        subs: &HashMap<String, SubstValue>,
    ) {
        // The body's value and each `return` in it (not a nested closure's)
        // are the closure's result alike: `|x| { return v.iter().collect(); }`
        // leaves `C` open just as a tail `collect()` does (B-2026-11-26-77).
        let mut results: Vec<&Expr> = vec![body];
        match &body.kind {
            ExprKind::Block(b) => {
                crate::closure_escape::collect_outer_return_values(b, &mut results)
            }
            _ => crate::closure_escape::collect_returns_in_expr(body, &mut results),
        }
        for result in results {
            self.open_closure_result_call(result, vars, subs);
        }
    }

    /// One result expression of a closure body, walked through blocks to its
    /// value: a call there whose type names one of `vars`' parameters takes
    /// the variable (see [`Self::open_closure_tail_params`]).
    fn open_closure_result_call(
        &mut self,
        result: &Expr,
        vars: &[(super::types::TypeVarId, String)],
        subs: &HashMap<String, SubstValue>,
    ) {
        let mut tail = result;
        while let ExprKind::Block(b) = &tail.kind {
            match b.final_expr.as_deref() {
                Some(e) => tail = e,
                None => return,
            }
        }
        if !matches!(
            tail.kind,
            ExprKind::MethodCall { .. } | ExprKind::Call { .. }
        ) || tail.id.is_dummy()
        {
            return;
        }
        let Some((tail_ty, frame)) = self.node_types.get(&tail.id).cloned() else {
            return;
        };
        let opened = substitute_type_params(&tail_ty, subs);
        if opened == tail_ty {
            return;
        }
        self.node_types.insert(tail.id, (opened, frame));
        let call_frame = self.node_call_subs.entry(tail.id).or_default();
        for (id, name) in vars {
            if tail_ty == Type::TypeParam(name.clone()) {
                call_frame.entry(name.clone()).or_insert(Type::TypeVar(*id));
            }
        }
        for t in call_frame.values_mut() {
            *t = substitute_type_params(t, subs);
        }
    }

    /// Each type parameter `ty` leaves unbound (not the enclosing item's,
    /// not an `impl Trait`'s spelling) replaced by a fresh variable.
    pub(super) fn open_unbound_params(
        &mut self,
        mut ty: Type,
    ) -> (Type, Vec<(super::types::TypeVarId, String)>) {
        let in_scope: HashSet<String> = self
            .enclosing_bounds
            .keys()
            .cloned()
            .chain(["Self".to_string()])
            .collect();
        let mut vars = Vec::new();
        loop {
            let scope: HashSet<&str> = in_scope.iter().map(|s| s.as_str()).collect();
            let Some(name) = find_unbound_type_param(&ty, &scope).map(|s| s.to_string()) else {
                break;
            };
            if self.env.traits.contains_key(&name) || vars.iter().any(|(_, n)| n == &name) {
                break;
            }
            let Type::TypeVar(id) = self.env.fresh_type_var() else {
                break;
            };
            let subs: HashMap<String, SubstValue> =
                std::iter::once((name.clone(), SubstValue::Type(Type::TypeVar(id)))).collect();
            ty = substitute_type_params(&ty, &subs);
            vars.push((id, name));
        }
        (ty, vars)
    }

    fn check_unsolved_type_param(&mut self, inferred: &Type, span: &Span) {
        if matches!(inferred, Type::Error) {
            return;
        }
        // A raw pointer whose pointee is unresolved is a LEGAL value —
        // construction is safe (design.md § Raw Pointer Construction: "Building a
        // raw pointer ... does not require unsafe; the construction itself has no
        // UB risk"). `let p = ptr.null()` with an un-pinned `T` must NOT error at
        // the binding; the pointee only has to be known where it is USED through a
        // size-dependent method (`read`/`write`/`offset`/…), which the
        // `E_RAW_POINTER_UNRESOLVED_POINTEE` check at the method-call site reports
        // (design.md § "Method dispatch on raw pointers requires a known pointee":
        // the diagnostic underlines the read site, not the construction). Deferring
        // here is what makes that focused, single diagnostic possible.
        if matches!(inferred, Type::Pointer { .. }) {
            return;
        }
        let unbound_type: Option<String> = {
            // `Self` in a trait's default body is the implementor, never a
            // parameter waiting to be inferred.
            let in_scope: HashSet<&str> = self
                .enclosing_bounds
                .keys()
                .map(|s| s.as_str())
                .chain(["Self"])
                .collect();
            find_unbound_type_param(inferred, &in_scope).map(|s| s.to_string())
        };
        if let Some(name) = unbound_type {
            self.type_error(
                format!(
                    "cannot infer type parameter '{}'; add a type annotation to this binding",
                    name
                ),
                *span,
                TypeErrorKind::CannotInferTypeParam,
            );
        }
        // Const generics slice 3b sub-step (h): const-param analog.
        // Surfaces `cannot infer const parameter 'N'` for return-only
        // / bounds-only const-params that the call-site solver
        // couldn't pin from arguments (e.g.
        // `fn f[const N: i64]() -> Array[i64, N]` called as `let x = f();`
        // without an annotation).
        let unbound_const: Option<String> = {
            let in_scope: HashSet<&str> =
                self.enclosing_bounds.keys().map(|s| s.as_str()).collect();
            find_unbound_const_param(inferred, &in_scope).map(|s| s.to_string())
        };
        if let Some(name) = unbound_const {
            self.type_error(
                format!(
                    "cannot infer const parameter '{}': nothing at the call fixes it \
                     (design.md § Type inference); add a type annotation to this binding",
                    name
                ),
                *span,
                TypeErrorKind::CannotInferTypeParam,
            );
        }
    }

    /// Returns the statement's *flow type*: `Type::Never` when the
    /// statement diverges (a trailing `return x;` / `break;` /
    /// True when `expr` is a `with_provider[R](provider, closure)` call —
    /// `Call(Index(Ident|Path("with_provider"), R), [_, _])`, the same shape
    /// the cross-task check in `infer_call` and the interpreter's
    /// `match_with_provider` recognize. Used to key the
    /// `wp_result_types` recording (B-2026-07-31-20).
    fn is_with_provider_call_shape(expr: &Expr) -> bool {
        let ExprKind::Call { callee, args } = &expr.kind else {
            return false;
        };
        if args.len() != 2 {
            return false;
        }
        let ExprKind::Index { object, .. } = &callee.kind else {
            return false;
        };
        match &object.kind {
            ExprKind::Identifier(n) => n == "with_provider",
            ExprKind::Path { segments, .. } => segments.as_slice() == ["with_provider"],
            _ => false,
        }
    }

    /// `continue;`, or a call to a `-> !` function like `panic(..)` /
    /// `process.exit(..)` in statement position), else `Type::Unit`.
    /// `infer_block` / `check_block_against` consume this so a tail-less
    /// block whose last statement diverges types as `Never` rather than
    /// `Unit` — letting `let x = if c { v } else { return e; };` and the
    /// `match`-arm-block analog typecheck via the never-as-bottom
    /// coercion (phase-12 #12). Only `StmtKind::Expr` can carry
    /// divergence; every other statement form completes normally.
    pub(super) fn check_stmt(&mut self, stmt: &Stmt) -> Type {
        let saved = self.current_stmt.replace(stmt.span);
        let ty = self.check_stmt_framed(stmt);
        self.current_stmt = saved;
        ty
    }

    fn check_stmt_framed(&mut self, stmt: &Stmt) -> Type {
        // A statement-position lint attribute (`#[allow(lint)] stmt;`) becomes
        // a frame around exactly this statement — its subexpressions included,
        // nothing after it. The overrides live on
        // `Program::stmt_lint_overrides` rather than on `Stmt`; see the field's
        // comment for why (B-2026-08-21-12).
        let stmt_lints = self
            .program
            .stmt_lint_overrides
            .get(&crate::resolver::SpanKey::from_span(&stmt.span))
            .cloned();
        if let Some(overrides) = stmt_lints {
            self.lint_override_stack.push(overrides);
            let ty = self.check_stmt_inner(stmt);
            self.lint_override_stack.pop();
            return ty;
        }
        self.check_stmt_inner(stmt)
    }

    /// design.md § "The index operator (`expr[i]`)" — reject reading a
    /// non-`Copy` element out of a container in VALUE position.
    ///
    /// `Index.index` is `fn index(ref self, idx) -> ref T`, so `v[i]` produces
    /// a BORROW. Binding it by value reads through that reference, which the
    /// dereference rule already restricts to `T: Copy`; and `Index.index_set`
    /// takes `val: T` by value, which a `ref T` cannot supply, so
    /// `v[i] = v[j]` falls to the same rule. Underneath both is that a
    /// container is not partially movable — there is no `Vec` with a hole in
    /// it, and Kāra has no per-slot drop flags.
    ///
    /// Scope is deliberately the two forms design.md pins (a `let`
    /// initializer and an assignment RHS). Other value positions — notably a
    /// call argument, `f(v[i])` — read an element by value too and are the
    /// same rule, but they are a much larger blast radius and are tracked
    /// separately rather than swept in silently here.
    ///
    /// The `.clone()` fix-it is offered ONLY when the element type actually
    /// has one. B-2026-07-29-31 is the standing lesson: the Mend loop is an
    /// LLM acting on this sentence, so a confident wrong steer (suggesting
    /// `.clone()` on a move-only struct, which then fails with `no method
    /// 'clone'`) is worse than offering no fix-it at all.
    /// Whether `name` is declared `shared struct` / `shared enum`.
    ///
    /// `lower_type_expr` normally yields `Type::Shared(name)` for these, but a
    /// container's ELEMENT can reach here still spelled `Type::Named` — a
    /// `shared enum` element of a `Vec` did, which is how the exemption came to
    /// miss the self-hosted compiler's `Vec[TypeExpr]` entirely. Checking the
    /// declaration covers both spellings, and the declaration is the thing the
    /// rule actually cares about.
    pub(super) fn name_is_shared_decl(&self, name: &str) -> bool {
        // Through the ENV, not `program.items`: the items list is this module's
        // only, and a shared type is routinely declared elsewhere — the
        // self-hosted compiler's `TypeExpr` lives in `ast.kara` while the reads
        // are in `codegen.kara`, so an items-only lookup exempted none of them.
        self.env
            .structs
            .get(name)
            .map(|i| i.is_shared)
            .or_else(|| self.env.enums.get(name).map(|i| i.is_shared))
            .unwrap_or(false)
    }

    /// B-2026-09-04-15 — whether `name` is declared `shared` OR `par`, i.e.
    /// whether its values are RC/Arc boxes rather than inline aggregates.
    ///
    /// [`Self::name_is_shared_decl`] deliberately answers only for `shared`,
    /// because its callers ask "does copying this retain?" — true of a `shared`
    /// handle. This asks the different question "is the OWNER a refcounted box
    /// that an alias may outlive?", and `par` is exactly as refcounted as
    /// `shared` (the two flags are mutually exclusive spellings of the same
    /// storage, Arc rather than Rc). Measured: the use-after-free below
    /// reproduces byte-for-byte on `sync struct`.
    fn name_is_rc_backed_decl(&self, name: &str) -> bool {
        self.env
            .structs
            .get(name)
            .map(|i| i.is_shared || i.is_par)
            .or_else(|| self.env.enums.get(name).map(|i| i.is_shared || i.is_par))
            .unwrap_or(false)
    }

    /// B-2026-09-04-15 — [`Self::place_named_type`] widened by one variant.
    ///
    /// That helper answers only for `Type::Named`, and a `shared` / `par` value
    /// is spelled `Type::Shared(name)` — a distinct variant carrying the name
    /// directly, not a `Named` wrapping it (see the note in `types.rs`). So the
    /// original returns `None` for exactly the receivers this rule is about,
    /// which is why it needs its own resolver rather than a call. Kept separate
    /// rather than widening the shared one: every existing caller asks about
    /// INLINE aggregates, and teaching that helper to answer for RC boxes would
    /// silently enrol them in rules written when it could not.
    fn rc_place_type_name(&self, expr: &Expr) -> Option<String> {
        let ty = match &expr.kind {
            ExprKind::Identifier(n) => self.local_scope.lookup(n.as_str())?.clone(),
            ExprKind::SelfValue => self.current_self_type.clone()?,
            ExprKind::FieldAccess { object, field } => {
                let owner = self.rc_place_type_name(object)?;
                self.env
                    .structs
                    .get(&owner)?
                    .fields
                    .iter()
                    .find(|(n, _, _)| n == field)
                    .map(|(_, t, _)| t.clone())?
            }
            _ => return None,
        };
        match ty {
            Type::Named { name, .. } | Type::Shared(name) => Some(name),
            _ => None,
        }
    }

    /// B-2026-09-04-15 — the owner of a non-`Copy` field being moved OUT of a
    /// `shared` / `par` struct, if that is what `value` is.
    ///
    /// The structural twin of [`Self::partial_move_of_drop_struct`], and every
    /// exemption there is an exemption here for the same reasons — a `Copy`
    /// field is read not moved, an RC-retain copy makes no hole, a borrow-typed
    /// position takes no ownership. What differs is the OWNER test: that rule
    /// asks whether the struct has its own `impl Drop` (so its destructor would
    /// walk a half-populated value); this one asks whether the struct is
    /// refcounted, because then the hole is visible to every OTHER handle and
    /// outlives the move entirely.
    /// B-2026-09-04-17 — is a field of this type MOVED out of the refcounted
    /// box on a read (leaving a hole every other handle can see), or COPIED?
    ///
    /// The copied set is measured and pinned elsewhere: `String` / `Vec` /
    /// `Map` / `Set` are deep-copied by codegen (B-2026-08-28-14 / -20 / -49,
    /// and `test_e2e_shared_struct_heap_field_read_is_a_copy`), so they are not
    /// holes and must not be rejected — without that exclusion this rule fails
    /// five tests whose whole subject is that the read IS a copy.
    ///
    /// The moved set is a plain non-RC-backed STRUCT (B-2026-09-04-15), and —
    /// measured by this row — a TUPLE with such an element, or an
    /// `Option`/`Result` with such a payload. Recursive so that nesting
    /// (`(Option[R], i64)`) answers through the same rule as its parts, and so
    /// that a scalar payload answers NO.
    fn shared_field_move_shape_is_moved(&self, ty: &Type) -> bool {
        match ty {
            Type::Tuple(elems) => elems
                .iter()
                .any(|e| self.shared_field_move_shape_is_moved(e)),
            // B-2026-09-04-28 — `Array[E, N]`, previously excluded. It was
            // excluded because the shape could not be MEASURED: a field read
            // through an array element did not compile on any compiled backend,
            // so there was no reachable hole to reject. Closing that gap made
            // the measurement possible and it lands in the MOVED half, like the
            // tuple and `Option` shapes beside it — dead-binding form,
            // `shared struct ShA { a: Array[R, 2] }`, the alias printing
            // `alias 1/<garbage>` where `--interp` prints `alias 1/tag1`,
            // valgrind `Invalid read of size 2`.
            //
            // NOTE WHICH NODE THIS IS. The exclusion used to be the name
            // `"Array"` in the `Type::Named` list below, and that entry was
            // DEAD: an array is `Type::Array { element, size }`, its own
            // variant, so it never reached that match arm and fell through to
            // the `_ => false` tail. The exclusion held for the right answer by
            // the wrong route, which is why removing the name alone changed
            // nothing measurable — the arm has to be here.
            //
            // Recursive on the element for the same reason every other arm is:
            // `Array[i64, 2]` reads, aliases and frees correctly on both
            // backends (valgrind clean), and rejecting it would be a regression
            // on valid code.
            Type::Array { element, .. } => self.shared_field_move_shape_is_moved(element),
            Type::Named { name, args } => {
                if matches!(name.as_str(), "Option" | "Result") {
                    return args
                        .iter()
                        .any(|a| self.shared_field_move_shape_is_moved(a));
                }
                // The copied set.
                if matches!(
                    name.as_str(),
                    "Vec" | "VecDeque" | "String" | "Map" | "HashMap" | "Set" | "HashSet"
                ) {
                    return false;
                }
                self.env.structs.contains_key(name.as_str()) && !self.name_is_rc_backed_decl(name)
            }
            _ => false,
        }
    }

    fn shared_field_move_owner(&self, value: &Expr, ty: &Type) -> Option<String> {
        if !matches!(
            value.kind,
            ExprKind::FieldAccess { .. } | ExprKind::TupleIndex { .. }
        ) {
            return None;
        }
        if matches!(ty, Type::Error | Type::Never)
            || self.is_copy_type_during_check(ty)
            || self.copy_is_only_an_rc_retain(ty)
            || matches!(ty, Type::Function { .. } | Type::TypeParam(_))
        {
            return None;
        }
        if matches!(ty, Type::Ref(_) | Type::MutRef(_) | Type::Slice { .. }) {
            return None;
        }
        // Only a plain AGGREGATE field is actually moved out of the box. A
        // `String` / `Vec` / `Map` / `Set` field read off a shared struct is
        // DEEP-COPIED by codegen — that is what B-2026-08-28-14, -20 and -49
        // fixed, and `test_e2e_shared_struct_heap_field_read_is_a_copy` pins
        // it: the box keeps its buffer, an alias still reads it, so there is
        // no hole and nothing to reject. Measured the hard way — without this
        // gate the rule fails 5 tests whose whole subject is that the read IS
        // a copy, and it would have re-broken three fixed leak rows.
        //
        // A nested plain STRUCT field is the shape that has no such copy, and
        // it is the one the use-after-free was measured on. Whether a tuple,
        // `Array` or `Option` field behaves like the copied set or the moved
        // set is NOT measured here, so they are left alone rather than guessed
        // into the rule — recorded as the remainder on B-2026-09-04-15.
        // B-2026-09-04-17 — the TUPLE and `Option`/`Result` shapes, measured and
        // now covered. That row split them out as unmeasured; both are in the
        // MOVED half, and the hole is worse than the plain-struct one this rule
        // was built for:
        //
        //   shared struct ShT { t: (R, i64) }   alias read after the moved-out
        //                                       value dies -> valgrind `Invalid
        //                                       read of size 2`, and the alias
        //                                       prints garbage (`alias 1/alia`)
        //                                       where `--interp` prints `1/tag1`
        //   shared struct ShO { o: Option[R] }  the compiled binary SEGFAULTS;
        //                                       4 invalid reads under valgrind
        //
        // The hazard is only visible once the moved-out binding is DEAD: with
        // the alias read while it is still live, both shapes come back clean on
        // every surface. That is the false negative this rule's own filing row
        // was one probe away from recording.
        //
        // `Array` was excluded here for one release, because the shape could
        // not be measured at all: a field read off an `Array[R, N]` element did
        // not COMPILE — "cannot resolve field on this receiver" — and the same
        // gap hit a PLAIN struct, so it was not shared-specific and there was
        // no reachable use-after-free to reject. B-2026-09-04-28 closed that
        // gap and took the measurement this row's remainder asked for, in the
        // dead-binding form it warned was the only one that shows the hazard:
        //
        //   shared struct ShA { a: Array[R, 2] }   alias prints `alias 1/<garbage>`
        //                                          where `--interp` prints
        //                                          `alias 1/tag1`; valgrind
        //                                          `Invalid read of size 2`
        //
        // So it is in the MOVED half with its two siblings, and the exclusion
        // is gone rather than merely re-justified.
        //
        // Both new arms recurse through `shared_field_move_shape_is_moved` so a
        // SCALAR payload stays accepted: `(i64, i64)` and `Option[i64]` read,
        // alias and free correctly on both backends (measured, valgrind clean),
        // and rejecting them would be a straight regression for valid code.
        if !self.shared_field_move_shape_is_moved(ty) {
            return None;
        }
        let object = match &value.kind {
            ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => object,
            _ => return None,
        };
        let owner = self.rc_place_type_name(object)?;
        if !self.name_is_rc_backed_decl(&owner) {
            return None;
        }
        // The root must be an owned binding, exactly as the `Drop` twin
        // requires: through a `ref` parameter the projection COPIES rather than
        // moves, so the box keeps its field and there is no hole to observe.
        let mut cur = value;
        loop {
            match &cur.kind {
                ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
                    cur = object;
                }
                ExprKind::Identifier(n) => {
                    let borrowed = self.current_fn_ref_params.contains(n.as_str())
                        && matches!(
                            self.local_scope.lookup(n.as_str()),
                            Some(Type::Ref(_) | Type::MutRef(_))
                        );
                    return (!borrowed).then_some(owner);
                }
                ExprKind::SelfValue => {
                    return (!self.current_fn_ref_params.contains("self")).then_some(owner);
                }
                _ => return None,
            }
        }
    }

    /// B-2026-09-04-15 — reject moving a non-`Copy` field out of a `shared` /
    /// `par` struct.
    ///
    /// A refcounted box is not partially movable, for the same reason a `Vec`
    /// is not: there is no `Sh` with a hole in it, and unlike a plain struct
    /// the hole is reachable from every OTHER handle. `let h2 = h; let r = h.a;`
    /// runs `r`'s `Drop` body and frees its buffer while `h2` still points at
    /// the box, so `h2.a` is a read of freed memory — measured with valgrind
    /// reporting an invalid read inside a freed block, on both compiled
    /// backends and under `--interp`, and identically for `par`.
    ///
    /// This is the same rule Rust enforces for `Rc<T>`: a shared handle derefs
    /// to a borrow, and you may clone out of it or borrow into it, but never
    /// take ownership of a part. Rejecting it here is also what makes
    /// B-2026-09-04-13's field walk correct by construction — with no move-out
    /// possible, the box is the sole owner of its fields and the walk has
    /// nothing to collide with.
    pub(super) fn reject_shared_field_move(&mut self, value: &Expr, ty: &Type) {
        let Some(owner) = self.shared_field_move_owner(value, ty) else {
            return;
        };
        self.emit_shared_field_move(value, ty, &owner);
    }

    /// The `shared`/`par` box a strict-core move out of `value` crosses,
    /// when the projection's root is an OWNED binding: `h.name` with
    /// `h: own Holder`, or a `let` of one. Through such a root the place is
    /// borrowed only because the box lends its fields, so §3.7's "reached
    /// through `h`, which does not own it" would blame a borrow the program
    /// does not have; E_SHARED_FIELD_MOVE names the box (B-2026-11-17-135).
    fn core_shared_box_owner(&self, value: &Expr) -> Option<String> {
        let ExprKind::Identifier(r) = &Self::projection_root(value).kind else {
            return None;
        };
        if self.current_fn_d5_params.contains_key(r)
            || self.local_scope.is_view(r)
            || matches!(
                self.local_scope.lookup(r),
                None | Some(Type::Ref(_) | Type::MutRef(_))
            )
        {
            return None;
        }
        let mut cur = value;
        let mut owner = None;
        while let ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } =
            &cur.kind
        {
            if let Some(name) = self.rc_place_type_name(object) {
                if self.name_is_rc_backed_decl(&name) {
                    owner = Some(name);
                }
            }
            cur = object;
        }
        owner
    }

    /// E_SHARED_FIELD_MOVE at `value`, once per site: the partial-move rule
    /// and the strict-core projection rule can both reach the same move.
    fn emit_shared_field_move(&mut self, value: &Expr, ty: &Type, owner: &str) {
        if self
            .errors
            .iter()
            .any(|e| e.span == value.span && e.message.starts_with("error[E_SHARED_FIELD_MOVE]"))
        {
            return;
        }
        let has_clone = self.type_supports_clone(ty);
        // The keyword the program wrote on `owner` (`par` is the former
        // spelling of `sync`, core-semantics §6.3; B-2026-11-23-72).
        let sync = self.env.structs.get(owner).is_some_and(|s| s.is_par)
            || self.env.enums.get(owner).is_some_and(|e| e.is_par);
        let keyword = if sync { "sync" } else { "shared" };
        let message = if has_clone {
            format!(
                "error[E_SHARED_FIELD_MOVE]: cannot move a field out of `{owner}`, which is \
                 declared `{keyword}`: the value is a counted handle, so any other handle \
                 to it would still see the moved-from field — and would read it after this \
                 field's `Drop` body has run and its buffer is freed. Take an independent \
                 copy (`.clone()`), or borrow the field instead"
            )
        } else {
            format!(
                "error[E_SHARED_FIELD_MOVE]: cannot move a field out of `{owner}`, which is \
                 declared `{keyword}`: the value is a counted handle, so any other handle \
                 to it would still see the moved-from field — and would read it after this \
                 field's `Drop` body has run and its buffer is freed. Borrow the field \
                 instead. (No `.clone()` is offered: this field type does not have one.)"
            )
        };
        if has_clone {
            // Behaviour-PRESERVING migration, the shape `karac fix` can apply
            // mechanically: the field is already being read out, so appending
            // `.clone()` keeps the program's meaning and only makes the copy
            // explicit — exactly what the index-move rule's fix-it does.
            self.type_error_with_fix_it(
                message,
                value.span,
                TypeErrorKind::TypeMismatch,
                crate::typechecker::FixIt {
                    span: Span {
                        offset: value.span.offset + value.span.length,
                        length: 0,
                        line: value.span.line,
                        column: value.span.column,
                    },
                    replacement: ".clone()".to_string(),
                },
            );
        } else {
            self.type_error(message, value.span, TypeErrorKind::TypeMismatch);
        }
    }

    /// Whether copying a value of this type duplicates nothing but reference
    /// counts — the exemption test for [`Self::warn_borrow_projection_copy`].
    ///
    /// True for a `shared` handle, and for an `Option` / `Result` / tuple
    /// built only out of those and `Copy` scalars. Deliberately shallow past
    /// that: a `Vec[shared T]` copy DOES duplicate the element buffer (while
    /// retaining each element), so it is a real copy and stays reportable.
    pub(super) fn copy_is_only_an_rc_retain(&self, ty: &Type) -> bool {
        match ty {
            Type::Shared(_) => true,
            // A `weak` slot is read through an upgrade and stored through a
            // downgrade: only counts move (B-2026-10-26-5).
            Type::Weak(_) => true,
            // A `sync` enum is as counted as a `shared` one (B-2026-10-25-12).
            Type::Named { name, args } if self.name_is_rc_backed_decl(name) => {
                let _ = args;
                true
            }
            Type::Named { name, args } if matches!(name.as_str(), "Option" | "Result") => {
                !args.is_empty()
                    && args.iter().any(|a| self.copy_is_only_an_rc_retain(a))
                    && args.iter().all(|a| {
                        self.copy_is_only_an_rc_retain(a) || self.is_copy_type_during_check(a)
                    })
            }
            Type::Tuple(elems) => {
                !elems.is_empty()
                    && elems.iter().any(|e| self.copy_is_only_an_rc_retain(e))
                    && elems.iter().all(|e| {
                        self.copy_is_only_an_rc_retain(e) || self.is_copy_type_during_check(e)
                    })
            }
            _ => false,
        }
    }

    /// B-2026-09-01-4 — warn that reading a non-`Copy` field out of a
    /// BORROWED value mints an implicit copy the source never asked for.
    ///
    /// `let m = s.r;` where `s: ref S` does not move `s.r` (it cannot — the
    /// caller still owns it) and does not borrow it either (Kāra has no
    /// borrow spelling for a projection yet). Both backends improvise the
    /// third option: they COPY. For a heap-bearing field that is a deep copy
    /// (`clone_ref_chain_field_move_rhs`, B-2026-07-21-11, which exists to
    /// stop the double-free the aliasing bit-copy caused); for a heap-free
    /// one it is a bit-copy. Either way there are now TWO values where the
    /// author wrote one, so a user `Drop` body runs twice and an allocation
    /// happens that is invisible at the use site.
    ///
    /// ## Why a warning and not an error
    ///
    /// design.md § "The dereference operator" says a non-`Copy` value may be
    /// read through a reference "only via methods (`.clone()`, field
    /// projection, etc.)", which read strictly makes this an error — and the
    /// sibling `E_INDEX_MOVE_NON_COPY` enforces exactly that strict reading
    /// one level down, for `v[i]`.
    ///
    /// The index rule could be an error because it has a fix-it that costs
    /// nothing: `ref v[i]`. This shape does not. `ref s.r` is
    /// `E_REF_OPERAND_UNSUPPORTED` ("only `ref <sequence>[i]` is supported in
    /// v1"), and `.clone()` is unavailable on a type with no `Clone`. design.md
    /// already set the precedent when it gated the index rejection on the
    /// borrow form landing first — "rejecting the form before the borrow
    /// spelling works would leave those sites with a diagnostic and no way to
    /// satisfy it". The same gate applies here, so the rule is stated and made
    /// VISIBLE now, and promoted to an error when `ref <place>` lands.
    ///
    /// ## Scope
    ///
    /// The two value positions the sibling rule covers: a `let` initializer and
    /// an assignment RHS. Both were measured to copy, on all three surfaces.
    ///
    /// B-2026-09-14-10 — THE CALL-ARGUMENT SENTENCE THAT USED TO STAND HERE WAS
    /// A FALSE CLAIM, and is corrected rather than deleted because the
    /// exemption it justified is still in force. It read "A CALL ARGUMENT
    /// (`eat(s.r)`) is deliberately NOT included — measured, it mints no copy
    /// and runs the `Drop` body exactly once". That is true of a callee that
    /// DISCARDS the argument and false of one that STORES it, on every call
    /// spelling. Measured, four surfaces per cell:
    ///
    /// ```text
    ///   consume(w.r)      free fn, discards    ONE body
    ///   v.push(w.r)       builtin, stores      TWO
    ///   keep(w.r, mut v)  free fn, stores      TWO
    ///   Sk.take(w.r)      assoc fn, discards   ONE
    ///   k.put(w.r)        method, stores       TWO
    /// ```
    ///
    /// So the copy tracks whether the callee KEEPS the value, and the call
    /// spelling decides nothing. The exemption stays for now because widening
    /// it needs the callee's AST `Function` at the general argument site
    /// (`exprs.rs`, beside `warn_partial_move_of_drop_struct`), which has the
    /// parameter type and not the callee — `fn_moves_param_into_outliving_place`
    /// and its `_via_call` sibling are the predicates it would ask. The
    /// discarding cells' single body is the behaviour that stays: design.md
    /// § "Field projection off a borrow" now states the elision
    /// (B-2026-09-14-10), so a widened warning would report only the storing
    /// callees.
    ///
    /// What the exemption is NOT is a statement about call arguments as a
    /// class: every storing callee copies today, unreported.
    ///
    /// The `.clone()` fix-it is behaviour-PRESERVING, exactly as the index
    /// rule's is: the read already copies, so spelling the copy changes
    /// nothing but its visibility. It is offered only when the type actually
    /// has a `.clone()` (B-2026-07-29-31's standing lesson — a confident wrong
    /// steer is worse than no fix-it).
    /// Is `value` a FIELD / tuple projection whose chain root is a BORROW — a
    /// `ref` / `mut ref` parameter, or `ref self`, still bound as one at this
    /// point in the body?
    ///
    /// Extracted from [`Self::warn_borrow_projection_copy`], whose whole
    /// subject is the copy such a projection makes, so that
    /// [`Self::reject_partial_move_variant_pattern`] can DECLINE on exactly
    /// the same class rather than re-deriving it (B-2026-09-16-24). The two
    /// rules want opposite things from one predicate: one REPORTS the copy,
    /// the other must not call that copy a partial move of the original.
    pub(super) fn projection_rooted_in_borrow(&self, value: &Expr) -> bool {
        self.rooted_in_borrow(value, false)
    }

    /// v2 core §4.6: is this scrutinee a place the function does not own,
    /// so that its pattern bindings are `ref`s? A projection off a borrow, a
    /// view, or an index (or a projection of one). Answers `false` outside
    /// the strict commands, which keep legacy's binding rules.
    pub(super) fn scrutinee_core_borrowed(&self, value: &Expr) -> bool {
        if !self.cli_lint_overrides.strict_core {
            return self.library_methods_from_source && self.library_view_scrutinee(value);
        }
        let mut root = value;
        while let ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } =
            &root.kind
        {
            // A place reached through a `shared` handle counts as borrowed.
            if self.expr_is_shared_handle(object) {
                return true;
            }
            root = object;
        }
        matches!(root.kind, ExprKind::Index { .. })
            || (matches!(root.kind, ExprKind::SelfValue)
                && self.current_fn_ref_params.contains("self"))
            || self.rooted_in_borrow(value, true)
            || self.core_map_get_view(value, false)
            || self.core_map_get_view(value, true)
    }

    /// `value` as written when it is an element of a local this function
    /// owns (`s[i]`, `s[i].f`, `o.v[i]`), reached through no reference,
    /// view or `shared` handle. Its plain non-`Copy` bindings are `ref`s
    /// (core semantics §4.6), which only `mut ref` makes writable
    /// (B-2026-11-18-47). `None` otherwise.
    pub(super) fn scrutinee_owned_index(&self, value: &Expr) -> Option<String> {
        let mut cur = value;
        let mut indexed = false;
        loop {
            match &cur.kind {
                ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
                    if self.expr_is_shared_handle(object) {
                        return None;
                    }
                    cur = object;
                }
                ExprKind::Index { object, index } => {
                    if matches!(index.kind, ExprKind::Range { .. })
                        || self.expr_is_shared_handle(object)
                    {
                        return None;
                    }
                    indexed = true;
                    cur = object;
                }
                ExprKind::Identifier(n) => {
                    let owned = !matches!(
                        self.local_scope.lookup(n.as_str()),
                        None | Some(
                            Type::Ref(_)
                                | Type::MutRef(_)
                                | Type::Slice { .. }
                                | Type::Shared(_)
                                | Type::Rc(_)
                                | Type::Arc(_)
                        )
                    ) && !self.current_fn_ref_params.contains(n.as_str())
                        && !self.local_scope.is_view(n.as_str());
                    if !(indexed && owned) {
                        return None;
                    }
                    break;
                }
                _ => return None,
            }
        }
        fn text(e: &Expr) -> Option<String> {
            Some(match &e.kind {
                ExprKind::Identifier(n) => n.clone(),
                ExprKind::Integer(v, ..) => v.to_string(),
                ExprKind::FieldAccess { object, field } => format!("{}.{field}", text(object)?),
                ExprKind::TupleIndex { object, index } => format!("{}.{index}", text(object)?),
                ExprKind::Index { object, index } => format!(
                    "{}[{}]",
                    text(object)?,
                    text(index).unwrap_or_else(|| "..".to_string())
                ),
                _ => return None,
            })
        }
        text(value)
    }

    /// On the MIR pipeline, is `value` a place reached through a reference,
    /// a handle or an index (`self.peeked` in a `mut ref self` method,
    /// `v[i]`)? The builder matches such a place through a shared reborrow,
    /// so a binding of a part that is not `Copy` is a `ref` (core semantics
    /// §4.6).
    fn library_view_scrutinee(&self, value: &Expr) -> bool {
        let mut root = value;
        let mut projected = false;
        loop {
            match &root.kind {
                ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
                    if self.expr_is_shared_handle(object) {
                        return true;
                    }
                    projected = true;
                    root = object;
                }
                ExprKind::Index { .. } => return true,
                ExprKind::SelfValue => return self.current_fn_ref_params.contains("self"),
                ExprKind::Identifier(n) => {
                    return projected
                        && matches!(
                            self.local_scope.lookup(n.as_str()),
                            Some(Type::Ref(_) | Type::MutRef(_))
                        );
                }
                _ => return false,
            }
        }
    }

    /// Is `value` a scrutinee whose `Copy` parts bind as views on the MIR
    /// pipeline (`core_iter_next_scrutinee`)? See
    /// [`Self::current_scrutinee_clone_view`]. `SortedMap.floor` /
    /// `ceiling` were here while their natives handed out clones
    /// (B-2026-10-12-28); they hand out views now (B-2026-11-13-25).
    pub(super) fn lib_clone_view_scrutinee(&self, value: &Expr) -> bool {
        self.core_iter_next_scrutinee(value)
    }

    /// `m.floor(k).expect(..)` / `.unwrap()` on the MIR pipeline: the
    /// unwrapped payload of a [`Self::lib_clone_view_scrutinee`] call
    /// (B-2026-10-12-28).
    fn lib_unwrapped_clone_view(&self, value: &Expr) -> bool {
        if !self.library_methods_from_source || self.cli_lint_overrides.strict_core {
            return false;
        }
        match &value.kind {
            ExprKind::MethodCall { object, method, .. }
                if matches!(method.as_str(), "unwrap" | "expect") =>
            {
                self.lib_clone_view_scrutinee(object)
            }
            _ => false,
        }
    }

    /// `c.iter().next()` on a core collection (B-2026-10-06-74): the item is
    /// a `ref T` (docs/library/collections.md's iteration table), so a `Copy`
    /// part a pattern binds out of it is a view that `*k` reads, as the same
    /// item bound by `for k in c.iter()` already is. Under `karac check` and
    /// on the MIR pipeline; the legacy backends type the item by value.
    fn core_iter_next_scrutinee(&self, value: &Expr) -> bool {
        if !self.library_methods_from_source && !self.cli_lint_overrides.strict_core {
            return false;
        }
        let ExprKind::MethodCall {
            object,
            method,
            args,
            ..
        } = &value.kind
        else {
            return false;
        };
        if method != "next" || !args.is_empty() {
            return false;
        }
        // B-2026-10-13-6: the iterator first bound to a name.
        if let ExprKind::Identifier(n) = &object.kind {
            return self.local_scope.is_lent_iter(n);
        }
        self.core_iter_call(object)
    }

    /// Is `value` of proven path provenance — a path held as text, so a
    /// `.join(x)` on it is Rust's `Path::join`, never Python's
    /// `sep.join(text)` (B-2026-12-30-6)? Only shapes that cannot be a
    /// separator: `env.temp_dir()`, `path.join(a, b)` /
    /// `path.normalize(p)` (either module spelling, or the bare name
    /// the module-binding desugar leaves, proven by its `std.path`
    /// import), a `.join(x)` chain
    /// on one of those, and a name bound to one of those (marked in the
    /// local scope at its `let`, dropped by an unproven assignment).
    /// A plain `String` — `String.from("c")`, a parameter, a literal —
    /// proves nothing: it may as well be the separator.
    pub(super) fn path_proven_expr(&self, value: &Expr) -> bool {
        // A name the program itself binds — a local, or a top-level
        // definition — is not the std module it is spelled like: a local
        // `env` whose `temp_dir()` returns a separator proves nothing.
        let shadowed = |name: &str| {
            self.local_scope.lookup(name).is_some()
                || self.program.items.iter().any(|item| match item {
                    crate::ast::Item::Function(f) => f.name == name,
                    crate::ast::Item::StructDef(s) => s.name == name,
                    crate::ast::Item::EnumDef(e) => e.name == name,
                    crate::ast::Item::UnionDef(u) => u.name == name,
                    crate::ast::Item::ConstDecl(c) => c.name == name,
                    crate::ast::Item::TypeAlias(t) => t.name == name,
                    crate::ast::Item::DistinctType(d) => d.name == name,
                    crate::ast::Item::ModuleBinding(b) => b.name == name,
                    // An import bringing `name` in from anywhere but
                    // `std` itself (`import acme.env;`) binds a custom
                    // module spelled like the std one.
                    crate::ast::Item::Import(d) => d.items.iter().any(|it| {
                        it.alias.as_deref().unwrap_or(&it.name) == name
                            && !(d.path.len() == 1 && d.path[0] == "std" && it.name == name)
                    }),
                    _ => false,
                })
        };
        // A bare name bound to `std.path`'s `member`: the module-binding
        // desugar rewrites `path.join(a, b)` to a bare `join(a, b)`
        // before typechecking, so the genuine spelling arrives here
        // with no module in sight. The proof is that the gated splice
        // brought the stdlib `join` itself into the program (it only
        // splices what an import named), or an import of it still
        // standing (package mode) — a user `fn join`, a local binding,
        // or an import of the same bound name from anywhere else is
        // not proof.
        let std_path_fn = |bound: &str, member: &str| {
            if self.local_scope.lookup(bound).is_some() {
                return false;
            }
            let mut proven = false;
            let library_start = self.program.library_start.unwrap_or(usize::MAX);
            for item in &self.program.items {
                let own = item.span().offset < library_start;
                match item {
                    crate::ast::Item::Import(d) if own => {
                        if d.is_wildcard {
                            if d.path == ["std", "path"] && bound == member {
                                proven = true;
                            }
                            continue;
                        }
                        for it in &d.items {
                            if it.alias.as_deref().unwrap_or(&it.name) == bound {
                                if d.path == ["std", "path"] && it.name == member {
                                    proven = true;
                                } else {
                                    return false;
                                }
                            }
                        }
                    }
                    crate::ast::Item::Function(f) if f.name == bound => {
                        if f.stdlib_origin && bound == member {
                            proven = true;
                        } else if own {
                            return false;
                        }
                    }
                    crate::ast::Item::StructDef(s) if own && s.name == bound => return false,
                    crate::ast::Item::EnumDef(e) if own && e.name == bound => return false,
                    crate::ast::Item::UnionDef(u) if own && u.name == bound => return false,
                    crate::ast::Item::ConstDecl(c) if own && c.name == bound => return false,
                    crate::ast::Item::TypeAlias(t) if own && t.name == bound => return false,
                    crate::ast::Item::DistinctType(d) if own && d.name == bound => return false,
                    crate::ast::Item::ModuleBinding(b) if own && b.name == bound => return false,
                    _ => {}
                }
            }
            proven
        };
        // The module a receiver names: exactly `env` / `path`, or the
        // `std`-qualified spelling. A longer path ending in the same
        // segment (`acme.env`, `foo.bar.path`) is a custom module that
        // merely shares the name, never the std one.
        let module_is = |e: &Expr, module: &str| match &e.kind {
            ExprKind::Identifier(n) => n == module && !shadowed(n),
            ExprKind::Path { segments, .. } => {
                let segs: Vec<&str> = segments.iter().map(String::as_str).collect();
                (segs == [module] || segs == ["std", module])
                    && segments.first().is_some_and(|s| !shadowed(s))
            }
            _ => false,
        };
        match &value.kind {
            ExprKind::Identifier(n) => self.local_scope.is_path_proven(n),
            ExprKind::MethodCall {
                object,
                method,
                args,
                ..
            } => match (method.as_str(), args.len()) {
                ("temp_dir", 0) => module_is(object, "env"),
                ("join", 2) => module_is(object, "path"),
                ("normalize", 1) => module_is(object, "path"),
                ("join", 1) => self.path_proven_expr(object),
                _ => false,
            },
            ExprKind::Call { callee, args } => {
                if let ExprKind::Identifier(n) = &callee.kind {
                    return (args.len() == 2 && std_path_fn(n, "join"))
                        || (args.len() == 1 && std_path_fn(n, "normalize"));
                }
                let ExprKind::Path { segments, .. } = &callee.kind else {
                    return false;
                };
                if segments.first().is_some_and(|s| shadowed(s)) {
                    return false;
                }
                let segs: Vec<&str> = segments.iter().map(String::as_str).collect();
                matches!(
                    (segs.as_slice(), args.len()),
                    (["env", "temp_dir"] | ["std", "env", "temp_dir"], 0)
                        | (["path", "join"] | ["std", "path", "join"], 2)
                        | (["path", "normalize"] | ["std", "path", "normalize"], 1)
                )
            }
            _ => false,
        }
    }

    /// Is `value` `c.iter()` on a core collection, whose items are `ref T`?
    /// Under `karac check` and on the MIR pipeline only, as
    /// [`Self::core_iter_next_scrutinee`].
    pub(super) fn core_iter_call(&self, value: &Expr) -> bool {
        if !self.library_methods_from_source && !self.cli_lint_overrides.strict_core {
            return false;
        }
        let ExprKind::MethodCall {
            object: collection,
            method: iter,
            args: iter_args,
            ..
        } = &value.kind
        else {
            return false;
        };
        if iter != "iter" || !iter_args.is_empty() {
            return false;
        }
        let Some(ty) = self.expr_types.get(&SpanKey::from_span(&collection.span)) else {
            return false;
        };
        let mut t = ty;
        while let Type::Ref(inner) | Type::MutRef(inner) = t {
            t = inner;
        }
        Self::for_iterable_is_core_collection(t)
            || matches!(t, Type::Named { name, .. } if name == "VecDeque")
    }

    /// Is `value` the receiver of a `mut ref self` method, or a place
    /// reached from a `mut ref` through fields alone (`c.s` with `c: mut
    /// ref C`, `self.x` in a `mut ref self` method)? The MIR builder
    /// matches it through a `mut` reborrow, so a binding of a part is a
    /// `mut ref` (`match self { Some(x) => x }` in `Option.get_or_insert`;
    /// core semantics §4.6, B-2026-10-24-15).
    pub(super) fn lib_mut_self_scrutinee(&self, value: &Expr) -> bool {
        if !self.library_methods_from_source || self.cli_lint_overrides.strict_core {
            return false;
        }
        let mut root = value;
        loop {
            match &root.kind {
                ExprKind::SelfValue => return self.current_fn_mut_self,
                ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
                    let shared_ref = self
                        .expr_types
                        .get(&SpanKey::from_span(&object.span))
                        .is_some_and(|t| matches!(t, Type::Ref(_)));
                    if shared_ref || self.expr_is_shared_handle(object) {
                        return false;
                    }
                    root = object;
                }
                ExprKind::Identifier(n) => {
                    return !std::ptr::eq(root, value)
                        && matches!(self.local_scope.lookup(n.as_str()), Some(Type::MutRef(_)));
                }
                _ => return false,
            }
        }
    }

    /// A binding's type under [`Self::library_view_scrutinee`]: a part that
    /// is not `Copy` or a handle is a `ref` into the scrutinee.
    pub(super) fn lib_view_binding_ty(&self, mode: ScrutineeMode, ty: Type) -> Type {
        if !self.library_methods_from_source
            || self.cli_lint_overrides.strict_core
            || !self.current_scrutinee_core_borrowed
            || !matches!(mode, ScrutineeMode::Owned)
            || matches!(
                ty,
                Type::Ref(_) | Type::MutRef(_) | Type::Slice { .. } | Type::Error
            )
            || self.reads_as_value(&ty)
        {
            return ty;
        }
        if self.current_scrutinee_mut_self {
            return Type::MutRef(Box::new(ty));
        }
        Type::Ref(Box::new(ty))
    }

    /// Is `e` (as typed) a `shared` handle, or a reference to one?
    fn expr_is_shared_handle(&self, e: &Expr) -> bool {
        let Some(ty) = self.expr_types.get(&SpanKey::from_span(&e.span)) else {
            return false;
        };
        let ty = match ty {
            Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
            other => other,
        };
        matches!(ty, Type::Shared(_))
            || matches!(ty, Type::Named { name, .. } if self.name_is_shared_decl(name))
    }

    /// v2 core: `Map.get` / `SortedMap.get` hands out `Option[ref V]`, a
    /// view of the stored value. Is `e` such a call, or (with `unwrapped`)
    /// its `.unwrap()` / `.expect(..)`? Answers `false` outside the strict
    /// commands, where legacy types the payload as an owned `V`.
    pub(super) fn core_map_get_view(&self, e: &Expr, unwrapped: bool) -> bool {
        if !self.cli_lint_overrides.strict_core {
            return false;
        }
        let mut e = e;
        if unwrapped {
            match &e.kind {
                ExprKind::MethodCall { object, method, .. }
                    if matches!(method.as_str(), "unwrap" | "expect") =>
                {
                    e = object
                }
                _ => return false,
            }
        }
        let ExprKind::MethodCall { object, method, .. } = &e.kind else {
            return false;
        };
        if !matches!(
            method.as_str(),
            "get" | "floor" | "ceiling" | "lower" | "higher"
        ) {
            return false;
        }
        let Some(mut ty) = self.expr_types.get(&SpanKey::from_span(&object.span)) else {
            return false;
        };
        while let Type::Ref(inner) | Type::MutRef(inner) = ty {
            ty = inner;
        }
        // `SortedMap.floor` / `ceiling` hand out `Option[(ref K, ref V)]`
        // (docs/library/collections.md), views of the entry like `get`'s.
        matches!(ty, Type::Named { name, .. }
            if (method == "get" && matches!(name.as_str(), "Map" | "SortedMap"))
                || name == "SortedMap")
    }

    /// §3.7's refusal names the place and what it is reached through: `u.name`
    /// through the bare parameter `u`, `self.items` through the receiver.
    fn core_borrowed_place_lead(&self, value: &Expr) -> String {
        const LEAD: &str = "cannot move a non-`Copy` value out of a borrowed place";
        let Some(place) = super::core_ref_write::place_text(value) else {
            return LEAD.to_string();
        };
        let through = match &Self::projection_root(value).kind {
            ExprKind::SelfValue => "the receiver `self`, which borrows".to_string(),
            ExprKind::Identifier(r) if self.current_fn_d5_params.contains_key(r) => {
                format!("`{r}`, a bare parameter, which borrows (core-semantics.md §4.1)")
            }
            ExprKind::Identifier(r) => match self.local_scope.lookup(r) {
                Some(Type::Ref(_) | Type::MutRef(_)) => format!("`{r}`, a reference"),
                _ => format!("`{r}`, which does not own it"),
            },
            _ => return LEAD.to_string(),
        };
        format!("{LEAD}: `{place}` is reached through {through}")
    }

    /// For a projection whose root is a binding bound out of a bare
    /// parameter (not the parameter itself): the root, the parameter, where
    /// its `own` goes, and its type as written (B-2026-11-20-85).
    pub(super) fn d5_part_owner(&self, value: &Expr) -> Option<(String, String, Span, String)> {
        let ExprKind::Identifier(root) = &Self::projection_root(value).kind else {
            return None;
        };
        let param = self.local_scope.part_of(root)?;
        if param == root || self.closure_d5_params.contains(param) {
            return None;
        }
        let at = *self.current_fn_d5_params.get(param)?;
        let Some(Type::Ref(inner)) = self.local_scope.lookup(param) else {
            return None;
        };
        Some((root.clone(), param.to_string(), at, type_display(inner)))
    }

    /// Whether `own` on a parameter of the function being checked changes
    /// a signature other packages call: it is a `pub fn` and the program is
    /// a library, with no `fn main` of its own. An application's `pub fn`s
    /// are called only from inside it, so its fix takes `own` like a private
    /// function's (B-2026-11-20-85).
    pub(super) fn d5_own_breaks_api(&self) -> bool {
        if !self.current_fn_is_pub {
            return false;
        }
        let library = self.program.library_start.unwrap_or(usize::MAX);
        !self.program.items.iter().any(|item| {
            matches!(item, Item::Function(f)
                if f.name == "main" && f.self_param.is_none() && f.span.offset < library)
        })
    }

    /// The note a library's `pub fn` gets in place of the `own` fix.
    pub(super) fn d5_own_api_note(param: &str, shown: &str) -> String {
        format!(
            ". Taking `{param}: own {shown}` would move it instead of copying, but this is \
             a `pub fn` of a library, and `own` changes its signature for every caller \
             outside the package"
        )
    }

    /// The root of a field / tuple projection chain.
    fn projection_root(value: &Expr) -> &Expr {
        let mut root = value;
        while let ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } =
            &root.kind
        {
            root = object;
        }
        root
    }

    /// B-2026-09-27-69 — [`Self::projection_rooted_in_borrow`] widened to a
    /// bare `for` element, which is itself a view of the borrowed collection,
    /// so the element read WHOLE or projected copies too. Only the copy lint
    /// asks this: the partial-move rules keep treating the element as owned,
    /// which is what their fixtures measured.
    fn copy_source_rooted_in_borrow(&self, value: &Expr) -> bool {
        self.rooted_in_borrow(value, true)
            || self.core_map_get_view(Self::projection_root(value), true)
    }

    /// v2 core §3.7: whether a method receiver is a borrowed place, so a
    /// method taking `self` by value would move out of a borrow.
    pub(super) fn core_receiver_is_borrowed(&self, object: &Expr) -> bool {
        match &object.kind {
            ExprKind::Identifier(n) => {
                self.local_scope.is_view(n.as_str())
                    || matches!(
                        self.local_scope.lookup(n.as_str()),
                        Some(Type::Ref(_) | Type::MutRef(_))
                    )
            }
            ExprKind::SelfValue => self.current_fn_ref_params.contains("self"),
            _ => self.copy_source_rooted_in_borrow(object),
        }
    }

    /// Record `tail` when it names a view binding, for a judgment made
    /// after the binding's scope ends ([`Self::warn_lent_branch_tails`]).
    pub(super) fn note_view_tail(&mut self, tail: &Expr) {
        if let ExprKind::Identifier(n) = &tail.kind {
            if self.local_scope.is_view(n.as_str()) {
                self.view_tail_spans.insert(SpanKey::from_span(&tail.span));
            }
        }
    }

    fn rooted_in_borrow(&self, value: &Expr, views: bool) -> bool {
        if let ExprKind::Identifier(n) = &value.kind {
            return views
                && (self.local_scope.is_view(n.as_str())
                    || self
                        .view_tail_spans
                        .contains(&SpanKey::from_span(&value.span)));
        }
        if !matches!(
            value.kind,
            ExprKind::FieldAccess { .. } | ExprKind::TupleIndex { .. }
        ) {
            return false;
        }
        // Walk to the chain's root. Only projection hops: an `Index` hop is
        // the sibling rule's business, and anything else (a call, a literal)
        // produces a fresh value that nobody else owns — no copy, nothing to
        // report.
        let strict = self.cli_lint_overrides.strict_core;
        let mut cur = value;
        loop {
            match &cur.kind {
                ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
                    // v2 core §4.6: a place reached through a `shared`
                    // handle is borrowed, wherever the handle came from.
                    if strict && views && self.expr_is_shared_handle(object) {
                        return true;
                    }
                    cur = object;
                }
                // A named root must be a borrow BOTH in the signature and at
                // this point in the body. The signature set alone is wrong
                // under shadowing — an inner `let s = S { .. };` inside
                // `fn f(s: ref S)` rebinds the name to an owned value, whose
                // projection is a MOVE and must not be reported (measured: the
                // first draft warned there). The scope lookup alone would be
                // enough for a parameter, but not for `self`, which is bound
                // under its bare type rather than a `Ref`, so both tests stay.
                ExprKind::Identifier(n) => {
                    let is_ref = matches!(
                        self.local_scope.lookup(n.as_str()),
                        Some(Type::Ref(_) | Type::MutRef(_))
                    );
                    break (self.current_fn_ref_params.contains(n.as_str()) && is_ref)
                        || (views && self.local_scope.is_view(n.as_str()))
                        // v2 core: any `ref`-typed local (a `ref` pattern
                        // binding included) is a borrow.
                        || (strict && views && is_ref);
                }
                ExprKind::SelfValue => break self.current_fn_ref_params.contains("self"),
                _ => return false,
            }
        }
    }

    /// B-2026-09-27-69 — is a `for` loop's iterable a collection PLACE the
    /// loop borrows (`for g in v`, `for g in self.xs`, over a `Vec`, `Set`,
    /// `SortedSet`, fixed array or slice, owned or behind a `ref`), rather
    /// than an iterator value or a temporary whose elements it owns?
    pub(super) fn for_iterable_is_borrowed_collection(iterable: &Expr, iter_ty: &Type) -> bool {
        let mut root = iterable;
        while let ExprKind::FieldAccess { object, .. } = &root.kind {
            root = object;
        }
        if !matches!(root.kind, ExprKind::Identifier(_) | ExprKind::SelfValue) {
            return false;
        }
        let mut t = iter_ty;
        while let Type::Ref(inner) | Type::MutRef(inner) = t {
            t = inner;
        }
        match t {
            Type::Array { .. } | Type::Slice { .. } => true,
            Type::Named { name, .. } => matches!(name.as_str(), "Vec" | "Set" | "SortedSet"),
            _ => false,
        }
    }

    /// v2 core §4.6: is a `for` loop's iterable a standard collection, which
    /// `for` borrows whatever expression produced it?
    /// v2 core §4.6: an iterator that hands out references into a collection
    /// (`c.iter()`, `m.keys()`, and the adapters that pass its items on
    /// unchanged, such as `enumerate` or `rev`), so a `for` over it binds refs.
    pub(super) fn core_iter_yields_refs(iterable: &Expr) -> bool {
        let mut e = iterable;
        while let ExprKind::MethodCall {
            object,
            method,
            args,
            ..
        } = &e.kind
        {
            match method.as_str() {
                "iter" | "iter_mut" | "keys" | "values" | "values_mut" => return true,
                "enumerate" | "rev" | "skip" | "take" | "step_by" | "filter" | "peekable"
                | "skip_while" | "take_while" | "chain" => e = object,
                // Both halves of a zip are lent when both iterators lend
                // their items (B-2026-10-15-1).
                "zip" => {
                    return Self::core_iter_yields_refs(object)
                        && args
                            .first()
                            .is_some_and(|a| Self::core_iter_yields_refs(&a.value));
                }
                _ => return false,
            }
        }
        false
    }

    /// v2 core §5.10: which parts of an iterator chain's items are lent by
    /// the collection it walks (`.iter()` and its pass-through adaptors), so
    /// that collecting them as owned values would move them out of it.
    pub(super) fn core_lent_items(e: &Expr) -> CoreLent {
        let ExprKind::MethodCall {
            object,
            method,
            args,
            ..
        } = &e.kind
        else {
            return CoreLent::No;
        };
        match method.as_str() {
            "iter" | "iter_mut" | "keys" | "values" | "values_mut" if args.is_empty() => {
                CoreLent::Yes(e.span)
            }
            "rev" | "skip" | "take" | "step_by" | "filter" | "peekable" | "skip_while"
            | "take_while" | "cycle" | "inspect" => Self::core_lent_items(object),
            "chain" => match (
                Self::core_lent_items(object),
                args.first().map(|a| Self::core_lent_items(&a.value)),
            ) {
                (CoreLent::Yes(at), _) | (_, Some(CoreLent::Yes(at))) => CoreLent::Yes(at),
                (l, _) => l,
            },
            "enumerate" => CoreLent::Tuple(vec![CoreLent::No, Self::core_lent_items(object)]),
            "zip" => CoreLent::Tuple(vec![
                Self::core_lent_items(object),
                args.first()
                    .map_or(CoreLent::No, |a| Self::core_lent_items(&a.value)),
            ]),
            _ => CoreLent::No,
        }
    }

    /// The first source whose lent part of items typed `ty` is not a value
    /// to copy, with that part's type.
    pub(super) fn core_lent_part_moves(&self, ty: &Type, lent: &CoreLent) -> Option<(Span, Type)> {
        match (lent, ty) {
            (CoreLent::No, _) => None,
            (CoreLent::Tuple(ls), Type::Tuple(ts)) if ls.len() == ts.len() => ls
                .iter()
                .zip(ts.iter())
                .find_map(|(l, t)| self.core_lent_part_moves(t, l)),
            (CoreLent::Tuple(_), _) => None,
            (CoreLent::Yes(_), Type::Ref(_) | Type::MutRef(_) | Type::TypeVar(_) | Type::Error) => {
                None
            }
            (CoreLent::Yes(at), t) => (!self.reads_as_value(t)
                && !self.copy_is_only_an_rc_retain(t))
            .then(|| (*at, t.clone())),
        }
    }

    pub(super) fn for_iterable_is_core_collection(iter_ty: &Type) -> bool {
        let mut t = iter_ty;
        while let Type::Ref(inner) | Type::MutRef(inner) = t {
            t = inner;
        }
        match t {
            Type::Array { .. } | Type::Slice { .. } => true,
            Type::Named { name, .. } => matches!(
                name.as_str(),
                "Vec" | "Set" | "SortedSet" | "Map" | "SortedMap"
            ),
            _ => false,
        }
    }

    /// §4.6: does this `for` iterate a local collection the function owns, or
    /// a temporary one, so that `.into_iter()` appended to it moves the
    /// elements out? A
    /// borrowed binding (a `ref` local, a view, a `ref` parameter) would be a
    /// move out of a borrow instead.
    pub(super) fn for_iterable_is_owned_local_collection(
        &self,
        iterable: &Expr,
        iter_ty: &Type,
    ) -> bool {
        let collection = matches!(iter_ty, Type::Named { name, .. }
            if matches!(name.as_str(), "Vec" | "Set" | "SortedSet" | "Map" | "SortedMap"));
        match &iterable.kind {
            ExprKind::Identifier(n) => {
                collection
                    && !self.local_scope.is_view(n)
                    && !self.current_fn_ref_params.contains(n.as_str())
                    && matches!(self.local_scope.lookup(n), Some(Type::Named { .. }))
            }
            // A call returns a temporary nobody else can reuse, and so does
            // a list literal (`for made in [a, b]`, B-2026-12-03-72).
            ExprKind::Call { .. } | ExprKind::MethodCall { .. } | ExprKind::ArrayLiteral(_) => {
                collection
            }
            // A field of an owned local (`for c in node.children` with `node`
            // consumed by an outer `into_iter()` walk) can be moved out the
            // same way (B-2026-10-12-19); a field reached through a borrow
            // or a `shared` handle cannot.
            ExprKind::FieldAccess { .. } | ExprKind::TupleIndex { .. } => {
                let mut root = iterable;
                while let ExprKind::FieldAccess { object, .. }
                | ExprKind::TupleIndex { object, .. } = &root.kind
                {
                    if self.expr_is_shared_handle(object) {
                        return false;
                    }
                    root = object;
                }
                collection
                    && matches!(&root.kind, ExprKind::Identifier(n)
                    if !self.local_scope.is_view(n)
                        && !self.current_fn_ref_params.contains(n.as_str())
                        && matches!(
                            self.local_scope.lookup(n),
                            Some(Type::Named { name, .. }) if !self.name_is_shared_decl(name)
                        ))
            }
            _ => false,
        }
    }

    /// The pattern-scrutinee entry to [`Self::warn_borrow_projection_copy`]
    /// (`match`, `if let`, `while let`, `let … else`). A bare `for` element
    /// destructured here stays with the partial-move rules, which treat it as
    /// owned and reject a payload moved out of a `Drop` enum; calling the
    /// same site a copy as well would contradict that error
    /// (B-2026-09-27-69).
    pub(super) fn warn_scrutinee_projection_copy(&mut self, scrutinee: &Expr, ty: &Type) {
        if matches!(scrutinee.kind, ExprKind::Identifier(_)) {
            return;
        }
        // v2 core §4.6: matching a borrowed place moves nothing; its bindings
        // are `ref`s into it. So under the strict commands the scrutinee is
        // not a move out of a borrow and is not reported. Legacy copies the
        // scrutinee and keeps the warning.
        if self.cli_lint_overrides.strict_core {
            return;
        }
        self.warn_borrow_projection_copy(scrutinee, ty);
    }

    /// v2 core §3.7: an `if`, `match` or block lent to a `ref T` parameter
    /// is a temporary built by value, so a tail that is a projection of a
    /// borrowed place (`f(if c { b.x } else { b.y })`) moves out of the
    /// borrow exactly as the same `if` in a `let` does. A place argument is
    /// borrowed and never reaches here (B-2026-10-15-71).
    pub(super) fn warn_lent_branch_tails(&mut self, arg: &Expr, param: &Type) {
        let Type::Ref(inner) = param else {
            return;
        };
        fn tails<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
            match &e.kind {
                ExprKind::Block(b) => {
                    if let Some(t) = b.final_expr.as_deref() {
                        tails(t, out);
                    }
                }
                ExprKind::If {
                    then_block,
                    else_branch,
                    ..
                }
                | ExprKind::IfLet {
                    then_block,
                    else_branch,
                    ..
                } => {
                    if let Some(t) = then_block.final_expr.as_deref() {
                        tails(t, out);
                    }
                    if let Some(t) = else_branch.as_deref() {
                        tails(t, out);
                    }
                }
                ExprKind::Match { arms, .. } => {
                    for a in arms {
                        tails(&a.body, out);
                    }
                }
                _ => out.push(e),
            }
        }
        if !matches!(
            arg.kind,
            ExprKind::Block(_)
                | ExprKind::If { .. }
                | ExprKind::IfLet { .. }
                | ExprKind::Match { .. }
        ) {
            return;
        }
        let mut out = Vec::new();
        tails(arg, &mut out);
        let inner = inner.as_ref().clone();
        for t in out {
            self.warn_borrow_projection_copy_at(t, &inner, false);
        }
    }

    /// B-2026-11-19-42: an `if`, `match` or block lent to a `Slice[u8]`
    /// parameter whose tails are text, one of them a temporary
    /// (`sha256(if c { a.clone() } else { b })`). The temporary drops at its
    /// tail (core-semantics §7.4), so `.bytes()` there would outlive it;
    /// every tail's fix copies instead, which keeps the branches one type.
    pub(super) fn note_bytes_copy_tails(&mut self, arg: &Expr, param: &Type) {
        if !matches!(
            param,
            Type::Slice { element, mutable: false }
                if matches!(element.as_ref(), Type::UInt(UIntSize::U8))
        ) || !matches!(
            arg.kind,
            ExprKind::Block(_)
                | ExprKind::If { .. }
                | ExprKind::IfLet { .. }
                | ExprKind::Match { .. }
        ) {
            return;
        }
        fn tails<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
            match &e.kind {
                ExprKind::Block(b) => {
                    if let Some(t) = b.final_expr.as_deref() {
                        tails(t, out);
                    }
                }
                ExprKind::If {
                    then_block,
                    else_branch,
                    ..
                }
                | ExprKind::IfLet {
                    then_block,
                    else_branch,
                    ..
                } => {
                    if let Some(t) = then_block.final_expr.as_deref() {
                        tails(t, out);
                    }
                    if let Some(t) = else_branch.as_deref() {
                        tails(t, out);
                    }
                }
                ExprKind::Match { arms, .. } => {
                    for a in arms {
                        tails(&a.body, out);
                    }
                }
                _ => out.push(e),
            }
        }
        // A place, `self` or a literal outlives the branch; anything else
        // is taken to be a temporary (a copy is correct either way).
        fn lasting(e: &Expr) -> bool {
            match &e.kind {
                ExprKind::Identifier(_) | ExprKind::SelfValue | ExprKind::StringLit(_) => true,
                ExprKind::FieldAccess { object, .. } => lasting(object),
                _ => false,
            }
        }
        let mut out = Vec::new();
        tails(arg, &mut out);
        if out.iter().all(|t| lasting(t)) {
            return;
        }
        for t in out {
            self.bytes_copy_tails.insert(SpanKey::from_span(&t.span));
        }
    }

    /// v2 core §4.6 (B-2026-10-28-25): note a result of a `match`, `if` or
    /// block that is a reference (a view, which covers a `ref` pattern
    /// binding, a bare parameter and a local copied from either, or a
    /// borrowed `self`), while the binding it names is in scope.
    pub(super) fn note_ref_result(&mut self, e: &Expr) {
        // The MIR pipeline's check too: the builder binds the `let` a
        // reference by it.
        if !(self.cli_lint_overrides.strict_core || self.library_methods_from_source) {
            return;
        }
        let is_ref = match &e.kind {
            ExprKind::Identifier(n) => self.local_scope.is_view(n),
            ExprKind::SelfValue => self.current_fn_ref_params.contains("self"),
            _ => false,
        };
        if is_ref {
            self.core_ref_results.insert(e.id);
        }
    }

    /// v2 core §4.6: whether a `match`, `if` or block is a reference: every
    /// result of it that does not diverge is one ([`Self::note_ref_result`]),
    /// and at least one does not diverge. `Some(true)` is a reference,
    /// `Some(false)` an owned value, `None` an expression that always
    /// diverges.
    pub(super) fn core_ref_valued(&self, e: &Expr) -> Option<bool> {
        fn join(a: Option<bool>, b: Option<bool>) -> Option<bool> {
            match (a, b) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (None, x) | (x, None) => x,
                _ => Some(true),
            }
        }
        match &e.kind {
            ExprKind::Block(b) => self.core_block_ref_valued(b),
            ExprKind::If {
                then_block,
                else_branch,
                ..
            }
            | ExprKind::IfLet {
                then_block,
                else_branch,
                ..
            } => join(
                self.core_block_ref_valued(then_block),
                else_branch
                    .as_deref()
                    .map_or(Some(false), |x| self.core_ref_valued(x)),
            ),
            ExprKind::Match { arms, .. } => arms
                .iter()
                .map(|a| self.core_ref_valued(&a.body))
                .fold(None, join),
            _ if self.core_ref_results.contains(&e.id) => Some(true),
            _ if self.core_expr_diverges(e) => None,
            _ => Some(false),
        }
    }

    fn core_block_ref_valued(&self, b: &Block) -> Option<bool> {
        match b.final_expr.as_deref() {
            Some(t) => self.core_ref_valued(t),
            None if b
                .stmts
                .iter()
                .any(|s| matches!(&s.kind, StmtKind::Expr(e) if self.core_expr_diverges(e))) =>
            {
                None
            }
            None => Some(false),
        }
    }

    fn core_expr_diverges(&self, e: &Expr) -> bool {
        matches!(
            e.kind,
            ExprKind::Return(_) | ExprKind::Break { .. } | ExprKind::Continue { .. }
        ) || self.node_types.get(&e.id).is_some_and(|(t, _)| {
            matches!(
                resolve_type_var_top(t, &self.env.substitutions),
                Type::Never
            )
        })
    }

    /// The results of `e` that [`Self::note_ref_result`] noted, whose
    /// moves out of a borrow are not moves once `e` is a reference.
    pub(super) fn core_ref_result_spans(&self, e: &Expr, out: &mut Vec<Span>) {
        match &e.kind {
            ExprKind::Block(b) => {
                if let Some(t) = b.final_expr.as_deref() {
                    self.core_ref_result_spans(t, out);
                }
            }
            ExprKind::If {
                then_block,
                else_branch,
                ..
            }
            | ExprKind::IfLet {
                then_block,
                else_branch,
                ..
            } => {
                if let Some(t) = then_block.final_expr.as_deref() {
                    self.core_ref_result_spans(t, out);
                }
                if let Some(t) = else_branch.as_deref() {
                    self.core_ref_result_spans(t, out);
                }
            }
            ExprKind::Match { arms, .. } => {
                for a in arms {
                    self.core_ref_result_spans(&a.body, out);
                }
            }
            _ if self.core_ref_results.contains(&e.id) => out.push(e.span),
            _ => {}
        }
    }

    pub(super) fn warn_borrow_projection_copy(&mut self, value: &Expr, ty: &Type) {
        self.warn_borrow_projection_copy_at(value, ty, true);
    }

    /// [`Self::warn_borrow_projection_copy`] with the `for_element_drop_copy`
    /// half switchable: a by-value CALL argument passes `false`, because a
    /// callee that discards its parameter receives the element without a copy
    /// (design.md § `borrow_projection_copy`, B-2026-09-14-10), and the
    /// typechecker cannot tell a discarding callee from a keeping one.
    pub(super) fn warn_borrow_projection_copy_at(&mut self, value: &Expr, ty: &Type, deny: bool) {
        if !self.copy_source_rooted_in_borrow(value) {
            return;
        }
        if matches!(ty, Type::Error | Type::Never) || self.is_copy_type_during_check(ty) {
            return;
        }
        // B-2026-09-24-18 — a field DECLARED `ref T` holds a view, and reading
        // it hands out that same view: nothing is duplicated and no `Drop`
        // body runs, so this lint's claim ("an independent value rather than
        // a view") is false at the site. Measured on `let x = p.source` with
        // `source: ref String` read through `p: ref Src`: every backend
        // aliases the referent. `mut ref` fields are left to the lint until a
        // cell measures them.
        if matches!(ty, Type::Ref(_)) {
            return;
        }
        // The same exemptions the sibling rule carries, for the same reasons.
        // A `shared` handle read RETAINS rather than copies, so no second
        // value exists and no user `Drop` body runs on the read. A function
        // value is a fat pointer whose copy duplicates nothing.
        //
        // The shared test looks THROUGH `Option` / `Result` / tuples, which
        // the sibling rule has no need to do: an indexed element is the shared
        // handle itself (`Vec[shared T]`), whereas a FIELD routinely wraps one
        // — `mut next: Option[Node]` for a `shared struct Node` is the
        // canonical linked-list link, and `let cur = self.head;` there copies
        // a handle, not a node. Without this the lint's own claim would be
        // false at three sites in `examples/tangle`.
        //
        // Not under the strict commands (B-2026-10-14-62): design.md § Function
        // values makes a function value move-only, so `let h = r.h` through a
        // borrow is a move out of it; a stored `Fn` is called in place,
        // `(r.h)(x)`.
        if self.copy_is_only_an_rc_retain(ty)
            || (matches!(ty, Type::Function { .. }) && !self.cli_lint_overrides.strict_core)
        {
            return;
        }
        // `ty` is the slot's type, which a coercion can make other than the
        // value's: `Some(m)` into an `Option[dyn Trait]`, with `m` a `shared`
        // handle bound out of a borrowed `Option`, makes the `dyn` from a
        // retain of the handle all the same (kata 1265, B-2026-11-20-83).
        // So a binding whose own type is a counted handle is exempt
        // whatever the slot.
        if let ExprKind::Identifier(n) = &value.kind {
            if self
                .local_scope
                .lookup(n.as_str())
                .is_some_and(|own| self.copy_is_only_an_rc_retain(own))
            {
                return;
            }
        }
        // An unsubstituted type parameter is not known to copy: a `T: Copy`
        // instantiation of the same body does not, and this lint's whole
        // value is that its claim is true at the site it points at. Declining
        // costs a warning on the non-`Copy` instantiations; firing would put
        // a false one on the `Copy` ones.
        if let Type::TypeParam(param) = ty {
            // v2 core §3.7: whether this moves depends on the type argument,
            // so the strict commands check it at each instantiation instead.
            if self.cli_lint_overrides.strict_core {
                if let Some(key) = self.current_fn_core_key.clone() {
                    self.core_generic_moves
                        .entry(key)
                        .or_default()
                        .push((param.clone(), value.span));
                }
            }
            return;
        }
        if deny && self.deny_for_element_drop_copy(value, ty) {
            return;
        }
        let has_clone = self.type_supports_clone(ty);
        // A projection out of a binding bound out of a bare parameter (`node`
        // of `while let Some(node) = cur` over `let mut cur = Some(head)`):
        // the parameter's `own` moves it, where a copy would duplicate the
        // rest of the list per step (B-2026-11-20-85).
        // On a `pub fn` of a library, `own` would change a signature other
        // packages call, so the copy's own fix stands and `own` is a note.
        let d5_owner = if self.cli_lint_overrides.strict_core {
            self.d5_part_owner(value)
        } else {
            None
        };
        let (d5_owner, d5_note) = if d5_owner.is_some() && self.d5_own_breaks_api() {
            (None, d5_owner)
        } else {
            (d5_owner, None)
        };
        // B-2026-09-27-69 — a bare `for` element is not a field; name what it is.
        let lead = if matches!(value.kind, ExprKind::Identifier(_)) {
            "moving a non-`Copy` element out of a `for` loop over a borrowed collection makes \
             an implicit copy (a bare `for` borrows the collection and leaves it whole)"
        } else {
            "reading a non-`Copy` field out of a borrowed value makes an implicit copy"
        };
        let mut message = format!(
            "{lead}: this binding is an independent value rather than a view, so a \
             heap-bearing field is duplicated on every read and any user `Drop` body runs a \
             second time"
        );
        // No `.into_iter()` steer for the element: consuming iteration does
        // not move the elements today (B-2026-09-27-76), so it would not
        // remove the second body it promises to.
        if matches!(value.kind, ExprKind::Identifier(_)) && !has_clone {
            message += ". There is no `.clone()` on this type, so the copy cannot be \
                 avoided today — read the element in place if the second `Drop` matters";
        } else if has_clone {
            message += ". Write `.clone()` to say so at the use site";
        } else {
            message += ". There is no `.clone()` on this type and no borrow spelling for a \
                 projection yet (`ref <place>` is not implemented), so the copy cannot be \
                 avoided today — restructure to read the field in place if the second \
                 `Drop` matters";
        }
        // v2 core §3.7 (C3): under the strict commands the site is a move out
        // of a borrowed place, which is an error. Say that, rather than
        // describe a copy the core never makes.
        if self.cli_lint_overrides.strict_core {
            if let Some(owner) = self.core_shared_box_owner(value) {
                self.emit_shared_field_move(value, ty, &owner);
                return;
            }
            message = if let ExprKind::Identifier(n) = &value.kind {
                // §4.6: a bare `for` element and a `ref` (or borrowed-place)
                // pattern binding are both `ref`s; only
                // `for x in c.into_iter()` moves the elements out.
                format!(
                    "cannot move '{n}': it borrows its value (a bare `for` element, a \
                     `ref` binding, or a binding into a borrowed place). For a `for` \
                     element, iterate with `.into_iter()` to move the elements out of \
                     the collection"
                )
            } else if self.core_map_get_view(Self::projection_root(value), true) {
                "cannot move a non-`Copy` value out of a map: `get` returns a reference to \
                 the stored value"
                    .to_string()
            } else {
                self.core_borrowed_place_lead(value)
            };
            let derive_clone =
                !has_clone && self.copy_derive_fix(ty).is_some_and(|f| f.adds_clone());
            if let Some((root, param, _, shown)) = &d5_owner {
                message += &format!(
                    ". `{root}` is bound out of parameter `{param}`, and a bare parameter \
                     borrows (core-semantics.md §4.1), so nothing can be moved out of it. \
                     Take `{param}` by value with `{param}: own {shown}`, which moves each \
                     part where a copy would duplicate it"
                );
            } else {
                if let Some((root, param, _, _)) = &d5_note {
                    message += &format!(
                        ". `{root}` is bound out of parameter `{param}`, and a bare parameter \
                         borrows (core-semantics.md §4.1), so nothing can be moved out of it"
                    );
                }
                message += if has_clone {
                    ". Write `.clone()` to take a copy, or keep using it in place"
                } else if self.core_let_ref_fix {
                    ". This type has no `.clone()`: borrow it instead (`ref <place>`), use it \
                 in place, or take it with `mem.replace` / `mem.swap` / `Option.take()`"
                } else if derive_clone {
                    ". This type has no `.clone()` yet: derive `Clone` on it and write \
                 `.clone()` to take a copy, or keep using it in place"
                } else {
                    ". This type has no `.clone()`: use it in place, or take it with \
                 `mem.replace` / `mem.swap` / `Option.take()`"
                };
                if let Some((_, param, _, shown)) = &d5_note {
                    message += &Self::d5_own_api_note(param, shown);
                }
            }
        }
        // `let mut next = team; next.push(p); out[k] = next;`: the copy is
        // taken where `next` is bound, so the writes the `mut` is for act on
        // it; a `.clone()` at the move would leave them writing through the
        // view, an error nothing fixes (B-2026-11-11-84).
        let let_mut_init = match &value.kind {
            ExprKind::Identifier(n) if self.cli_lint_overrides.strict_core => self
                .core_let_mut_views
                .get(n.as_str())
                .filter(|(_, depth)| self.local_scope.depth_of(n) == Some(*depth))
                .map(|(end, _)| *end),
            _ => None,
        };
        let fix_it = if let Some((_, _, at, _)) = &d5_owner {
            Some(crate::typechecker::FixIt {
                span: *at,
                replacement: "own ".to_string(),
            })
        } else if has_clone {
            Some(crate::typechecker::FixIt {
                span: let_mut_init.unwrap_or(Span {
                    offset: value.span.offset + value.span.length,
                    length: 0,
                    line: value.span.line,
                    column: value.span.column,
                }),
                replacement: ".clone()".to_string(),
            })
        } else if let Some(at) = self.core_for_into_iter_fix(value) {
            // `for x in c` → `for x in c.into_iter()` (§4.6).
            Some(crate::typechecker::FixIt {
                span: at,
                replacement: ".into_iter()".to_string(),
            })
        } else if self.core_let_ref_fix {
            // `let x = s.f` → `let x = ref s.f` (§5.1).
            Some(crate::typechecker::FixIt {
                span: Span {
                    length: 0,
                    ..value.span
                },
                replacement: "ref ".to_string(),
            })
        } else if self.cli_lint_overrides.strict_core {
            // A local type that could be `Copy` is fixed by saying so.
            self.copy_derive_fix(ty)
        } else {
            None
        };
        if has_clone {
            if let Some(at) = self.core_for_into_iter_fix(value) {
                self.core_clone_or_into_iter.push((value.span, at));
            } else if let (Some(n), None) = (&self.core_let_ref_name, let_mut_init) {
                self.core_clone_or_let_ref.push((value.span, n.clone()));
            }
        }
        self.type_lint_warning_with_fix(
            message,
            value.span,
            TypeErrorKind::TypeMismatch,
            "borrow_projection_copy",
            fix_it,
        );
    }

    /// Where `.into_iter()` would turn the `for` element this value is rooted
    /// at into an owned one, under the strict commands.
    pub(super) fn core_for_into_iter_fix(&self, value: &Expr) -> Option<Span> {
        if !self.cli_lint_overrides.strict_core {
            return None;
        }
        let ExprKind::Identifier(n) = &Self::projection_root(value).kind else {
            return None;
        };
        let (at, depth) = *self.core_for_into_iter.get(n.as_str())?;
        (self.local_scope.depth_of(n) == Some(depth)
            && (self.local_scope.is_view(n) || self.core_for_into_iter_aliases.contains(n)))
        .then_some(at)
    }

    /// Kata 2121: `let p = self.positions;` over a borrowed `self`, with `p`
    /// only read afterwards, is fixed by borrowing the field (`let p = ref
    /// self.positions;`, §5.1) rather than by copying it with `.clone()`:
    /// both are the spec's fixes, and the copy duplicates the heap for
    /// nothing when no use needs a value of its own.
    fn offer_let_ref_fixes(&mut self, f: &Function) {
        let sites = std::mem::take(&mut self.core_clone_or_let_ref);
        for (span, name) in sites {
            if !only_read_after(&f.body, &name, span.offset + span.length) {
                continue;
            }
            for e in self.errors.iter_mut().chain(self.warnings.iter_mut()) {
                if e.span != span
                    || e.lint_name.as_deref() != Some("borrow_projection_copy")
                    || !e
                        .fix_it
                        .as_ref()
                        .is_some_and(|x| x.replacement == ".clone()")
                {
                    continue;
                }
                e.message = e.message.replace(
                    ". Write `.clone()` to take a copy, or keep using it in place",
                    &format!(
                        ". `{name}` is only read after this, so the fix borrows the place \
                         (`ref <place>`) rather than copying it with `.clone()`"
                    ),
                );
                e.fix_it = Some(crate::typechecker::FixIt {
                    span: Span { length: 0, ..span },
                    replacement: "ref ".to_string(),
                });
            }
        }
    }

    /// B-2026-11-14-23: the tuple twin of the Kata 2121 `let` above. Each
    /// slot of `let (a, b) = <init>` whose every result (the tuple literal,
    /// or each `if` / `match` / block tail's tuple literal) is a projection
    /// of a borrowed place is queued with its binding's name, so a `.clone()`
    /// fix on it becomes `ref` when the binding is only read. A slot that
    /// any result fills some other way keeps the clone: a `ref` in one branch
    /// and a value in another would not agree.
    pub(super) fn note_tuple_let_ref_slots(&mut self, pattern: &Pattern, value: &Expr) {
        let PatternKind::Tuple(names) = &pattern.kind else {
            return;
        };
        fn tails<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) -> bool {
            match &e.kind {
                ExprKind::Tuple(_) => {
                    out.push(e);
                    true
                }
                ExprKind::Block(b) => b.final_expr.as_deref().is_some_and(|t| tails(t, out)),
                ExprKind::If {
                    then_block,
                    else_branch,
                    ..
                } => {
                    then_block
                        .final_expr
                        .as_deref()
                        .is_some_and(|t| tails(t, out))
                        && else_branch.as_deref().is_some_and(|t| tails(t, out))
                }
                ExprKind::Match { arms, .. } => arms.iter().all(|a| tails(&a.body, out)),
                _ => false,
            }
        }
        let mut results = Vec::new();
        if !tails(value, &mut results) {
            return;
        }
        for (i, slot) in names.iter().enumerate() {
            let PatternKind::Binding(name) = &slot.kind else {
                continue;
            };
            let places: Option<Vec<&Expr>> = results
                .iter()
                .map(|r| match &r.kind {
                    ExprKind::Tuple(es) if es.len() == names.len() => Some(&es[i]),
                    _ => None,
                })
                .collect();
            let Some(places) = places else {
                return;
            };
            if places.iter().all(|p| {
                !matches!(p.kind, ExprKind::Identifier(_))
                    && super::expr_ops::is_named_place_projection(p)
                    && self.copy_source_rooted_in_borrow(p)
            }) {
                for p in places {
                    self.core_clone_or_let_ref.push((p.span, name.clone()));
                }
            }
        }
    }

    /// B-2026-11-07-30: a move out of a bare `for` element over an owned
    /// collection gets `.into_iter()` on the loop rather than a `.clone()`
    /// of the element when nothing uses the collection after the loop and no
    /// loop or closure around it would reach the loop again with the
    /// collection already consumed.
    fn offer_for_into_iter_fixes(&mut self, f: &Function) {
        let sites = std::mem::take(&mut self.core_clone_or_into_iter);
        let loops = std::mem::take(&mut self.core_into_iter_loops);
        for (span, at) in sites {
            let Some((root, lp)) = loops.get(&at.offset) else {
                continue;
            };
            if let Some((root, field)) = root {
                if !consumable_after(&f.body, root, field.as_deref(), lp) {
                    continue;
                }
            }
            for e in self.errors.iter_mut().chain(self.warnings.iter_mut()) {
                if e.span != span
                    || e.lint_name.as_deref() != Some("borrow_projection_copy")
                    || !e
                        .fix_it
                        .as_ref()
                        .is_some_and(|x| x.replacement == ".clone()")
                {
                    continue;
                }
                e.message = e.message.replace(
                    ". Write `.clone()` to take a copy, or keep using it in place",
                    ". The collection is not used after the loop, so the fix iterates it \
                     with `.into_iter()`",
                );
                e.fix_it = Some(crate::typechecker::FixIt {
                    span: at,
                    replacement: ".into_iter()".to_string(),
                });
            }
        }
    }

    /// A mismatch at a use of a local collection whose elements came out of
    /// a bare `for` over a bare parameter (`for (k, v) in pairs {
    /// map.insert(k, v) }` then `Value.Dict(map)`): the collection holds
    /// borrows, so the type found differs from the one wanted only by
    /// `ref`s. Rust's by-value parameter is `own` here, iterated with
    /// `.into_iter()` (B-2026-11-23-63).
    fn offer_d5_fill_owns(&mut self, f: &Function, from: usize) {
        let fills = std::mem::take(&mut self.d5_ref_fills);
        if fills.is_empty() || !self.cli_lint_overrides.strict_core {
            return;
        }
        let mut lets: Vec<ListLet> = Vec::new();
        let mut idents: Vec<(Span, String)> = Vec::new();
        list_lets(&f.body, &mut lets, &mut idents);
        let api_break = self.d5_own_breaks_api();
        let mut diffs = Vec::new();
        for e in self.errors.iter_mut().skip(from) {
            if e.kind != TypeErrorKind::TypeMismatch || e.fix_it.is_some() {
                continue;
            }
            let (Some(want), Some(got)) = (&e.expected, &e.got) else {
                continue;
            };
            let want = want.strip_prefix("ref ").unwrap_or(want);
            if !got.contains("ref ") || got.replace("ref ", "") != want {
                continue;
            }
            let Some((_, name)) = idents.iter().find(|(sp, _)| *sp == e.span) else {
                continue;
            };
            let Some((_, elem, param, own_at, iter_at)) = fills.iter().find(|(c, ..)| c == name)
            else {
                continue;
            };
            e.message += &format!(
                ". `{name}` holds borrows: `{elem}` is an element of `{param}`, which a \
                 bare `for` borrows (core-semantics.md §4.6), and `{param}` is a bare \
                 parameter, which borrows too (§4.1)"
            );
            if api_break {
                e.message += &format!(
                    ". Put a copy in with `{elem}.clone()`; `own` on `{param}` would change \
                     this library `pub fn`'s signature for every caller outside the package"
                );
                continue;
            }
            e.message += &format!(
                ". Take `{param}` by value with `own` and iterate `{param}.into_iter()`, \
                 which moves each element in"
            );
            diffs.push((e.span, *own_at, *iter_at));
        }
        for (at, own_at, iter_at) in diffs {
            self.error_fix_diffs.insert(
                SpanKey::from_span(&at),
                vec![
                    crate::resolver::TextEdit {
                        offset: own_at.offset,
                        length: 0,
                        replacement: "own ".to_string(),
                    },
                    crate::resolver::TextEdit {
                        offset: iter_at.offset,
                        length: 0,
                        replacement: ".into_iter()".to_string(),
                    },
                ],
            );
        }
    }

    /// B-2026-11-07-31: an unannotated `let x = [k];` whose elements are
    /// `ref`s to a `Copy` value is a `Vec[ref T]`, refused where a `Vec[T]`
    /// is wanted. Annotating the `let` reads each `ref` as its value
    /// (B-2026-10-22-6), so that is the fix on the refusal at a use of `x`.
    fn offer_ref_list_annotations(&mut self, f: &Function, from: usize) {
        if !self.cli_lint_overrides.strict_core {
            return;
        }
        let mut lets: Vec<ListLet> = Vec::new();
        let mut idents: Vec<(Span, String)> = Vec::new();
        list_lets(&f.body, &mut lets, &mut idents);
        let owned_text = |span: &Span, types: &rustc_hash::FxHashMap<SpanKey, Type>| {
            types.get(&SpanKey::from_span(span)).is_some_and(|t| {
                matches!(t, Type::Str) || matches!(t, Type::Ref(i) if **i == Type::Str)
            })
        };
        for e in self.errors.iter_mut().skip(from) {
            if e.kind != TypeErrorKind::TypeMismatch || e.fix_it.is_some() {
                continue;
            }
            let (Some(want), Some(got)) = (&e.expected, &e.got) else {
                continue;
            };
            // A borrowed parameter's `ref Vec[..]` takes the list as it is.
            // `Str` is held as `StringSlice` until the message is shown.
            let want = word_swap(
                want.strip_prefix("ref ").unwrap_or(want),
                "StringSlice",
                "Str",
            );
            let Some(inner) = want.strip_prefix("Vec[") else {
                continue;
            };
            // B-2026-11-07-31: a list of borrows of `Copy` values. B-2026-11-23-64: a
            // list whose string literals defaulted to `String`, as nothing at
            // the `let` named `Str`; the annotation makes them `Str`.
            let borrows = *got == format!("Vec[ref {inner}");
            let literals =
                !borrows && want.contains("Str") && *got == word_swap(&want, "Str", "String");
            if !borrows && !literals {
                continue;
            }
            let Some((_, name)) = idents.iter().find(|(sp, _)| *sp == e.span) else {
                continue;
            };
            let Some((_, at, _, other)) = lets
                .iter()
                .filter(|(n, _, o, _)| n == name && *o < e.span.offset)
                .max_by_key(|(_, _, o, _)| *o)
            else {
                continue;
            };
            if literals && other.iter().any(|sp| owned_text(sp, &self.expr_types)) {
                continue;
            }
            if borrows {
                e.message += &format!(
                    ". `{name}` is a list of borrows of its elements: the fix annotates it \
                     `{name}: {want}`, which reads each one as its value"
                );
            } else {
                e.message += &format!(
                    ". Nothing at `{name}`'s `let` names `Str`, so its string literals are \
                     `String`s: the fix annotates it `{name}: {want}`, which makes them `Str`"
                );
            }
            e.fix_it = Some(crate::typechecker::FixIt {
                span: Span {
                    offset: at.offset + at.length,
                    length: 0,
                    ..*at
                },
                replacement: format!(": {want}"),
            });
        }
    }

    /// B-2026-12-02-6: an element of an unannotated `let words = ["a", "b"];`
    /// is a `String`, as nothing at the `let` names `Str`, so `words[i]`
    /// put where a `Str` is wanted, or gathered by `collect` into a
    /// `Vec[Str]`, is refused. The refusal's own remedies (`.as_str()` on
    /// the element, `.clone()` for the move out of the index) left
    /// `words[i].clone().as_str()`, a view of a temporary, and a `collect`
    /// still refused, with no fix. The fix is the annotation that makes the
    /// literals `Str`, offered on either refusal; every other fix at an
    /// index of `words` waits for the next check, which no longer refuses.
    fn offer_literal_list_index_annotations(&mut self, f: &Function, from: usize) {
        if !self.cli_lint_overrides.strict_core {
            return;
        }
        let mut lets: Vec<ListLet> = Vec::new();
        let mut idents: Vec<(Span, String)> = Vec::new();
        list_lets(&f.body, &mut lets, &mut idents);
        let mut indexed: Vec<(Span, String)> = Vec::new();
        indexed_idents(&f.body, &mut indexed);
        for (ident, name) in indexed {
            // The literal list `name` reached here: its `let` before the
            // index, with every element a string literal.
            let Some(binding) = lets
                .iter()
                .filter(|(n, _, o, _)| *n == name && *o < ident.offset)
                .max_by_key(|(_, _, o, _)| *o)
                .filter(|(_, _, _, other)| other.is_empty())
                .map(|(_, sp, _, _)| *sp)
            else {
                continue;
            };
            self.literal_list_sites.push((ident, binding, name));
        }
        self.annotate_literal_list_refusals(from);
    }

    /// The refusals [`Self::offer_literal_list_index_annotations`] answers,
    /// among the errors from `from` on: a `String` element in a `Str` slot,
    /// reported while its function is checked, and a `collect` of the
    /// elements into a `Vec[Str]`, whose bound is discharged after every
    /// function, so this runs again then.
    pub(crate) fn annotate_literal_list_refusals(&mut self, from: usize) {
        if self.literal_list_sites.is_empty() {
            return;
        }
        for i in from..self.errors.len() {
            let e = &self.errors[i];
            if e.kind != TypeErrorKind::TypeMismatch {
                continue;
            }
            // The refusal's own words, as `type_error_with_fix_it` keeps no
            // types: a `String` (or a `ref String`) where a `Str` is wanted.
            let str_slot = e
                .message
                .starts_with("expected 'Str', found 'String': a `String` is passed")
                || e.message
                    .starts_with("expected 'Str', found 'ref String': a `String` is passed");
            let gathered = e.message.contains("FromIterator[String]` is not satisfied")
                && (e.message.contains("implements `FromIterator[Str]`")
                    || e.message.contains("implements `FromIterator[StringSlice]`"));
            if !str_slot && !gathered {
                continue;
            }
            let (lo, hi) = (e.span.offset, e.span.offset + e.span.length.max(1));
            let Some((ident, binding, name)) = self.literal_list_sites.iter().find(|(sp, ..)| {
                if str_slot {
                    sp.offset == lo
                } else {
                    // The bound is reported at the chain's start, which
                    // may cover only its receiver: the element read on
                    // its line.
                    (lo..hi).contains(&sp.offset) || (sp.line == e.span.line && sp.offset > lo)
                }
            }) else {
                continue;
            };
            let (ident, binding, name) = (*ident, *binding, name.clone());
            // The list's type as it is now: an index read in a closure is
            // typed only once the closure's call is.
            let Some(ty) = self.expr_types.get(&SpanKey::from_span(&ident)).cloned() else {
                continue;
            };
            let ty = match self.resolved_now(&ty) {
                Type::Ref(t) => (*t).clone(),
                t => t,
            };
            let shown = word_swap(&type_display(&ty), "StringSlice", "Str");
            if !shown.contains("String") {
                continue;
            }
            let want = word_swap(&shown, "String", "Str");
            let first = !self.literal_list_annotated.contains(&binding.offset);
            let e = &mut self.errors[i];
            e.message += &format!(
                ". `{name}`'s elements are `String`s: nothing at its `let` names `Str`, so \
                 its string literals are `String`s, and the fix annotates it `{name}: {want}`, \
                 which makes them `Str`"
            );
            // Once per list: a second refusal names the cause and waits.
            e.fix_it = first.then(|| FixIt {
                span: Span {
                    offset: binding.offset + binding.length,
                    length: 0,
                    ..binding
                },
                replacement: format!(": {want}"),
            });
            if first {
                self.literal_list_annotated.push(binding.offset);
                // Every other fix at an index of the list waits for the
                // check after the annotation.
                for (sp, b, ..) in &self.literal_list_sites {
                    if b.offset == binding.offset {
                        self.fix_awaits_binding.insert(sp.offset, binding.offset);
                    }
                }
            }
        }
    }

    /// B-2026-09-27-69 follow-up, decided by the project owner: moving a bare
    /// `for` element (or a field of one) out of a loop over a borrowed
    /// collection is REJECTED when its type runs a user `Drop` body. A bare
    /// `for` borrows, so the move is an implicit copy, and the copy is
    /// observable exactly when a `Drop` body runs: once for the copy and once
    /// from the collection. A `String` or plain-struct element keeps compiling
    /// under the `borrow_projection_copy` warning, which is where the katas
    /// that move a `String` out of a loop (B-2026-08-01-24, -28) live.
    ///
    /// Only a VIEW root qualifies: a projection off a `ref` parameter keeps
    /// the warning, which the decision did not cover. Returns whether it fired,
    /// so the caller skips the warning for the same site.
    pub(super) fn deny_for_element_drop_copy(&mut self, value: &Expr, ty: &Type) -> bool {
        if !self.rooted_in_borrow(value, true) || self.rooted_in_borrow(value, false) {
            return false;
        }
        if matches!(
            ty,
            Type::Error | Type::Never | Type::Ref(_) | Type::TypeParam(_)
        ) || self.is_copy_type_during_check(ty)
            || self.copy_is_only_an_rc_retain(ty)
            || !self.type_runs_user_drop(ty, &mut Vec::new())
        {
            return false;
        }
        // One site is reached by more than one value-position check (a trait
        // method argument, a literal re-checked against its expectation).
        if self.errors.iter().any(|e| {
            e.span == value.span && e.lint_name.as_deref() == Some("for_element_drop_copy")
        }) {
            return true;
        }
        let has_clone = self.type_supports_clone(ty);
        let what = if matches!(value.kind, ExprKind::Identifier(_)) {
            "an element"
        } else {
            "a field of an element"
        };
        let mut message = format!(
            "cannot move {what} out of a `for` loop over a borrowed collection: a bare `for` \
             borrows the collection and leaves it whole, so this would copy a value whose \
             type runs a user `Drop` body, and that body would run twice (once for the copy, \
             once from the collection)"
        );
        if has_clone {
            message += ". Write `.clone()` to make the copy explicit, or use the element in \
                 place through a `ref` parameter";
        } else {
            message += ". Use the element in place (read its fields, or pass it to a `ref` \
                 parameter); this type has no `.clone()`";
        }
        let into_iter = self.core_for_into_iter_fix(value);
        if into_iter.is_some() && !has_clone {
            message += ", or iterate with `.into_iter()` to move the elements out";
        }
        // v2 core §3.7: away from a `for` element (a `ref` binding, a binding
        // into a borrowed place) the site is a move out of a borrowed place;
        // a type with no `.clone()` gets a derive, and the next pass writes
        // the `.clone()`.
        let derive = (self.cli_lint_overrides.strict_core && into_iter.is_none() && !has_clone)
            .then(|| self.copy_derive_fix(ty))
            .flatten()
            .filter(|f| f.adds_clone());
        if self.cli_lint_overrides.strict_core && into_iter.is_none() {
            message = "cannot move a non-`Copy` value out of a borrowed place: its type runs a \
                 user `Drop` body, so a copy would run that body twice"
                .to_string();
            message += if has_clone {
                ". Write `.clone()` to take a copy, or keep using it in place"
            } else if derive.is_some() {
                ". This type has no `.clone()` yet: derive `Clone` on it and write `.clone()` \
                 to take a copy, or keep using it in place"
            } else {
                ". This type has no `.clone()`: use it in place, or take it with \
                 `mem.replace` / `mem.swap` / `Option.take()`"
            };
        }
        let fix_it = if has_clone {
            Some(crate::typechecker::FixIt {
                span: Span {
                    offset: value.span.offset + value.span.length,
                    length: 0,
                    line: value.span.line,
                    column: value.span.column,
                },
                replacement: ".clone()".to_string(),
            })
        } else {
            // `for x in c` → `for x in c.into_iter()` (§4.6).
            into_iter
                .map(|at| crate::typechecker::FixIt {
                    span: at,
                    replacement: ".into_iter()".to_string(),
                })
                .or(derive)
        };
        self.type_lint_warning_with_fix(
            message,
            value.span,
            TypeErrorKind::TypeMismatch,
            "for_element_drop_copy",
            fix_it,
        );
        true
    }

    /// Is `e` a name an explicit `ref name` pattern bound, of a non-`Copy`
    /// type (core semantics §4.6)?
    pub(super) fn is_ref_pattern_ident(&self, e: &Expr) -> bool {
        let ExprKind::Identifier(n) = &e.kind else {
            return false;
        };
        self.local_scope.is_ref_pattern(n)
            && self
                .local_scope
                .lookup(n)
                .is_some_and(|t| !self.is_copy_type_during_check(t))
    }

    /// The `impl PartialOrd` an `impl Ord` for a type without one needs,
    /// written in front of it: `partial_cmp` is `Some(self.cmp(other))`, as
    /// Rust's documentation prescribes for a total order. Only for a type
    /// with no generic parameters and an impl with no attributes, where the
    /// text is exactly what compiles (B-2026-11-07-52).
    fn partial_ord_from_ord_fix(
        imp: &ImplBlock,
        trait_name: &str,
        supertrait: &str,
        type_name: &str,
    ) -> Option<FixIt> {
        if trait_name != "Ord"
            || supertrait != "PartialOrd"
            || imp.generic_params.is_some()
            || !imp.attributes.is_empty()
            || imp.span.column == 0
        {
            return None;
        }
        let ind = " ".repeat(imp.span.column - 1);
        Some(FixIt {
            span: Span {
                length: 0,
                ..imp.span
            },
            replacement: format!(
                "impl PartialOrd for {type_name} {{\n{ind}    fn partial_cmp(ref self, other: ref \
                 {type_name}) -> Option[Ordering] {{\n{ind}        Some(self.cmp(other))\n{ind}    \
                 }}\n{ind}}}\n\n{ind}"
            ),
        })
    }

    /// The type an inferred tuple literal gives the element `e` typed `t`:
    /// a binding an explicit `ref name` pattern made is held as the
    /// reference it is, `ref T`, as a binding over a `ref` scrutinee already
    /// is, so `match p { P.R { ref xs, ms } => (xs, ms) }` lends `xs`
    /// rather than moving it (B-2026-11-06-4). So is the `self` of a
    /// `ref self` or `mut ref self` method, which the checker types as the
    /// value it names: `match (self, other)` lends both, as `match (a, b)`
    /// over two borrowed parameters does (B-2026-11-07-51).
    pub(super) fn tuple_slot_holds_ref_pattern(&self, e: &Expr, t: Type) -> Type {
        if matches!(t, Type::Ref(_) | Type::MutRef(_)) {
            return t;
        }
        if matches!(e.kind, ExprKind::SelfValue)
            && self.current_self_borrowed
            && !self.is_copy_type_during_check(&t)
        {
            return if self.current_fn_mut_self {
                Type::MutRef(Box::new(t))
            } else {
                Type::Ref(Box::new(t))
            };
        }
        if self.is_ref_pattern_ident(e) {
            Type::Ref(Box::new(t))
        } else {
            t
        }
    }

    /// [`Self::warn_borrow_projection_copy`] (and with it
    /// [`Self::deny_for_element_drop_copy`]) for each element of a tuple or
    /// collection literal: `(g, 1)` and `vec![g]` copy a `for` element, or a
    /// field read through a borrow, into the new aggregate exactly as
    /// `w.push(g)` does. Runs after the literal is typed, so each element's
    /// type is already recorded.
    pub(super) fn deny_for_element_drop_copy_in_literal(&mut self, expr: &Expr) {
        self.deny_for_element_drop_copy_in_literal_into(expr, None);
    }

    /// [`Self::deny_for_element_drop_copy_in_literal`] for a literal checked
    /// against `expected`. B-2026-10-14-10: under the strict check a tuple
    /// element lent into a `ref` slot stores the view, not a copy, so it is
    /// not linted.
    pub(super) fn deny_for_element_drop_copy_in_literal_into(
        &mut self,
        expr: &Expr,
        expected: Option<&Type>,
    ) {
        if expected.is_none() && self.variant_lint_deferred.contains(&expr.id) {
            return;
        }
        let ref_slots: Vec<bool> = match (&expr.kind, expected) {
            (ExprKind::Tuple(_), Some(Type::Tuple(slots)))
                if self.cli_lint_overrides.strict_core =>
            {
                slots.iter().map(|t| matches!(t, Type::Ref(_))).collect()
            }
            // `Some(x)` / `Ok(x)` / `Err(x)` into an `Option` or `Result`
            // whose payload is a `ref` lends `x` (B-2026-11-07-39).
            (ExprKind::Call { callee, .. }, Some(Type::Named { name, args }))
                if self.cli_lint_overrides.strict_core =>
            {
                let variant = match &callee.kind {
                    ExprKind::Identifier(v) => Some(v.as_str()),
                    ExprKind::Path { segments, .. } => segments.last().map(|v| v.as_str()),
                    _ => None,
                };
                let slot = match (name.as_str(), variant) {
                    ("Option", Some("Some")) | ("Result", Some("Ok")) => args.first(),
                    ("Result", Some("Err")) => args.get(1),
                    _ => None,
                };
                // A `Str` payload lends a `String` place the same way, as a
                // `Str` parameter does (example:litesql's `Some(s)`).
                vec![slot.is_some_and(|t| {
                    let t = resolve_type_var_top(t, &self.env.substitutions);
                    matches!(t, Type::Ref(_)) || super::exprs::is_str_view(&t)
                })]
            }
            _ => Vec::new(),
        };
        let owned_args: Vec<&Expr>;
        let elems: Vec<&Expr> = match &expr.kind {
            ExprKind::Tuple(es) | ExprKind::ArrayLiteral(es) => es.iter().collect(),
            ExprKind::PrefixCollectionLiteral { items, .. } => items.iter().collect(),
            // An enum VARIANT constructor stores its argument in the new value
            // (`Some(g)`, `G.A(g)`), unlike a function, which may discard it.
            ExprKind::Call { callee, args } if self.callee_is_variant_constructor(callee) => {
                owned_args = args.iter().map(|a| &a.value).collect();
                owned_args
            }
            _ => return,
        };
        let tuple = matches!(expr.kind, ExprKind::Tuple(_));
        for (i, e) in elems.into_iter().enumerate() {
            if !matches!(
                e.kind,
                ExprKind::Identifier(_)
                    | ExprKind::FieldAccess { .. }
                    | ExprKind::TupleIndex { .. }
            ) || ref_slots.get(i).copied().unwrap_or(false)
                || (tuple && expected.is_none() && self.is_ref_pattern_ident(e))
            {
                continue;
            }
            if let Some(ty) = self.expr_types.get(&SpanKey::from_span(&e.span)).cloned() {
                // B-2026-10-04-22 — the WARNING half too, not only the `Drop`
                // error: `stack.push((x, d))` copies a bare `for` element into
                // the tuple exactly as `stack.push(x)` does, and only the bare
                // push warned. `warn_borrow_projection_copy` runs the deny
                // check first, so a `Drop` element still gets the error alone.
                // A literal is checked more than once (against its
                // expectation, then as a value), hence the span dedupe.
                let warned = self.warnings.iter().chain(self.errors.iter()).any(|w| {
                    w.span == e.span
                        && matches!(
                            w.lint_name.as_deref(),
                            Some("borrow_projection_copy" | "for_element_drop_copy")
                        )
                });
                if !warned {
                    self.warn_borrow_projection_copy(e, &ty);
                }
            }
        }
    }

    /// Is `callee` an enum variant constructor: `Some` / `Ok` / `Err`, or
    /// `E.V` / `E::V` naming a declared variant?
    pub(super) fn callee_is_variant_constructor(&self, callee: &Expr) -> bool {
        let (owner, variant) = match &callee.kind {
            ExprKind::Identifier(n) => {
                return matches!(n.as_str(), "Some" | "Ok" | "Err");
            }
            ExprKind::FieldAccess { object, field } => match &object.kind {
                ExprKind::Identifier(o) => (o.as_str(), field.as_str()),
                _ => return false,
            },
            ExprKind::Path { segments, .. } if segments.len() >= 2 => (
                segments[segments.len() - 2].as_str(),
                segments[segments.len() - 1].as_str(),
            ),
            _ => return false,
        };
        self.env
            .enums
            .get(owner)
            .is_some_and(|e| e.variants.iter().any(|(v, _)| v == variant))
    }

    /// Does a value of `ty` run a user `Drop` body when it dies: its own, or
    /// one reachable inside it BY VALUE? A `shared` type is not descended
    /// into, since copying its handle retains rather than duplicates.
    /// `seen` breaks recursive declarations.
    fn type_runs_user_drop(&self, ty: &Type, seen: &mut Vec<String>) -> bool {
        match ty {
            Type::Named { name, args } => {
                if self.name_is_shared_decl(name) {
                    return false;
                }
                if args.iter().any(|a| self.type_runs_user_drop(a, seen)) {
                    return true;
                }
                if self.env.impls.iter().any(|imp| {
                    imp.trait_name.as_deref() == Some("Drop") && &imp.target_type == name
                }) {
                    return true;
                }
                if seen.iter().any(|s| s == name) {
                    return false;
                }
                seen.push(name.clone());
                if let Some(info) = self.env.structs.get(name) {
                    let fields: Vec<Type> = info.fields.iter().map(|(_, t, _)| t.clone()).collect();
                    return fields.iter().any(|t| self.type_runs_user_drop(t, seen));
                }
                if let Some(info) = self.env.enums.get(name) {
                    let payloads: Vec<Type> = info
                        .variants
                        .iter()
                        .flat_map(|(_, v)| match v {
                            VariantTypeInfo::Unit => Vec::new(),
                            VariantTypeInfo::Tuple(ts) => ts.clone(),
                            VariantTypeInfo::Struct(fs) => {
                                fs.iter().map(|(_, t)| t.clone()).collect()
                            }
                        })
                        .collect();
                    return payloads.iter().any(|t| self.type_runs_user_drop(t, seen));
                }
                false
            }
            Type::Tuple(elems) => elems.iter().any(|e| self.type_runs_user_drop(e, seen)),
            Type::Array { element, .. } => self.type_runs_user_drop(element, seen),
            _ => false,
        }
    }

    /// B-2026-09-01-38 — design.md § Part 8 `Drop`, "Interaction with move
    /// semantics": *"Partial moves out of a struct field are rejected if the
    /// struct has a `Drop` impl: the drop body assumes all fields are present,
    /// so the compiler cannot permit a half-moved struct to reach the
    /// destructor."*
    ///
    /// Nothing enforced that sentence, and the shape it forbids does exactly
    /// what its rationale predicts: `let m = h.r;` leaves `h` half-moved and
    /// still bound, so `H`'s destructor runs over a field that is gone.
    ///
    /// The OWNED-root twin of [`Self::warn_borrow_projection_copy`], and the
    /// split between them is the whole point. A projection off a BORROW copies
    /// (that lint's population); a projection off an OWNED binding MOVES, and
    /// only the move can leave a half-populated struct behind for the drop
    /// body. Both walk the same projection chain and part company at the root.
    fn partial_move_of_drop_struct(&self, value: &Expr, ty: &Type) -> Option<String> {
        if !matches!(
            value.kind,
            ExprKind::FieldAccess { .. } | ExprKind::TupleIndex { .. }
        ) {
            return None;
        }
        // A `Copy` field is read, not moved: the struct keeps every field and
        // the drop body still sees them all. Same exemptions as the borrow
        // twin — a `shared` read RETAINS, and a function value is a fat
        // pointer. A type parameter is a copy only when bounded by `Copy`:
        // otherwise some instance moves it, and every instance shares the
        // one body, so the move is refused here rather than when an
        // instance is elaborated (B-2026-11-19-93, core-semantics §3.7).
        if matches!(ty, Type::Error | Type::Never)
            || self.is_copy_type_during_check(ty)
            || self.copy_is_only_an_rc_retain(ty)
            || matches!(ty, Type::Function { .. })
        {
            return None;
        }
        if let Type::TypeParam(p) = ty {
            let copy_bound = self.enclosing_bounds.get(p.as_str()).is_some_and(|bs| {
                bs.iter()
                    .any(|b| b.path.last().is_some_and(|l| l == "Copy"))
            });
            if copy_bound {
                return None;
            }
        }
        // B-2026-09-03-20 — a BORROW-typed position takes no ownership, so
        // nothing leaves the struct and the drop body still finds every field.
        // The call-argument site already gated on this before it had a rule to
        // gate; hoisting it into the predicate means every NEW site below
        // inherits it instead of re-deriving it, and a `fn f(w: W) -> ref R`
        // returning `w.r` stays legal for the same reason `peek(ref w.r)` does.
        if matches!(ty, Type::Ref(_) | Type::MutRef(_) | Type::Slice { .. }) {
            return None;
        }
        // Walk to the chain's root, and report the type of the object the
        // FINAL projection reads out of: that is the struct left half-moved.
        let object = match &value.kind {
            ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => object,
            _ => return None,
        };
        // B-2026-09-26-5 — a chain rooted at a FRESH TEMP has no named place
        // to resolve, so its owner's type is read from the type already
        // recorded for the projected object.
        let owner = match self.drop_impl_type_name_of(object) {
            Some(o) => o,
            None => match self.drop_impl_type_name_of_fresh_projection(object) {
                Some(o) => o,
                // v2 core §3.6: a `Drop` body anywhere on the path from the
                // root rules the move out, not only on the innermost object
                // (`w.inner.s` with `impl Drop for W`).
                None if self.cli_lint_overrides.strict_core => self.drop_owner_on_path(object)?,
                None => return None,
            },
        };
        // The root must be an owned binding or a fresh temp. A borrow root
        // copies instead of moving, and belongs to `warn_borrow_projection_copy`.
        let mut cur = value;
        loop {
            match &cur.kind {
                ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
                    cur = object;
                }
                ExprKind::Identifier(n) => {
                    let borrowed = self.current_fn_ref_params.contains(n.as_str())
                        && matches!(
                            self.local_scope.lookup(n.as_str()),
                            Some(Type::Ref(_) | Type::MutRef(_))
                        );
                    return (!borrowed).then_some(owner);
                }
                ExprKind::SelfValue => {
                    return (!self.current_fn_ref_params.contains("self")).then_some(owner);
                }
                // B-2026-09-26-5 — a FRESH TEMP (a call's or method call's
                // result, minus the accessors that alias a container's
                // element) is owned by nobody else and still reaches its
                // destructor after the projection, so a field moved out of a
                // `Drop` struct inside it leaves exactly the half-populated
                // value the rule exists for: `mkd(2).name` ran no `D` body on
                // any surface, and `mkw(1).r.name` freed `name` twice compiled.
                _ if crate::ast::projection_reads_fresh_temp(cur) => return Some(owner),
                // A literal, an index: the value is somebody else's element or
                // has no destructor of its own to walk.
                _ => return None,
            }
        }
    }

    /// v2 core §3.7: report each value-producing tail of `e` (through `if`,
    /// `match` and blocks) that is a reference to a non-`Copy` value, where
    /// the whole is owned: taking it would move out of the borrow.
    fn core_check_ref_tails(&mut self, e: &Expr) {
        match &e.kind {
            ExprKind::Block(b) => {
                if let Some(t) = b.final_expr.as_deref() {
                    self.core_check_ref_tails(t);
                }
            }
            ExprKind::If {
                then_block,
                else_branch,
                ..
            } => {
                if let Some(t) = then_block.final_expr.as_deref() {
                    self.core_check_ref_tails(t);
                }
                if let Some(t) = else_branch.as_deref() {
                    self.core_check_ref_tails(t);
                }
            }
            ExprKind::Match { arms, .. } => {
                for a in arms {
                    self.core_check_ref_tails(&a.body);
                }
            }
            _ => {
                let Some((Type::Ref(inner), _)) = self.node_types.get(&e.id) else {
                    return;
                };
                let inner = inner.as_ref().clone();
                // A view binding's tail is already reported as a move of it.
                if self.errors.iter().any(|err| err.span == e.span) {
                    return;
                }
                if matches!(inner, Type::Error | Type::Never | Type::TypeParam(_))
                    || self.is_copy_type_during_check(&inner)
                    || self.copy_is_only_an_rc_retain(&inner)
                {
                    return;
                }
                let has_clone = self.type_supports_clone(&inner);
                let fix_it = has_clone.then(|| crate::typechecker::FixIt {
                    span: Span {
                        offset: e.span.offset + e.span.length,
                        length: 0,
                        line: e.span.line,
                        column: e.span.column,
                    },
                    replacement: ".clone()".to_string(),
                });
                let help = if has_clone {
                    "Write `.clone()` to take a copy"
                } else {
                    "This type has no `.clone()`: make every branch a reference, or take \
                     the value out with `mem.replace` / `Option.take()`"
                };
                self.type_lint_warning_with_fix(
                    format!(
                        "cannot move a non-`Copy` value out of a reference: this branch \
                         yields a reference where the result is an owned value \
                         (core-semantics.md §3.7). {help}"
                    ),
                    e.span,
                    TypeErrorKind::MoveOutOfNoMovePlace,
                    "borrow_projection_copy",
                    fix_it,
                );
            }
        }
    }

    /// v2 core §5.2: whether `ty` holds a reference (a view).
    pub(super) fn core_is_view(&self, ty: &Type) -> bool {
        self.core_is_view_in(ty, 0)
    }

    /// [`Self::core_is_view`], `depth` struct declarations in. A `Str` is a
    /// view, and so is a struct holding one (a `split` iterator over the
    /// text it cuts, B-2026-10-12-7).
    fn core_is_view_in(&self, ty: &Type, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        match ty {
            Type::TypeVar(id) => self
                .env
                .substitutions
                .get(id)
                .is_some_and(|t| self.core_is_view_in(t, depth)),
            Type::Ref(_) | Type::MutRef(_) => true,
            Type::Named { name, args } if name == "StringSlice" && args.is_empty() => true,
            Type::Named { name, args } => {
                args.iter().any(|t| self.core_is_view_in(t, depth))
                    || self.env.structs.get(name).is_some_and(|info| {
                        !info.is_shared
                            && !info.is_par
                            && info
                                .fields
                                .iter()
                                .any(|(_, t, _)| self.core_is_view_in(t, depth + 1))
                    })
            }
            Type::Tuple(ts) => ts.iter().any(|t| self.core_is_view_in(t, depth)),
            _ => false,
        }
    }

    /// The recorded type of `e`, as a view or not; `None` when unrecorded.
    fn core_node_is_view(&self, e: &Expr) -> Option<bool> {
        self.node_types
            .get(&e.id)
            .map(|(ty, _)| self.core_is_view(ty))
    }

    /// v2 core §5.5: the span of a temporary among the origins (§5.3) of the
    /// view `e` evaluates to, if there is one.
    /// Is `object` a library iterator (the library's `VecIter`, an adaptor
    /// over it, ...) whose `method` hands out an item rather than a borrow
    /// of the iterator? An item of `v.iter()` borrows `v`, not the iterator
    /// (docs/library/collections.md's iteration table), so
    /// `let f = v.iter().find(..)` keeps no borrow of the temporary
    /// iterator. `peek` is the one that lends the iterator itself.
    fn core_iterator_lends_its_source(&self, object: &Expr, method: &str) -> bool {
        if !self.library_methods_from_source || matches!(method, "peek" | "peek_mut") {
            return false;
        }
        let Some((Type::Named { name, args }, _)) = self.node_types.get(&object.id) else {
            return false;
        };
        self.env.has_impl("Iterator", name, args)
    }

    /// The temporary among the origins of a view moved into an `own`
    /// parameter: a collection or struct literal built in place carries the
    /// union of its parts' origins (§5.3), and is not itself a temporary the
    /// result borrows (B-2026-11-13-81).
    fn core_moved_view_temp_origin(&self, e: &Expr) -> Option<Span> {
        let parts: Vec<&Expr> = match &e.kind {
            ExprKind::ArrayLiteral(items) | ExprKind::PrefixCollectionLiteral { items, .. } => {
                items.iter().collect()
            }
            ExprKind::StructLiteral { fields, .. } => fields.iter().map(|fi| &fi.value).collect(),
            _ => return self.core_view_temp_origin(e),
        };
        parts
            .into_iter()
            .filter(|x| self.core_node_is_view(x) == Some(true))
            .find_map(|x| self.core_moved_view_temp_origin(x))
    }

    fn core_view_temp_origin(&self, e: &Expr) -> Option<Span> {
        // A branch or argument that is not itself a view borrows nothing.
        if self.core_node_is_view(e) == Some(false) {
            return None;
        }
        match &e.kind {
            // §5.4: a `ref self` method's result borrows `self` only, and a
            // by-value generic one (`unwrap`) carries its receiver's origins.
            ExprKind::MethodCall {
                object,
                method,
                args,
                ..
            } => {
                // `o.unwrap_or(d)` on an `Option[ref T]` may yield `d`, so it
                // carries `d`'s origins too: `String.new()` there is a
                // temporary, while a literal is static (§5.1;
                // B-2026-10-15-16).
                if method == "unwrap_or" && args.len() == 1 {
                    if let Some(t) = self.core_default_temp_origin(&args[0].value) {
                        return Some(t);
                    }
                }
                // A map `Entry` is itself a view of its map (its by-value
                // `or_insert` hands out a reference into the map, not into
                // the entry), so it carries its own origins on.
                let entry = matches!(
                    self.node_types.get(&object.id),
                    Some((Type::Named { name, .. }, _)) if name == "Entry"
                );
                if entry || self.core_iterator_lends_its_source(object, method) {
                    return self.core_view_temp_origin(object);
                }
                // A string literal's text is static: a view of it borrows
                // nothing that dies.
                if matches!(object.kind, ExprKind::StringLit(_)) {
                    return None;
                }
                // `[..].to_vec()` copies the elements out, so the `Vec`
                // carries what they borrow, not the array (B-2026-11-09-50);
                // `[..].into_iter()` moves them out, so its items do too
                // (`["x"].into_iter().collect()` into a `Vec[Str]`).
                if let (ExprKind::ArrayLiteral(items), "to_vec" | "into_iter") =
                    (&object.kind, method.as_str())
                {
                    return items.iter().find_map(|x| self.core_view_temp_origin(x));
                }
                if self.core_expr_is_temp(object) {
                    return Some(object.span);
                }
                if self.core_node_is_view(object) == Some(true) {
                    return self.core_view_temp_origin(object);
                }
                None
            }
            // §5.4: a free function's result borrows every `ref` and view
            // parameter; a constructor or generic call carries its view
            // arguments' origins.
            ExprKind::Call { callee, args } => {
                let params = match &callee.kind {
                    ExprKind::Identifier(n) => {
                        self.env.functions.get(n).map(|sig| sig.params.clone())
                    }
                    _ => None,
                };
                args.iter().enumerate().find_map(|(i, a)| {
                    let v = &a.value;
                    let param = params.as_ref().and_then(|p| p.get(i));
                    let into_view = param.is_some_and(|t| self.core_is_view(t));
                    // An `own` view parameter takes the argument's value, so
                    // a view built in place there (`pick([t.as_str()])`,
                    // `V { s: t.as_str() }`) moves in carrying its own
                    // origins (§5.3), and the literal is no temporary the
                    // result borrows (B-2026-11-13-81).
                    let owned = param.is_some_and(|t| !matches!(t, Type::Ref(_) | Type::MutRef(_)));
                    if into_view && owned && self.core_node_is_view(v) == Some(true) {
                        return self.core_moved_view_temp_origin(v);
                    }
                    // A string literal lent to a view parameter is static
                    // text (§5.1), not a temporary: `tail("abc")` (B-2026-10-18-38).
                    if into_view
                        && !matches!(v.kind, ExprKind::StringLit(_))
                        && self.core_expr_is_temp(v)
                    {
                        return Some(v.span);
                    }
                    if self.core_node_is_view(v) == Some(true) {
                        return self.core_view_temp_origin(v);
                    }
                    None
                })
            }
            ExprKind::Unary {
                op: UnaryOp::Ref | UnaryOp::MutRef,
                operand,
            } => {
                if self.core_expr_is_temp(operand) {
                    Some(operand.span)
                } else {
                    None
                }
            }
            ExprKind::FieldAccess { object, .. }
            | ExprKind::TupleIndex { object, .. }
            | ExprKind::Index { object, .. } => {
                if self.core_node_is_view(object) == Some(true) {
                    self.core_view_temp_origin(object)
                } else {
                    None
                }
            }
            // §5.3: branches take the union of their arms.
            ExprKind::Block(b) => b
                .final_expr
                .as_deref()
                .and_then(|t| self.core_view_temp_origin(t)),
            ExprKind::If {
                then_block,
                else_branch,
                ..
            } => then_block
                .final_expr
                .as_deref()
                .and_then(|t| self.core_view_temp_origin(t))
                .or_else(|| {
                    else_branch
                        .as_deref()
                        .and_then(|t| self.core_view_temp_origin(t))
                }),
            ExprKind::Match { arms, .. } => arms
                .iter()
                .find_map(|a| self.core_view_temp_origin(&a.body)),
            ExprKind::Tuple(items) => items.iter().find_map(|v| {
                if self.core_node_is_view(v) == Some(true) {
                    self.core_view_temp_origin(v)
                } else {
                    None
                }
            }),
            // `a ?? d`, as `a.unwrap_or(d)`.
            ExprKind::NilCoalesce { left, right } => self
                .core_default_temp_origin(right)
                .or_else(|| self.core_view_temp_origin(left)),
            _ => None,
        }
    }

    /// The temporary the default of `unwrap_or` / `??` makes a view of, if
    /// any: a literal there is static, a view carries its own origins, and
    /// anything else that owns its value (`String.new()`, an f-string) is a
    /// temporary (§5.1).
    fn core_default_temp_origin(&self, d: &Expr) -> Option<Span> {
        let literal = matches!(
            d.kind,
            ExprKind::Integer(..)
                | ExprKind::Float(..)
                | ExprKind::CharLit(_)
                | ExprKind::ByteLit(_)
                | ExprKind::StringLit(_)
                | ExprKind::Bool(_)
        );
        if literal {
            return None;
        }
        if self.core_node_is_view(d) == Some(true) {
            return self.core_view_temp_origin(d);
        }
        self.core_expr_is_temp(d).then_some(d.span)
    }

    /// B-2026-10-19-19: one edit that makes a `let`'s view of a temporary
    /// an owned value, when there is one. A default the `unwrap_or` (or
    /// `??`) makes a view of is avoided by copying the item out first
    /// (`m.get(k).cloned().unwrap_or(Vec.new())`), and a `Str` read from a
    /// temporary is kept as its own `String` (`s.substring(0, p).trim()
    /// .to_string()`).
    fn core_temp_view_fix(
        &self,
        value: &Expr,
        temp: &Span,
        kept: &Type,
    ) -> Option<(&'static str, FixIt)> {
        let after = |e: &Expr| Span {
            offset: e.span.offset + e.span.length,
            length: 0,
            line: e.span.line,
            column: e.span.column,
        };
        let opt = match &value.kind {
            ExprKind::MethodCall {
                object,
                method,
                args,
                ..
            } if method == "unwrap_or" && args.len() == 1 => Some((&**object, &args[0].value)),
            ExprKind::NilCoalesce { left, right } => Some((&**left, &**right)),
            _ => None,
        };
        if let Some((opt, default)) = opt {
            let Type::Ref(item) = kept else {
                return None;
            };
            if default.span.offset != temp.offset || !self.type_supports_clone(item) {
                return None;
            }
            return Some((
                ", or copy the item out with `.cloned()` so the default is not borrowed",
                FixIt {
                    span: after(opt),
                    replacement: ".cloned()".to_string(),
                },
            ));
        }
        let str_view =
            matches!(kept, Type::Named { name, args } if name == "StringSlice" && args.is_empty());
        if str_view && matches!(value.kind, ExprKind::MethodCall { .. }) {
            return Some((
                ", or keep an owned copy with `.to_string()`",
                FixIt {
                    span: after(value),
                    replacement: ".to_string()".to_string(),
                },
            ));
        }
        None
    }

    /// B-2026-11-16-183: the fix for a `let` that keeps a view of a
    /// temporary (`let req: Vec[Str] = line.substring(a, b).split(" ")
    /// .collect();`, §5.5): the temporary is bound by a `let` of its own
    /// before the statement, `let req_src = line.substring(a, b);`, and the
    /// view is taken of that binding, which lives as long as the block.
    fn core_bind_temp_first_fix(
        &self,
        pattern: &Pattern,
        value: &Expr,
        temp: &Span,
    ) -> Option<Vec<crate::resolver::TextEdit>> {
        fn find<'e>(e: &'e Expr, at: &Span) -> Option<&'e Expr> {
            if e.span.offset == at.offset && e.span.length == at.length {
                return Some(e);
            }
            match &e.kind {
                ExprKind::MethodCall { object, args, .. } => {
                    find(object, at).or_else(|| args.iter().find_map(|a| find(&a.value, at)))
                }
                ExprKind::Call { callee, args } => {
                    find(callee, at).or_else(|| args.iter().find_map(|a| find(&a.value, at)))
                }
                ExprKind::FieldAccess { object, .. } => find(object, at),
                ExprKind::Index { object, index } => find(object, at).or_else(|| find(index, at)),
                _ => None,
            }
        }
        let stmt = self.current_stmt?;
        if stmt.offset > value.span.offset {
            return None;
        }
        let names = pattern.binding_names();
        let [name] = names.as_slice() else {
            return None;
        };
        let temp_expr = find(value, temp)?;
        let text = crate::formatter::render_expr(temp_expr);
        if text.contains('\n') {
            return None;
        }
        let fresh = format!("{name}_src");
        Some(vec![
            crate::resolver::TextEdit {
                offset: stmt.offset,
                length: 0,
                replacement: format!(
                    "let {fresh} = {text};\n{}",
                    " ".repeat(stmt.column.saturating_sub(1))
                ),
            },
            crate::resolver::TextEdit {
                offset: temp.offset,
                length: temp.length,
                replacement: fresh,
            },
        ])
    }

    /// v2 core §5.5: whether `e` produces a temporary that owns its value
    /// (one with no named place), as opposed to a place or a view.
    /// v2 core §5.5: a `ref` binding in a `let` (or `let … else`) pattern
    /// borrows from the initializer, and when that is a temporary it is
    /// dropped at the `;` while the binding lives on. There is no temporary
    /// lifetime extension, so this is rejected: bind the temporary first, or
    /// bind the part by value.
    fn core_reject_ref_pattern_into_temp(&mut self, pattern: &Pattern, value: &Expr) {
        if !self.cli_lint_overrides.strict_core || !self.core_expr_is_temp(value) {
            return;
        }
        let borrowed = pattern.binding_name_spans().into_iter().find(|(_, span)| {
            let key = SpanKey::from_span(span);
            self.program.ref_binding_spans.contains(&key)
                || self.program.mut_ref_binding_spans.contains(&key)
        });
        let Some((name, _)) = borrowed else {
            return;
        };
        self.type_error(
            format!(
                "a reference to a temporary outlives its statement (core-semantics.md \
                 §5.5): `ref {name}` borrows from a temporary that is dropped at the `;`. \
                 Bind the temporary to a variable first, or bind `{name}` by value"
            ),
            value.span,
            TypeErrorKind::TypeMismatch,
        );
    }

    /// v2 core §5.5: a collection whose elements are views keeps what is
    /// stored in it past the statement, so a temporary stored there (an owned
    /// call result lent to a `ref` element, or a view of one) is dropped at
    /// the `;` while the collection still holds a reference to it: `refs.push(
    /// words[0].clone())` into a `Vec[ref String]` (B-2026-11-22-2). The
    /// library's storing methods are natives, so the MIR borrow check, which
    /// sees what a user function's `own` parameter keeps, never saw these.
    pub(super) fn core_reject_temp_into_view_elements(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        errors_before: usize,
    ) {
        if !self.cli_lint_overrides.strict_core || self.errors.len() > errors_before {
            return;
        }
        let Some(recv) = self.expr_types.get(&SpanKey::from_span(&object.span)) else {
            return;
        };
        // Head only: resolving the whole receiver clones a deep
        // adapter tower per method call (B-2026-12-05-2).
        let recv = super::exprs::resolved_top(recv, &self.env.substitutions);
        let recv = match recv {
            Type::Ref(t) | Type::MutRef(t) => {
                super::exprs::resolved_top(t, &self.env.substitutions)
            }
            t => t,
        };
        let Type::Named { name, args: targs } = recv else {
            return;
        };
        let slots = Self::core_stored_arg_slots(name, method, targs, args.len());
        let recv_display = (!slots.is_empty()).then(|| type_display(recv));
        let is_map = name.starts_with("Map") || name.starts_with("SortedMap");
        for (i, elem) in slots {
            let elem = self.resolved_now(&elem);
            if !self.core_is_view(&elem) {
                continue;
            }
            let value = &args[i].value;
            let owned_call = matches!(
                value.kind,
                ExprKind::Call { .. } | ExprKind::MethodCall { .. }
            ) && self.core_node_is_view(value) == Some(false);
            let temp = if owned_call {
                Some(value.span)
            } else {
                self.core_view_temp_origin(value)
            };
            let Some(temp) = temp else {
                continue;
            };
            // `x.clone()` of a place: store a view of `x` itself. Any other
            // temporary has no place to view until it is bound.
            let view_of = match &value.kind {
                ExprKind::MethodCall {
                    object,
                    method: m,
                    args: a,
                    ..
                } if m == "clone" && a.is_empty() && !self.core_expr_is_temp(object) => {
                    let text = crate::formatter::render_expr(object);
                    (!text.contains('\n')).then_some(text)
                }
                _ => None,
            };
            let first = match view_of {
                Some(place) => format!("store a view of `{place}` instead (`let w = ref {place};` before the statement, then `{method}` `w`)"),
                None => "bind the value to a variable that outlives the collection, and store a view of that".to_string(),
            };
            let what = if is_map { "entries" } else { "elements" };
            self.type_error(
                format!(
                    "a reference to a temporary outlives its statement (core-semantics.md \
                     §5.5): the `{recv}` keeps this argument as one of its {what}, a \
                     `{elem}`, but it borrows from a temporary that is dropped at the `;`, \
                     and there is no temporary lifetime extension\n\
                     help: {first}, or let the collection own its {what} (a `{owned}` \
                     element)",
                    recv = recv_display.as_deref().unwrap_or_default(),
                    elem = type_display(&elem),
                    owned = match &elem {
                        Type::Ref(t) | Type::MutRef(t) => type_display(t),
                        Type::Named { name, .. } if name == "StringSlice" => "String".to_string(),
                        t => type_display(t),
                    },
                ),
                temp,
                TypeErrorKind::TypeMismatch,
            );
        }
    }

    /// The arguments of `recv.method(..)` that a library collection keeps as
    /// elements or entries, each with the type of the slot it is stored in.
    fn core_stored_arg_slots(
        name: &str,
        method: &str,
        targs: &[Type],
        nargs: usize,
    ) -> Vec<(usize, Type)> {
        match (name, method, targs, nargs) {
            ("Vec" | "VecDeque", "push" | "push_back" | "push_front", [t], 1) => {
                vec![(0, t.clone())]
            }
            ("Vec" | "VecDeque", "insert" | "resize", [t], 2) => vec![(1, t.clone())],
            ("Vec" | "VecDeque", "fill", [t], 1) => vec![(0, t.clone())],
            ("Set" | "SortedSet", "insert", [t], 1) => vec![(0, t.clone())],
            ("Map" | "SortedMap", "insert", [k, v], 2) => vec![(0, k.clone()), (1, v.clone())],
            // `entry(k)` keeps the key when the entry is vacant
            // (B-2026-11-23-12).
            ("Map" | "SortedMap", "entry", [k, _], 1) => vec![(0, k.clone())],
            _ => Vec::new(),
        }
    }

    /// v2 core §5.3: an owned local or a place stored into a `ref` element
    /// is lent, not moved, as `push` lends a local (B-2026-10-14-13). Every
    /// storing method records the lend, and so does `entry(k).or_insert(v)`,
    /// so the ownership pass reports neither a use after a move nor an
    /// element moved out of its collection where the MIR builder borrows
    /// (B-2026-11-22-49).
    pub(super) fn core_note_lent_into_view_elements(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[CallArg],
    ) {
        if !self.cli_lint_overrides.strict_core {
            return;
        }
        let Some(recv) = self.expr_types.get(&SpanKey::from_span(&object.span)) else {
            return;
        };
        // Head only: resolving the whole receiver clones a deep
        // adapter tower per method call (B-2026-12-05-2).
        let recv = super::exprs::resolved_top(recv, &self.env.substitutions);
        let recv = match recv {
            Type::Ref(t) | Type::MutRef(t) => {
                super::exprs::resolved_top(t, &self.env.substitutions)
            }
            t => t,
        };
        let Type::Named { name, args: targs } = recv else {
            return;
        };
        let slots = match (name.as_str(), method, targs.as_slice(), args.len()) {
            ("Entry", "or_insert", [_, v], 1) => vec![(0, v.clone())],
            _ => Self::core_stored_arg_slots(name, method, targs, args.len()),
        };
        for (i, elem) in slots {
            let elem = self.resolved_now(&elem);
            self.note_view_lent_into_ref(&args[i].value, &elem, true);
            self.note_parts_lent_into_ref_slots(&args[i].value, &elem, false);
        }
    }

    pub(super) fn core_expr_is_temp(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Call { .. }
            | ExprKind::MethodCall { .. }
            | ExprKind::Block(_)
            | ExprKind::If { .. }
            | ExprKind::Match { .. } => self.core_node_is_view(e) == Some(false),
            ExprKind::Integer(..)
            | ExprKind::Float(..)
            | ExprKind::CharLit(_)
            | ExprKind::ByteLit(_)
            | ExprKind::StringLit(_)
            | ExprKind::InterpolatedStringLit(_)
            | ExprKind::Bool(_)
            | ExprKind::Binary { .. }
            | ExprKind::ArrayLiteral(_)
            // A prefix (`Vec[..]`, `vec![..]`), repeat or map literal builds a
            // value as surely as `[..]` does (B-2026-11-04-45).
            | ExprKind::PrefixCollectionLiteral { .. }
            | ExprKind::RepeatLiteral { .. }
            | ExprKind::MapLiteral { .. }
            | ExprKind::StructLiteral { .. }
            | ExprKind::Cast { .. } => true,
            ExprKind::FieldAccess { object, .. }
            | ExprKind::TupleIndex { object, .. }
            | ExprKind::Index { object, .. } => self.core_expr_is_temp(object),
            _ => false,
        }
    }

    /// The first type with a `Drop` body among the objects `expr` projects
    /// out of, innermost first (`expr` itself was already asked).
    fn drop_owner_on_path(&self, expr: &Expr) -> Option<String> {
        let mut cur = expr;
        while let ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } =
            &cur.kind
        {
            cur = object;
            if let Some(o) = self
                .drop_impl_type_name_of(cur)
                .or_else(|| self.drop_impl_type_name_of_fresh_projection(cur))
            {
                return Some(o);
            }
        }
        None
    }

    /// B-2026-09-26-5 — [`Self::drop_impl_type_name_of`] for a projected object
    /// that is not a named place: the chain's root is a fresh temp, so the type
    /// comes from the one already recorded for `expr`.
    fn drop_impl_type_name_of_fresh_projection(&self, expr: &Expr) -> Option<String> {
        // A named place's type is its scope's, which `drop_impl_type_name_of`
        // has read. A struct update's base shares its span with the field
        // read `..x` becomes, so the type recorded there is the field's: `D`
        // for `P { b: 3, ..x }`, whose `a: D` then read as a move out of a
        // `D` (B-2026-11-19-7).
        if self.place_named_type(expr).is_some() {
            return None;
        }
        let name = match self.expr_types.get(&SpanKey::from_span(&expr.span))? {
            Type::Named { name, .. } => name.clone(),
            _ => return None,
        };
        self.env
            .impls
            .iter()
            .any(|imp| imp.trait_name.as_deref() == Some("Drop") && imp.target_type == name)
            .then_some(name)
    }

    /// The named type of a place expression, resolved from the scope and the
    /// struct field table alone.
    ///
    /// Deliberately narrow: a binding, `self`, or a chain of field reads off
    /// one of those. Anything else answers `None`, which makes the rule above
    /// decline rather than guess — a rejection that fires on a shape nobody
    /// verified is worse than one that misses it.
    fn place_named_type(&self, expr: &Expr) -> Option<String> {
        let ty = match &expr.kind {
            ExprKind::Identifier(n) => self.local_scope.lookup(n.as_str())?.clone(),
            ExprKind::SelfValue => self.current_self_type.clone()?,
            ExprKind::FieldAccess { object, field } => {
                let owner = self.place_named_type(object)?;
                self.env
                    .structs
                    .get(&owner)?
                    .fields
                    .iter()
                    .find(|(n, _, _)| n == field)
                    .map(|(_, t, _)| t.clone())?
            }
            _ => return None,
        };
        match ty {
            Type::Named { name, .. } => Some(name),
            _ => None,
        }
    }

    /// The type name of `expr` when that type declares its own `Drop` impl.
    /// `None` for anything else, which is what keeps this rule off every
    /// struct that has no destructor to confuse.
    fn drop_impl_type_name_of(&self, expr: &Expr) -> Option<String> {
        let name = self.place_named_type(expr)?;
        self.env
            .impls
            .iter()
            .any(|imp| imp.trait_name.as_deref() == Some("Drop") && imp.target_type == name)
            .then_some(name)
    }

    /// The PATTERN spelling of [`Self::warn_partial_move_of_drop_struct`]:
    /// `let H { r, .. } = h;` and `match h { H { r, .. } => .. }` move a field
    /// out of a `Drop`-implementing struct exactly as `let m = h.r;` does, and
    /// design.md § Part 8 `Drop` rejects all of them for the same reason.
    ///
    /// Fires only on an OWNED scrutinee: under `ref` / `mut ref` the arm
    /// bindings are borrows, so nothing leaves the struct. And only when some
    /// bound field is non-`Copy` — a pattern that binds scalars alone leaves
    /// every heap-bearing field where the destructor expects it.
    pub(super) fn reject_partial_move_pattern(
        &mut self,
        pattern_span: Span,
        struct_name: &str,
        fields: &[crate::ast::FieldPattern],
        mode: crate::typechecker::types::ScrutineeMode,
    ) {
        use crate::typechecker::types::ScrutineeMode;
        // v2 core: each binding that moves a part out is reported on its own,
        // with a `ref` fix (`reject_core_move_out_binding`).
        if !matches!(mode, ScrutineeMode::Owned) || self.cli_lint_overrides.strict_core {
            return;
        }
        let has_drop =
            self.env.impls.iter().any(|imp| {
                imp.trait_name.as_deref() == Some("Drop") && imp.target_type == struct_name
            });
        if !has_drop {
            return;
        }
        let Some(info) = self.env.structs.get(struct_name).cloned() else {
            return;
        };
        // A `shared` or `sync` value is a `ref` scrutinee wherever it is
        // matched (core semantics §4.6): its parts bind `ref`s through the
        // handle, so nothing leaves the object (B-2026-11-17-33).
        if info.is_shared || info.is_par {
            return;
        }
        // A field is MOVED when its sub-pattern binds it by value. A `_`
        // binds nothing, and a nested pattern that only reads scalars moves
        // nothing either — but the conservative test is the field's TYPE,
        // which is what the drop body will find missing.
        let moved: Vec<&str> = fields
            .iter()
            .filter(|f| match f.pattern.as_ref() {
                Some(p) if matches!(p.kind, crate::ast::PatternKind::Wildcard) => false,
                // A `ref` sub-pattern borrows the field where it is.
                Some(p) => !self
                    .program
                    .ref_binding_spans
                    .contains(&crate::resolver::SpanKey::from_span(&p.span)),
                None => true,
            })
            .filter_map(|f| {
                let (name, ty, _) = info.fields.iter().find(|(n, _, _)| *n == f.name)?;
                let movable = !matches!(ty, Type::Error | Type::Never)
                    && !self.is_copy_type_during_check(ty)
                    && !self.copy_is_only_an_rc_retain(ty)
                    && !matches!(ty, Type::Function { .. } | Type::TypeParam(_));
                movable.then_some(name.as_str())
            })
            .collect();
        if moved.is_empty() {
            return;
        }
        let list = moved.join("`, `");
        self.type_lint_warning_with_fix(
            format!(
                "this pattern moves `{list}` out of `{struct_name}`, which has its own \
                 `impl Drop`: the struct still reaches its destructor, so its drop body — \
                 and the field walk after it — run over a half-populated value. design.md \
                 § Part 8 `Drop` rejects this shape. Bind the whole struct and read the \
                 field in place, or give the field a `.clone()`"
            ),
            pattern_span,
            TypeErrorKind::TypeMismatch,
            "partial_move_of_drop_struct",
            None,
        );
    }

    /// B-2026-09-13-11 / B-2026-09-13-12 — the ENUM-VARIANT sibling of
    /// [`Self::reject_partial_move_pattern`].
    ///
    /// design.md § Part 8 `Drop` left enum variant payloads out of the rule in
    /// v1, and said exactly what would bring them in: "It is left out because
    /// all four surfaces AGREE on that spelling today (measured), so there is
    /// no defect to remove and a rejection would only delete working code. If a
    /// divergence is ever measured there, extend the rule then — with the
    /// measurement, as here."
    ///
    /// THE MEASUREMENT, on `enum K { A(R2), B }` with `impl Drop for K`:
    ///
    /// ```text
    /// let-else, arm moves the leaf   --interp  dK / g:z / end
    ///                                compiled       g:z / end     <- divergence
    /// match,    arm moves the leaf   all four  len:1 / end        (no `dK`)
    /// match,    arm only READS it    all four  a:z / dK / len:0 / end
    /// ```
    ///
    /// The first line is the divergence the spec asks for. The second and third
    /// are the reason a count cannot simply be chosen: the enclosing enum's
    /// `Drop` body is conditioned on what the ARM BODY does with a leaf
    /// binding, so the observable body count of a type depends on what its
    /// consumer does with a field — the property `Drop` exists to make
    /// predictable. Rejecting the move removes the divergence and the
    /// body-dependence together, which is why it beats picking zero or one.
    ///
    /// Fires on the same terms as the struct rule: an OWNED scrutinee only
    /// (under `ref` / `mut ref` the bindings are borrows and nothing leaves),
    /// and only when some bound position is non-`Copy`. A read-only arm moves
    /// nothing and stays legal, which is what keeps the third line above
    /// working.
    pub(super) fn reject_partial_move_variant_pattern(
        &mut self,
        pattern_span: Span,
        enum_name: &str,
        variant_name: &str,
        bound: &[(String, Type)],
        body: Option<&Expr>,
        mode: crate::typechecker::types::ScrutineeMode,
    ) {
        use crate::typechecker::types::ScrutineeMode;
        // v2 core: a plain binding of the payload moves it out whatever the
        // arm does with it (§4.6), and `reject_core_move_out_binding` reports
        // it per binding with a `ref` fix.
        if !matches!(mode, ScrutineeMode::Owned) || self.cli_lint_overrides.strict_core {
            return;
        }
        // B-2026-09-16-24 — a scrutinee that is a PROJECTION OFF A BORROW is
        // this rule's one false-positive class, and it is a false positive by
        // the rule's OWN stated terms: the doc above says it fires on "an
        // OWNED scrutinee only (under `ref` / `mut ref` the bindings are
        // borrows and nothing leaves)", which is exactly the situation here —
        // but `ScrutineeMode::classify` answers `Owned`, because the
        // projection's TYPE is `E` rather than `ref E`.
        //
        // Nothing leaves the original, so this rule's message ("its drop body
        // runs over a payload that is already gone") is FALSE at such a site.
        // design.md § "Field projection off a borrow" settles which reading is
        // right: "The pattern spellings copy at the materialization, not at
        // the scrutinee" — the binding is a view, and the copy taken where an
        // arm materializes it is a copy of the BINDING. The enum whose
        // destructor later runs is the ORIGINAL, whose payload is intact.
        //
        // Measured on `enum E { A(R), B }` with `impl Drop` on both, through
        // `mut ref h` and `ref h`, identical on all four surfaces (`--interp`,
        // JIT, `-O0`, default auto-par) and valgrind-clean with a `String`
        // payload — the original's body prints its content, so the deep copy
        // really is a second live value rather than an alias:
        //
        //     match h.e { E.A(r) => { let m = r; .. } }   dR1 dE dR1
        //     if let E.A(r) = h.e { let m = r; .. }       dR7 dE dR7
        //     let E.A(r) = h.e else { .. }                dR5 dE dR5
        //
        // Each is the materialized payload copy, then the original's complete
        // shell+payload pair. The CONTROL that must keep firing is a
        // projection off an OWNED local (`let mut h = ..; match h.e { .. }`),
        // which prints `got9 dR9 dE` — ONE payload body, and `dE` over a
        // payload that really did leave. The borrow root separates the two.
        //
        // The suggested fix-it is wrong here too: "bind the whole value"
        // spells `let e: E = h.e`, which copies the WHOLE ENUM and so really
        // does run a shell body over a moved-out payload (`dR2 dE dE dR2`) —
        // it introduces the hazard this rule exists to prevent.
        if self.current_scrutinee_borrow_projection {
            return;
        }
        let has_drop =
            self.env.impls.iter().any(|imp| {
                imp.trait_name.as_deref() == Some("Drop") && imp.target_type == enum_name
            });
        if !has_drop {
            return;
        }
        let moved = bound.iter().any(|(name, ty)| {
            let movable = !matches!(ty, Type::Error | Type::Never)
                && !self.is_copy_type_during_check(ty)
                && !self.copy_is_only_an_rc_retain(ty)
                && !matches!(ty, Type::Function { .. } | Type::TypeParam(_))
                && !matches!(ty, Type::Ref(_) | Type::MutRef(_) | Type::Slice { .. });
            // The ARM BODY decides, not the binding's type alone. This is the
            // one place this rule departs from its struct sibling, and the
            // measurement is why: the struct rule's read-only spelling was
            // BROKEN (`dR` twice, the second over a zeroed field), so
            // rejecting on type alone removed a defect. Here the read-only
            // spelling is CORRECT on all four surfaces, and a type-only test
            // rejects it along with the moving one — measured at 45 codegen
            // fixtures, against the struct rule's 8, because a read-only
            // payload destructure is a mainstream spelling in this corpus.
            // design.md asked for the divergence to be removed, not for
            // working code to be deleted, so the gate is consumption.
            //
            // `binding_only_borrowed` is the SAME classifier codegen uses to
            // decide whether a payload binding takes a consuming channel, so a
            // position counts as moved here on exactly the terms the rest of
            // the compiler calls a move. No body to consult (the `let` /
            // let-else route) means the binding outlives the statement, which
            // is itself a move.
            // B-2026-09-13-11 — a projection off the binding whose FIELD TYPE
            // is `Copy` is a read, not a partial move. The syntactic walk in
            // `consume_class` calls every projection rooted at a binding a
            // move, which is the right bias for a drop-DISARM decision and the
            // wrong one here: it made `match self { E.A(r) => return r.id }`
            // — a scalar read — look like a consuming arm, and that single
            // miscall accounted for most of the fixtures this rule appeared to
            // break. `result_escape.rs`'s `projection_is_read` takes the
            // blanket form of this knob; blanket is too loose here, because a
            // projection of a NON-`Copy` field (`return r.s`) really does move
            // it out and really does leave the enum's drop body over a
            // half-moved payload — the hazard this rule exists for.
            let copy_fields: std::collections::HashSet<String> = match ty {
                Type::Named { name: tn, .. } => self
                    .env
                    .structs
                    .get(tn.as_str())
                    .map(|info| {
                        info.fields
                            .iter()
                            .filter(|(_, ft, _)| {
                                self.is_copy_type_during_check(ft)
                                    || self.copy_is_only_an_rc_retain(ft)
                            })
                            .map(|(fname, _, _)| fname.clone())
                            .collect()
                    })
                    .unwrap_or_default(),
                _ => std::collections::HashSet::new(),
            };
            let copy_read = |e: &Expr| -> bool {
                let ExprKind::FieldAccess { object, field } = &e.kind else {
                    return false;
                };
                matches!(&object.kind, ExprKind::Identifier(n) if n == name)
                    && copy_fields.contains(field.as_str())
            };
            let consumed = match (body, self.current_arm_body_block.as_deref()) {
                (Some(b), _) => {
                    !crate::consume_class::binding_only_borrowed_with(name, b, &copy_read)
                }
                // `if let` / `while let` scope the binding to a BLOCK, whose
                // value is its `final_expr`, so a forwarding tail counts as a
                // transfer exactly as a consuming statement does.
                (None, Some(b)) => {
                    !crate::consume_class::binding_only_borrowed_block_with(name, b, &copy_read)
                }
                // No scope to consult: the `let` / let-else route, where the
                // binding outlives the statement and that is itself a move.
                (None, None) => true,
            };
            movable && consumed
        });
        if !moved {
            return;
        }
        self.type_lint_warning_with_fix(
            format!(
                "this pattern moves a payload out of `{enum_name}.{variant_name}`, and \
                 `{enum_name}` has its own `impl Drop`: the enum still reaches its \
                 destructor, so its drop body runs over a payload that is already gone. \
                 design.md § Part 8 `Drop` rejects this shape. Bind the whole value and \
                 read the payload in place, or give it a `.clone()`"
            ),
            pattern_span,
            TypeErrorKind::TypeMismatch,
            "partial_move_of_drop_enum",
            None,
        );
    }

    /// B-2026-09-03-20 — `Some(w.r)` / `Ok(w.r)` / `Err(w.r)`, both the bare
    /// and the `Option.Some` / `Result.Ok` path spellings.
    ///
    /// A USER enum's `E.A(w.r)` is an ordinary call and rides the argument loop
    /// in `infer_call`'s non-generic branch. The three prelude constructors do
    /// not: they are answered by dedicated arms that derive the payload slot
    /// from the EXPECTED type, so there is no `(arg, param_ty)` pair to hang
    /// this off. Rather than re-derive the slot here — which would have to
    /// track every one of those arms — read the type the call already recorded
    /// for the payload expression. An unrecorded payload is skipped: the rule
    /// declines rather than guesses, which is the same bargain
    /// `place_named_type` makes.
    pub(super) fn check_prelude_ctor_payload_partial_move(
        &mut self,
        callee: &Expr,
        args: &[crate::ast::CallArg],
    ) {
        let variant = match &callee.kind {
            ExprKind::Identifier(n) => n.as_str(),
            ExprKind::Path { segments, .. } if segments.len() == 2 => segments[1].as_str(),
            _ => return,
        };
        if !matches!(variant, "Some" | "Ok" | "Err") {
            return;
        }
        self.check_prelude_ctor_payload_partial_move_named(variant, args);
    }

    /// The shared tail of the rule above, reached from the CALL spelling by
    /// name-matching the callee and from the generic-qualified METHOD spelling
    /// (`Option[R].Some(x)`) by the method name.
    pub(super) fn check_prelude_ctor_payload_partial_move_named(
        &mut self,
        variant: &str,
        args: &[crate::ast::CallArg],
    ) {
        if !matches!(variant, "Some" | "Ok" | "Err") || args.len() != 1 {
            return;
        }
        let value = &args[0].value;
        let Some(ty) = self
            .expr_types
            .get(&crate::resolver::SpanKey::from_span(&value.span))
            .cloned()
        else {
            return;
        };
        self.warn_partial_move_of_drop_struct(value, &ty);
        // B-2026-09-04-15 — the RC-owner spelling, in the same ctor-payload
        // value position (`Option.Some(h.a)` moves the field out too).
        self.reject_shared_field_move(value, &ty);
    }

    pub(super) fn warn_partial_move_of_drop_struct(&mut self, value: &Expr, ty: &Type) {
        let Some(owner) = self.partial_move_of_drop_struct(value, ty) else {
            return;
        };
        // v2 core §3.7 (C3): an error under the strict commands, worded as
        // the core states it, with `.clone()` as the fix where it exists.
        if self.cli_lint_overrides.strict_core {
            let has_clone = self.type_supports_clone(ty);
            // No `.clone()` yet: a derive, and the next pass writes it.
            let derive = (!has_clone)
                .then(|| self.copy_derive_fix(ty))
                .flatten()
                .filter(|f| f.adds_clone());
            let help = if has_clone {
                "Write `.clone()` to take a copy, or keep using it in place"
            } else if derive.is_some() {
                "This type has no `.clone()` yet: derive `Clone` on it and write `.clone()` \
                 to take a copy, or keep using it in place"
            } else {
                "This type has no `.clone()`: use it in place, or take it with \
                 `mem.replace` / `mem.swap` / `Option.take()`"
            };
            let fix_it = if has_clone {
                Some(crate::typechecker::FixIt {
                    span: Span {
                        offset: value.span.offset + value.span.length,
                        length: 0,
                        line: value.span.line,
                        column: value.span.column,
                    },
                    replacement: ".clone()".to_string(),
                })
            } else {
                derive
            };
            self.type_lint_warning_with_fix(
                format!(
                    "cannot move a non-`Copy` field out of `{owner}`, which has a `Drop` \
                     body: the body needs every field when it runs \
                     (core-semantics.md §3.7). {help}"
                ),
                value.span,
                TypeErrorKind::MoveOutOfNoMovePlace,
                "partial_move_of_drop_struct",
                fix_it,
            );
            return;
        }
        self.type_lint_warning_with_fix(
            format!(
                "moving a field out of `{owner}`, which has its own `impl Drop`: the struct \
                 stays bound and still reaches its destructor, but the moved-out field is \
                 gone by then, so `{owner}`'s drop body — and the field walk after it — run \
                 over a half-populated value. design.md § Part 8 `Drop` rejects this shape. \
                 Consume the whole struct instead, or give the field a `.clone()`"
            ),
            value.span,
            TypeErrorKind::TypeMismatch,
            "partial_move_of_drop_struct",
            None,
        );
    }

    /// B-2026-08-31-3 — the GATE of [`Self::reject_index_move_non_copy`],
    /// extracted so the match-arm rule below asks the identical question.
    ///
    /// True when `value` is an index expression that NAMES an element the
    /// container still owns and whose type cannot be read out by value —
    /// exactly the set that function rejects. Every exemption it carries is an
    /// exemption here, which is the point of sharing one body: a shape that is
    /// not a move at `let t = v[i]` is not a move one level down either.
    pub(super) fn index_read_names_a_borrowed_element(&self, value: &Expr, ty: &Type) -> bool {
        if !matches!(value.kind, ExprKind::Index { .. }) {
            return false;
        }
        if self
            .index_read_is_fresh_value
            .contains(&SpanKey::from_span(&value.span))
        {
            return false;
        }
        if let ExprKind::Index { object, .. } = &value.kind {
            if self.index_object_has_soa_layout(object) {
                return false;
            }
        }
        if let Type::Named { name, args } = ty {
            if args.is_empty() && self.struct_has_soa_layout(name) {
                return false;
            }
        }
        self.type_cannot_leave_a_borrowed_place(ty)
    }

    /// B-2026-08-31-3 — the TYPE-only half of the gate above, so the match-arm
    /// rule can ask it of a BINDING rather than of the scrutinee.
    ///
    /// A `Copy` element, a `shared` handle and a function value all copy out of
    /// a borrowed place without leaving a hole, which is why the sibling rule
    /// exempts each of them; `Error` / `Never` are recovery types and carry no
    /// ownership story. Everything else has to stay where it is.
    ///
    /// Asking this per BINDING is what keeps the match-arm rule honest:
    /// `match program[pc] { Push(n) => stack.push(n) }` over
    /// `enum Instr { Push(i64) }` consumes `n`, and `n` is an `i64` — nothing
    /// moves out of `program`. Gating on the SCRUTINEE's type alone rejected
    /// that, which is a false positive `examples/vm.kara` caught immediately.
    pub(super) fn type_cannot_leave_a_borrowed_place(&self, ty: &Type) -> bool {
        if matches!(ty, Type::Error | Type::Never) || self.is_copy_type_during_check(ty) {
            return false;
        }
        if matches!(ty, Type::Shared(_))
            || matches!(ty, Type::Named { name, .. } if self.name_is_shared_decl(name))
        {
            return false;
        }
        if matches!(ty, Type::Function { .. }) {
            return false;
        }
        // A type parameter bounded by a function trait is a function value
        // too: a bare `f: F` hands on what it borrows as a bare `f: Fn(..)`
        // does (B-2026-11-19-103).
        if let Type::TypeParam(p) = ty {
            if self
                .enclosing_bounds
                .get(p)
                .is_some_and(|bs| bs.iter().any(|b| b.fn_sig.is_some()))
            {
                return false;
            }
        }
        true
    }

    /// A value whose every part is copied or is a counted `shared` handle:
    /// a bare `shared` type, or an `Option` / `Result` / tuple / array of
    /// such parts (`Option[Node]`, `(Node, i64)`) — the shapes D5 passes to
    /// a bare parameter by value (`d5_params::copy_like`). Reading one out of
    /// a container copies or retains each part and leaves no hole
    /// (B-2026-10-12-26).
    fn index_read_counts_or_copies(&self, ty: &Type) -> bool {
        match ty {
            Type::Shared(_) => true,
            Type::Named { name, .. } if self.name_is_shared_decl(name) => true,
            Type::Named { name, args }
                if matches!(name.as_str(), "Option" | "Result") && !args.is_empty() =>
            {
                args.iter()
                    .all(|t| self.index_read_part_counts_or_copies(t))
            }
            Type::Tuple(elems) => elems
                .iter()
                .all(|t| self.index_read_part_counts_or_copies(t)),
            Type::Array { element, .. } => self.index_read_part_counts_or_copies(element),
            _ => false,
        }
    }

    pub(super) fn index_read_part_counts_or_copies(&self, ty: &Type) -> bool {
        self.is_copy_type_during_check(ty) || self.index_read_counts_or_copies(ty)
    }

    pub(super) fn reject_index_move_non_copy(&mut self, value: &Expr, ty: &Type) {
        if !matches!(value.kind, ExprKind::Index { .. }) {
            return;
        }
        // Not every `expr[i]` is an element alias. A range slice
        // (`s[a..b]`, `v[a..b]`), a `Column` positional read and a `weak`
        // element upgrade all CONSTRUCT a value rather than name one that
        // is already in the container — nothing is moved out, so there is
        // nothing to reject. Index inference marks each of those; anything
        // unmarked is treated as not-an-alias too, which keeps a path
        // nobody classified from being rejected by accident.
        if self
            .index_read_is_fresh_value
            .contains(&SpanKey::from_span(&value.span))
        {
            return;
        }
        // An SoA-laid-out container is the same story told by the layout
        // rather than by the type. Under `layout entities: Vec[Entity]`
        // the element has no contiguous existence at all — its fields live
        // in one buffer per group — so `entities[i]` cannot name a stored
        // element; codegen REASSEMBLES a fresh struct from every group
        // buffer (`compile_soa_index_read`). Nothing is moved out of the
        // container because there is no single thing in the container to
        // move. Checked here rather than marked in inference: the layout is
        // attached to the BINDING, so the object expression is what knows.
        if let ExprKind::Index { object, .. } = &value.kind {
            if self.index_object_has_soa_layout(object) {
                return;
            }
        }
        // The same layout reached by TYPE rather than by name. A parameter
        // or a returned collection carries its own binding name, so the
        // match above misses it (`fn f(es: Vec[Entity])` indexed as
        // `es[i]`). Any struct some layout block groups is materialized on
        // read wherever that grouping is in force.
        //
        // Deliberately over-broad: a struct that HAS a layout somewhere but
        // is also held in a plain `Vec` would be a genuine element read, and
        // this skips it too. That is the safe direction — the rule's job is
        // to stop a divergence, and declining to reject one shape costs less
        // than rejecting valid code.
        if let Type::Named { name, args } = ty {
            if args.is_empty() && self.struct_has_soa_layout(name) {
                return;
            }
        }
        if matches!(ty, Type::Error | Type::Never) || self.is_copy_type_during_check(ty) {
            return;
        }
        // A `shared` handle is exempt for the same reason the marked
        // paths are: reading one out of a container RETAINS it, leaving
        // the container's slot intact. The rule exists because a container
        // is not partially movable — there is no `Vec` with a hole in it —
        // and an RC handle copy makes no hole. Nor is the `Drop`-body
        // divergence this row was filed for reachable here: RC decides when
        // a shared value is destroyed, so neither backend runs a user `Drop`
        // body on the read.
        if self.index_read_counts_or_copies(ty) {
            return;
        }
        // A function value is a fat pointer, and reading one out of a
        // container copies the pointer pair — the container keeps its own.
        // `Vec[Fn(i64) -> i64]` holding a bare `fn` is the plain case, and
        // rejecting it also steered toward a `.clone()` that does not exist:
        // codegen has no `clone` arm for an indexed fn element, so the
        // rule's own fix-it produced `no handler for method 'clone'`.
        // Exempted rather than declared `Copy`, because a CAPTURING closure
        // shares the same type and may carry an RC'd environment — widening
        // `is_copy_type_during_check` would reach far past this rule.
        if matches!(ty, Type::Function { .. }) {
            return;
        }
        // A type parameter clones only under a `Clone` bound: the
        // environment answers `true` for any parameter, and the
        // `.clone()` fix then failed its re-check with E0236 on an unbounded
        // `T` (B-2026-11-16-294).
        let has_clone = match ty {
            Type::TypeParam(p) => self.type_param_has_clone_bound(p),
            _ => self.type_supports_clone(ty),
        };
        // The element as written (`v[0]`), not a schematic `v[i]`
        // (B-2026-10-19-61).
        let text = crate::formatter::render_expr(value);
        let shown = super::types::type_display(ty);
        let message = if has_clone {
            format!(
                "error[E_INDEX_MOVE_NON_COPY]: cannot move `{text}` out of an index: it \
                 evaluates to a `ref {shown}`, and `{shown}` is not `Copy`. Borrow it \
                 (`ref {text}`), take an independent copy (`{text}.clone()`), or exchange \
                 two elements with `swap`"
            )
        } else {
            format!(
                "error[E_INDEX_MOVE_NON_COPY]: cannot move `{text}` out of an index: it \
                 evaluates to a `ref {shown}`, and `{shown}` is not `Copy`. Borrow it \
                 (`ref {text}`), or exchange two elements with `swap`. (No `.clone()` is \
                 offered: `{shown}` does not have one.)"
            )
        };
        if has_clone {
            // Behaviour-PRESERVING migration: reading an element already
            // cloned, so appending `.clone()` leaves the program's meaning
            // exactly as it is today and only makes the cost visible. That is
            // what lets `karac fix` mechanically migrate existing code.
            self.type_error_with_fix_it(
                message,
                value.span,
                TypeErrorKind::IndexMoveNonCopy,
                crate::typechecker::FixIt {
                    span: Span {
                        offset: value.span.offset + value.span.length,
                        length: 0,
                        line: value.span.line,
                        column: value.span.column,
                    },
                    replacement: ".clone()".to_string(),
                },
            );
        } else if let Some(fix) = self
            .cli_lint_overrides
            .strict_core
            .then(|| self.copy_derive_fix(ty))
            .flatten()
        {
            // v2 core: derive the trait first; the next `karac fix` pass
            // writes the `.clone()` (or none, for a `Copy` derive). The
            // message says so rather than that no copy is offered
            // (B-2026-10-24-18).
            let message = format!(
                "error[E_INDEX_MOVE_NON_COPY]: cannot move `{text}` out of an index: it \
                 evaluates to a `ref {shown}`, and `{shown}` is not `Copy`. Borrow it \
                 (`ref {text}`), or exchange two elements with `swap`. (`{shown}` has no \
                 `.clone()` yet: the fix derives one, so that a copy can be taken.)"
            );
            self.type_error_with_fix_it(message, value.span, TypeErrorKind::IndexMoveNonCopy, fix);
        } else {
            self.type_error(message, value.span, TypeErrorKind::IndexMoveNonCopy);
        }
    }

    /// core-semantics.md §5.1 (B-2026-10-15-14): a `let` annotation states
    /// the type and never creates the borrow. `let p: mut ref P = w.p;` would
    /// move `w.p`; the fix writes the operator, `mut ref w.p`.
    /// design.md § Slices: "`let` and assignment do not convert" a
    /// `Vec[T]` or `Array[T, N]` to a `Slice[T]`; that happens only at a
    /// call boundary. `types_compatible` accepts the pair for the call
    /// case, so a `let w: Slice[i64] = v;` cleared check and stopped in
    /// MIR (B-2026-11-04-59). The fix names the view: `v.as_slice()`.
    fn reject_slice_conversion(&mut self, value: &Expr, declared: &Type, site: &str) {
        let Type::Slice { mutable, .. } = declared else {
            return;
        };
        let Some(found) = self
            .expr_types
            .get(&SpanKey::from_span(&value.span))
            .cloned()
        else {
            return;
        };
        let mut have = &found;
        while let Type::Ref(inner) | Type::MutRef(inner) = have {
            have = inner.as_ref();
        }
        let collection = match have {
            Type::Named { name, args } if name == "Vec" && args.len() == 1 => "Vec",
            Type::Array { .. } => "Array",
            _ => return,
        };
        let method = if *mutable { "as_slice_mut" } else { "as_slice" };
        let msg = format!(
            "{site} does not convert a `{}` to `{}` (design.md § Slices: a `{collection}` \
             becomes a slice only at a call boundary); name the view with `.{method}()`",
            type_display(have),
            type_display(declared),
        );
        let place = matches!(
            value.kind,
            ExprKind::Identifier(_) | ExprKind::FieldAccess { .. } | ExprKind::MethodCall { .. }
        );
        if place {
            let text = crate::formatter::render_expr(value);
            self.type_error_with_fix_it(
                msg,
                value.span,
                TypeErrorKind::TypeMismatch,
                super::FixIt {
                    span: value.span,
                    replacement: format!("{text}.{method}()"),
                },
            );
        } else {
            self.type_error(msg, value.span, TypeErrorKind::TypeMismatch);
        }
    }

    /// `value` is a field or tuple projection (or the name itself) of a
    /// binding typed `ref T`: `h.pe` with `h: ref H`.
    fn projection_of_a_ref_binding(&self, value: &Expr) -> bool {
        let mut root = value;
        while let ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } =
            &root.kind
        {
            root = object;
        }
        matches!(&root.kind, ExprKind::Identifier(n)
            if matches!(self.local_scope.lookup(n), Some(Type::Ref(_))))
    }

    fn reject_borrow_by_annotation(&mut self, value: &Expr, declared: &Type) {
        if !(self.cli_lint_overrides.strict_core || self.library_methods_from_source)
            || !super::expr_ops::is_named_place_projection(value)
        {
            return;
        }
        let op = match declared {
            Type::MutRef(_) => "mut ref",
            Type::Ref(_) => "ref",
            _ => return,
        };
        // A place that already holds a reference is copied, not borrowed.
        if matches!(
            self.node_types.get(&value.id),
            Some((Type::Ref(_) | Type::MutRef(_), _))
        ) {
            return;
        }
        // So is a view (core-semantics.md §5.1): a binding a pattern took
        // apart from a borrowed place, `let (r, k) = h.pe` with `h` a bare
        // parameter, is a `ref` whose type reads as the element's, and
        // `let m: ref R = r` copies it (B-2026-11-20-67).
        if op == "ref" {
            if let ExprKind::Identifier(name) = &value.kind {
                if self.local_scope.is_view(name) || self.local_scope.is_borrowed_part(name) {
                    return;
                }
            }
        }
        self.type_error_with_fix_it(
            format!(
                "a type annotation does not borrow: this `let` would move the place \
                 (core-semantics.md §5.1). Borrow it by writing `{op}` before the place"
            ),
            value.span,
            TypeErrorKind::TypeMismatch,
            FixIt {
                span: Span {
                    length: 0,
                    ..value.span
                },
                replacement: format!("{op} "),
            },
        );
    }

    fn check_stmt_inner(&mut self, stmt: &Stmt) -> Type {
        if let StmtKind::Expr(expr) = &stmt.kind {
            return self.infer_expr(expr);
        }
        match &stmt.kind {
            StmtKind::MultiAssign { .. } => unreachable!(
                "StmtKind::MultiAssign is removed by the desugar pass before reaching this phase"
            ),
            StmtKind::Let {
                is_mut,
                pattern,
                ty,
                value,
            } => {
                if ty.is_none() && matches!(value.kind, ExprKind::Cast { .. }) {
                    self.usize_let_cast_spans.insert(value.span.offset);
                    self.usize_cast_lets.push(value.clone());
                }
                // `let g: MutFn() = ...`: E0235 names the slot as written
                // (B-2026-11-27-69).
                if let Some(t) = ty {
                    if matches!(t.kind, TypeKind::FnType { is_once: false, .. })
                        && self
                            .program
                            .mut_fn_types
                            .contains(&SpanKey::from_span(&t.span))
                    {
                        self.mut_fn_slot_args
                            .insert(SpanKey::from_span(&value.span));
                    }
                }
                if ty.is_none()
                    && matches!(
                        value.kind,
                        ExprKind::PrefixCollectionLiteral { .. } | ExprKind::RepeatLiteral { .. }
                    )
                {
                    self.prefix_let_sites.insert(
                        SpanKey::from_span(&value.span),
                        pattern.span.offset + pattern.span.length,
                    );
                }
                if matches!(pattern.kind, PatternKind::Binding(_)) {
                    self.let_binding_ends.insert(
                        SpanKey::from_span(&pattern.span),
                        ty.is_none()
                            .then_some(pattern.span.offset + pattern.span.length),
                    );
                }
                if ty.is_none()
                    && !*is_mut
                    && matches!(value.kind, ExprKind::Tuple(_))
                    && matches!(pattern.kind, PatternKind::Binding(_))
                {
                    self.tuple_let_sites.insert(pattern.span.offset, value.span);
                }
                // `let (end, tip) = (r[1] as usize, r[2] as i64);`: each
                // cast the tuple binds by name is one such `let` (kata 2008).
                if let (None, ExprKind::Tuple(parts), PatternKind::Tuple(names)) =
                    (ty, &value.kind, &pattern.kind)
                {
                    if parts.len() == names.len() {
                        for (part, name) in parts.iter().zip(names) {
                            if matches!(part.kind, ExprKind::Cast { .. })
                                && matches!(name.kind, PatternKind::Binding(_))
                            {
                                self.usize_let_cast_spans.insert(part.span.offset);
                                self.usize_cast_lets.push(part.clone());
                            }
                        }
                    }
                }
                // B-2026-11-14-23: `let (a, b) = if c { (s.x, o.x) } else
                // { (o.x, s.x) };` over borrowed places: a slot whose binding
                // is only read is fixed by borrowing each place it takes
                // (`(ref s.x, ref o.x)`), not by copying it with `.clone()`.
                if self.cli_lint_overrides.strict_core && ty.is_none() && !*is_mut {
                    self.note_tuple_let_ref_slots(pattern, value);
                }
                // `let g = freeze root;` binds a `frozen` handle, which may
                // enter a `par` branch (core §11.3; B-2026-10-19-46).
                if self
                    .program
                    .freeze_spans
                    .contains(&crate::resolver::SpanKey::from_span(&value.span))
                {
                    self.current_fn_frozen_lets.extend(pattern.binding_names());
                }
                // `let next = (0..16).find(|v| ..).unwrap();`: a binding
                // whose value's items come from literal ranges carries them
                // to its uses, where a narrowing refusal offers the ranges'
                // suffix (kata 1720, B-2026-11-20-46). A later `let` of the name
                // drops them.
                {
                    let names = pattern.binding_names();
                    self.range_let_sources.retain(|(n, _)| !names.contains(n));
                    if let (None, PatternKind::Binding(name)) = (ty, &pattern.kind) {
                        if let Some(s) = self.range_literal_sources(value, &mut Vec::new()) {
                            if !s.is_empty() {
                                self.range_let_sources.push((name.clone(), s));
                            }
                        }
                    }
                }
                match (&pattern.kind, &value.kind) {
                    (PatternKind::Binding(name), ExprKind::Closure { .. }) => {
                        self.current_fn_closure_lets.insert(name.clone());
                    }
                    _ => {
                        for n in pattern.binding_names() {
                            self.current_fn_closure_lets.remove(&n);
                        }
                    }
                }
                {
                    let at = match (ty, &value.kind) {
                        (Some(t), _) => self.fn_marker_point(t),
                        (None, ExprKind::Call { callee, .. }) => match &callee.kind {
                            ExprKind::Identifier(n) => {
                                self.program.items.iter().find_map(|it| match it {
                                    // Marking the callee's return type checks
                                    // what it returns: a value that cannot
                                    // cross tasks makes the fix a new error
                                    // (B-2026-11-16-292), so offer it only
                                    // when every returned value can.
                                    Item::Function(g) if &g.name == n => g
                                        .return_type
                                        .as_ref()
                                        .and_then(|r| self.fn_marker_point(r))
                                        .filter(|_| self.returned_values_cross_task(g)),
                                    _ => None,
                                })
                            }
                            _ => None,
                        },
                        _ => None,
                    };
                    for n in pattern.binding_names() {
                        match at {
                            Some(at) => {
                                self.current_fn_fn_markers.insert(n, at);
                            }
                            None => {
                                self.current_fn_fn_markers.remove(&n);
                            }
                        }
                    }
                }
                let mut expected_ty = if let Some(ty_expr) = ty {
                    // Lower with the enclosing fn's DIM params in scope so a
                    // shape param `let p: Tensor[f32, [D]]` resolves `D`; type
                    // params stay `Named` (B-2026-07-13-5 leg B).
                    let scope = self.current_body_dim_scope.clone();
                    let declared = self.lower_body_type_expr(ty_expr, &scope);
                    self.check_expr(value, &declared);
                    self.reject_slice_conversion(value, &declared, "`let`");
                    self.reject_borrow_by_annotation(value, &declared);
                    self.check_core_collect_into(value, &declared);
                    self.record_declared_type_for_polymorphic_rhs(value, &declared);
                    declared
                } else {
                    // A literal stays open for a later use to fix
                    // (B-2026-11-07-3), and so does the element literal of
                    // `[0; 26]` or `Vec.filled(n, 0)` (B-2026-11-08-57).
                    let saved_collection = self.open_collection_let.replace(value.id);
                    let inferred = self.infer_expr_open(value);
                    self.open_collection_let = saved_collection;
                    // design.md § Collection literals: an empty literal takes
                    // its element type from the expected type, and an
                    // unannotated `let` gives none. `let w = [];` typed as
                    // `Vec[Error]` and MIR refused it as "a type that failed
                    // to check is not lowered yet" (B-2026-11-04-44).
                    if matches!(&value.kind, ExprKind::ArrayLiteral(items) if items.is_empty()) {
                        self.report_empty_list_literal(&value.span);
                    } else {
                        self.report_unsolved_nested_empty_lists(value);
                    }
                    let inferred = self.open_unsolved_let_params(inferred, value);
                    self.check_unsolved_type_param(&inferred, &value.span);
                    self.record_uninferrable_binding_origin(pattern, &inferred, value);
                    // `let f = sq;` / `let g = i64.abs;`: a named function or
                    // a method path has an empty environment, in sight as a
                    // closure literal's is (core semantics §6.3,
                    // B-2026-11-25-43). An annotation (`let f: Fn(..) = sq;`)
                    // erases it, so only the unannotated form is in sight.
                    if let PatternKind::Binding(name) = &pattern.kind {
                        if self
                            .fn_item_spans
                            .contains(&crate::resolver::SpanKey::from_span(&value.span))
                        {
                            self.current_fn_closure_lets.insert(name.clone());
                        }
                    }
                    inferred
                };
                // core §5.10: `let mut t = since` with `since: ref i64` keeps a
                // counter, not a reference: a `mut` binding of a reference to a
                // `Copy` value reads the value, as `let mut t: i64 = since`
                // would, so `t = t + 1` assigns an `i64` (B-2026-10-15-22).
                // A borrow written with its operator is kept as a borrow:
                // `let mut r = mut ref a;` lets `r` be rebound, and `r += 1`
                // still writes `a` (§5.1; B-2026-10-19-29).
                let mut entry_copy = false;
                let borrow_op = matches!(
                    value.kind,
                    ExprKind::Unary {
                        op: UnaryOp::Ref | UnaryOp::MutRef,
                        ..
                    }
                );
                if *is_mut
                    && ty.is_none()
                    && !borrow_op
                    && (self.cli_lint_overrides.strict_core || self.library_methods_from_source)
                    && matches!(pattern.kind, PatternKind::Binding(_))
                {
                    if let Type::Ref(inner) | Type::MutRef(inner) = &expected_ty {
                        if !matches!(**inner, Type::TypeParam(_) | Type::Error)
                            && self.is_copy_type_during_check(inner)
                        {
                            // B-2026-12-24-8: only the resolved builtin
                            // entry shape warns — initializer inferred
                            // `mut ref` to a `Copy` value, so this
                            // binding really copies.
                            if matches!(expected_ty, Type::MutRef(_)) {
                                if let ExprKind::MethodCall { object, method, .. } = &value.kind {
                                    let builtin_entry =
                                        matches!(
                                            self.expr_types
                                                .get(&SpanKey::from_span(&object.span)),
                                            Some(Type::Named { name, .. }) if name == "Entry"
                                        ) && !self.env.structs.contains_key("Entry")
                                            && !self.env.user_type_decl_spans.contains_key("Entry");
                                    if builtin_entry
                                        && (method == "or_insert" || method == "or_insert_with")
                                    {
                                        if let PatternKind::Binding(name) = &pattern.kind {
                                            entry_copy = true;
                                            self.type_lint_warning(
                                                format!(
                                                    "`let mut {name} = ...{method}(...)` copies the value out of the `mut ref` it gives, so writes to `{name}` never reach the map; write `let {name} = ...; *{name} += 1`, or annotate `let mut {name}: mut ref T`"
                                                ),
                                                value.span,
                                                TypeErrorKind::StyleLint,
                                                "entry_copy_let_mut",
                                            );
                                        }
                                    }
                                }
                            }
                            expected_ty = (**inner).clone();
                        }
                    }
                }
                // The same read for each element of a tuple literal bound by
                // a tuple pattern: `let mut (at, n) = (i, 0)` with `i: ref
                // i64` keeps two counters, as `let mut at = i` keeps one. An
                // element written with a borrow operator stays a borrow
                // (kata 2519).
                if *is_mut
                    && ty.is_none()
                    && (self.cli_lint_overrides.strict_core || self.library_methods_from_source)
                    && matches!(pattern.kind, PatternKind::Tuple(_))
                {
                    if let ExprKind::Tuple(items) = &value.kind {
                        let resolved = resolve_type_var_top(&expected_ty, &self.env.substitutions);
                        if let Type::Tuple(elems) = &resolved {
                            if elems.len() == items.len() {
                                let mut changed = false;
                                let mut read = Vec::with_capacity(elems.len());
                                for (t, e) in elems.iter().zip(items.iter()) {
                                    let explicit = matches!(
                                        e.kind,
                                        ExprKind::Unary {
                                            op: UnaryOp::Ref | UnaryOp::MutRef,
                                            ..
                                        }
                                    );
                                    match t {
                                        Type::Ref(inner) | Type::MutRef(inner)
                                            if !explicit
                                                && !matches!(
                                                    **inner,
                                                    Type::TypeParam(_) | Type::Error
                                                )
                                                && self.is_copy_type_during_check(inner) =>
                                        {
                                            changed = true;
                                            read.push((**inner).clone());
                                        }
                                        t => read.push(t.clone()),
                                    }
                                }
                                if changed {
                                    let read = Type::Tuple(read);
                                    self.record_expr_type(&value.span, &read);
                                    self.record_node_type(value.id, &read);
                                    expected_ty = read;
                                }
                            }
                        }
                    }
                }
                if let PatternKind::Binding(name) = &pattern.kind {
                    if ty.is_none() {
                        self.untyped_let_names
                            .insert(SpanKey::from_span(&value.span), pattern.span);
                        self.note_iter_let(name, pattern.span, &value.span, &expected_ty);
                        self.note_str_lit_let(name, pattern.span, value, &expected_ty);
                        self.note_list_lit_let(name, pattern.span, value);
                        self.note_open_collection_let(name, pattern.span, value);
                        if *is_mut {
                            // A list that grows may take a `String`.
                            self.str_list_lets.remove(name.as_str());
                        }
                        self.note_literal_let(name, pattern.span, value, &expected_ty);
                        self.note_closure_tail_let(name, value);
                        self.note_read_only_slice_let(name, value, &expected_ty);
                    } else {
                        self.read_only_slice_lets.remove(name.as_str());
                        self.iter_lets.remove(name.as_str());
                        self.str_lit_lets.remove(name.as_str());
                        self.list_lit_lets.remove(name.as_str());
                        self.open_collection_lets.remove(name.as_str());
                        self.str_list_lets.remove(name.as_str());
                        self.literal_lets.remove(name.as_str());
                        self.literal_tuple_pushes.remove(name.as_str());
                        self.literal_tuple_sources.remove(name.as_str());
                        self.closure_tail_lets.remove(name.as_str());
                        self.literal_tuple_lets.remove(name.as_str());
                    }
                } else if let PatternKind::Tuple(pats) = &pattern.kind {
                    if ty.is_none() {
                        self.note_literal_tuple_let(pattern, value, &expected_ty);
                    } else {
                        for p in pats {
                            if let PatternKind::Binding(name) = &p.kind {
                                self.literal_lets.remove(name.as_str());
                            }
                        }
                    }
                }
                // design.md § "The index operator (`expr[i]`)" — a `let`
                // initializer is the canonical value position, so a non-`Copy`
                // element read here is rejected (B-2026-08-26-21).
                self.reject_index_move_non_copy(value, &expected_ty);
                self.reject_deref_move_of_lent_item(value);
                // `let o: Option[ref T] = Some(a);` lends `a` to the slot
                // inside (B-2026-11-22-49).
                self.note_parts_lent_into_ref_slots(value, &expected_ty, false);
                // v2 core §3.7: a branch yielding a reference where the `let`
                // keeps an owned value would move out of the borrow.
                if self.cli_lint_overrides.strict_core
                    && !self.core_is_view(&expected_ty)
                    && matches!(
                        value.kind,
                        ExprKind::If { .. } | ExprKind::Match { .. } | ExprKind::Block(_)
                    )
                {
                    self.core_check_ref_tails(value);
                }
                self.core_reject_ref_pattern_into_temp(pattern, value);
                // v2 core §5.5: a `let` that keeps a reference to a temporary.
                if self.cli_lint_overrides.strict_core && self.core_is_view(&expected_ty) {
                    // An owned call result lent to the binding is the
                    // temporary itself: there is no lifetime extension
                    // (§5.5, B-2026-10-22-29).
                    let owned_call = matches!(
                        value.kind,
                        ExprKind::Call { .. } | ExprKind::MethodCall { .. }
                    ) && self.core_node_is_view(value) == Some(false);
                    let temp = if owned_call {
                        Some(value.span)
                    } else {
                        self.core_view_temp_origin(value)
                    };
                    // A value already refused inside (an unknown method in
                    // its chain) has no known type to borrow from, so it is
                    // not reported again (B-2026-11-10-48).
                    let refused_inside = self.errors.iter().any(|e| {
                        e.span.offset >= value.span.offset
                            && e.span.offset + e.span.length
                                <= value.span.offset + value.span.length
                    });
                    if let Some(temp) = temp.filter(|_| !refused_inside) {
                        let message = "a reference to a temporary outlives its statement \
                             (core-semantics.md §5.5): the value this `let` keeps \
                             borrows from a temporary that is dropped at the `;`. Bind \
                             the temporary to a variable first"
                            .to_string();
                        match string_new_default(value).filter(|s| s.offset == temp.offset) {
                            // B-2026-10-15-16: `unwrap_or(String.new())` is the
                            // `unwrap_or_default` reflex; `""` is static.
                            Some(whole) => self.type_error_with_fix_it(
                                message
                                    + ", or write `\"\"` for the empty default, which \
                                       is static (§5.1)",
                                temp,
                                TypeErrorKind::TypeMismatch,
                                FixIt {
                                    span: whole,
                                    replacement: "\"\"".to_string(),
                                },
                            ),
                            None => match self.core_temp_view_fix(value, &temp, &expected_ty) {
                                Some((note, fix)) => self.type_error_with_fix_it(
                                    message + note,
                                    temp,
                                    TypeErrorKind::TypeMismatch,
                                    fix,
                                ),
                                None => {
                                    let fix = self.core_bind_temp_first_fix(pattern, value, &temp);
                                    self.type_error(message, temp, TypeErrorKind::TypeMismatch);
                                    if let Some(edits) = fix {
                                        self.error_fix_diffs
                                            .insert(SpanKey::from_span(&temp), edits);
                                    }
                                }
                            },
                        }
                    }
                }
                // B-2026-09-01-4 — its sibling one level up: the same read
                // through a BORROW rather than through a container index.
                // v2 core §4.6: destructuring a borrowed place moves nothing
                // (its bindings are `ref`s), so under the strict commands only
                // a plain binding of the whole value is a move.
                // §1.1: `ref T` is Copy, so `let u = x;` with `x` a `ref`
                // (view) binding copies the reference and `u` is a `ref` too;
                // only an owned annotation makes it a move.
                // The MIR pipeline binds it the same way, so it reads it as
                // a copy of the reference too (B-2026-10-20-24's `ref` arm
                // bindings are views there).
                // §4.6 (B-2026-10-28-25): a `match`, `if` or block whose every
                // result that does not diverge is a reference is a reference,
                // so `let r = match rx { Some(ref r) => r, None => return };`
                // copies it, and its results moved out of nothing.
                let ref_valued = (self.cli_lint_overrides.strict_core
                    || self.library_methods_from_source)
                    && ty.is_none()
                    && matches!(pattern.kind, PatternKind::Binding(_))
                    && matches!(
                        value.kind,
                        ExprKind::Block(_)
                            | ExprKind::If { .. }
                            | ExprKind::IfLet { .. }
                            | ExprKind::Match { .. }
                    )
                    && !self.is_copy_type_during_check(&expected_ty)
                    && self.core_ref_valued(value) == Some(true);
                if ref_valued {
                    let mut spans = Vec::new();
                    self.core_ref_result_spans(value, &mut spans);
                    self.errors.retain(|e| {
                        e.lint_name.as_deref() != Some("borrow_projection_copy")
                            || !spans.contains(&e.span)
                    });
                }
                let ref_copy = (self.cli_lint_overrides.strict_core
                    || self.library_methods_from_source)
                    && ty.is_none()
                    && matches!(pattern.kind, PatternKind::Binding(_))
                    && (matches!(&value.kind, ExprKind::Identifier(n) if self.local_scope.is_view(n))
                        // `let b = self;` over a borrowed receiver copies the
                        // reference (§4.6; B-2026-10-22-33).
                        || (self.cli_lint_overrides.strict_core
                            && matches!(value.kind, ExprKind::SelfValue)
                            && self.current_fn_ref_params.contains("self"))
                        || self.core_map_get_view(value, true)
                        || self.core_map_get_view(value, false)
                        || ref_valued);
                if (!self.cli_lint_overrides.strict_core
                    || matches!(pattern.kind, PatternKind::Binding(_)))
                    && !ref_copy
                {
                    self.core_let_ref_fix = self.cli_lint_overrides.strict_core
                        && ty.is_none()
                        && !matches!(value.kind, ExprKind::Identifier(_))
                        && super::expr_ops::is_named_place_projection(value);
                    // Kata 2121: an immutable `let` may take the borrow
                    // rather than the copy when its binding is only read.
                    self.core_let_ref_name = match &pattern.kind {
                        PatternKind::Binding(n) if self.core_let_ref_fix && !*is_mut => {
                            Some(n.clone())
                        }
                        _ => None,
                    };
                    self.warn_borrow_projection_copy(value, &expected_ty);
                    self.core_let_ref_fix = false;
                    self.core_let_ref_name = None;
                }
                self.warn_partial_move_of_drop_struct(value, &expected_ty);
                // B-2026-09-04-15 — the RC-owner spelling of the same shape.
                self.reject_shared_field_move(value, &expected_ty);
                // B-2026-07-31-20 — record the result type of a
                // `with_provider[R](p, || ...)` RHS for codegen's Let arm
                // (read as an implicit binding annotation). The intercept in
                // `infer_call` already records every CONCRETELY-typed wp
                // call; this Let-site recording additionally covers the
                // ANNOTATED path (`let s: T = wp(...)` runs check_expr, not
                // the concrete-commit branch) and keys on the same span.
                if Self::is_with_provider_call_shape(value)
                    && expected_ty != Type::Error
                    && expected_ty != Type::Never
                {
                    self.wp_result_types.insert(
                        SpanKey::from_span(&value.span),
                        Self::type_to_type_expr(&expected_ty),
                    );
                }
                // Per design.md: `let PAT = expr;` requires `PAT` to be
                // irrefutable (the binding has no else-arm; a missed
                // pattern would have nowhere to dispatch). Refutable
                // patterns must use `let ... else { … }` (which has its
                // own check at `StmtKind::LetElse`) or `if let` /
                // `while let`. The check inherits through `@` bindings
                // — `let x @ Option.Some(y) = opt` is rejected because
                // the inner `Option.Some(y)` is refutable.
                // A tuple pattern over a value that is no tuple is a type
                // mismatch, reported as one; it is not also refutable.
                // Nor is one of the wrong arity, `a, b = (1, 2, 3)`
                // (B-2026-11-16-307).
                let tuple_mismatch = match (&pattern.kind, &expected_ty) {
                    (PatternKind::Tuple(ps), Type::Tuple(ts)) => ps.len() != ts.len(),
                    (PatternKind::Tuple(_), Type::Error | Type::TypeVar(_)) => false,
                    (PatternKind::Tuple(_), _) => true,
                    _ => false,
                };
                if !tuple_mismatch
                    && !self.holds_struct_spelled_as_tuple(pattern)
                    && !self.is_irrefutable_pattern(pattern, &expected_ty)
                {
                    self.type_error(
                        "refutable pattern in `let` binding; use `let ... else { ... }`, \
                         `if let`, or `match` for patterns that may not match"
                            .to_string(),
                        pattern.span,
                        TypeErrorKind::RefutablePattern,
                    );
                }
                // v2 core §4.6: destructuring a borrowed place (a view, a
                // place reached through a reference or a `shared` handle, or a
                // `shared` value itself) moves nothing; every binding is a
                // `ref` into it.
                let borrowed_destructure = self.cli_lint_overrides.strict_core
                    && !matches!(pattern.kind, PatternKind::Binding(_))
                    && (self.scrutinee_core_borrowed(value)
                        || self.expr_is_shared_handle(value)
                        || matches!(&pattern.kind, PatternKind::Struct { path, .. }
                            if path.last().is_some_and(|n| self.name_is_shared_decl(n))));
                let prev_core = std::mem::replace(
                    &mut self.current_scrutinee_core_borrowed,
                    borrowed_destructure,
                );
                // The parameter `value` is bound out of, read before the
                // pattern's bindings can shadow it (`let mut node = node;`).
                let d5_root = self.d5_param_root_for_let(value);
                // `let job = ref o.job;` out of a bare `o`: giving `job` away
                // takes `o` `own` and drops this `ref` (B-2026-11-16-206).
                if let PatternKind::Binding(n) = &pattern.kind {
                    match (&value.kind, &d5_root) {
                        (
                            ExprKind::Unary {
                                op: UnaryOp::Ref,
                                operand,
                            },
                            Some(_),
                        ) if operand.span.offset > value.span.offset => {
                            self.d5_ref_lets.insert(
                                n.clone(),
                                Span {
                                    length: operand.span.offset - value.span.offset,
                                    ..value.span
                                },
                            );
                        }
                        _ => {
                            self.d5_ref_lets.remove(n);
                        }
                    }
                    // `let g = || w;` over a bare `w`: the closure hands back
                    // `w`'s borrow, so giving `g()` away takes `w` `own`
                    // (B-2026-11-16-207).
                    match self.closure_returning_d5_param(value) {
                        Some(p) => {
                            self.d5_closure_returns.insert(n.clone(), p);
                        }
                        None => {
                            self.d5_closure_returns.remove(n);
                        }
                    }
                }
                // B-2026-12-30-6: a name bound to a proven path
                // (`let base = env.temp_dir();`) keeps that provenance
                // for a later `base.join(x)`; read it before the binding
                // can shadow the name it came from.
                let path_proven_init = self.path_proven_expr(value);
                // An annotated mutable borrow (`let r: mut ref String
                // = p;`) aliases the proven name just as `mut ref p`
                // does; writes through `r` end `p`'s provenance.
                if matches!(expected_ty, Type::MutRef(_)) {
                    if let ExprKind::Identifier(n) = &value.kind {
                        self.local_scope.unmark_path_proven(n);
                    }
                }
                self.bind_pattern_types(pattern, &expected_ty);
                if entry_copy {
                    if let PatternKind::Binding(name) = &pattern.kind {
                        self.local_scope.mark_entry_copy(name);
                    }
                }
                // A borrowed binding is never itself proven: the owner
                // may store a separator through the other name.
                if path_proven_init && !matches!(expected_ty, Type::Ref(_) | Type::MutRef(_)) {
                    if let PatternKind::Binding(n) = &pattern.kind {
                        self.local_scope.mark_path_proven(n);
                    }
                }
                self.current_scrutinee_core_borrowed = prev_core;
                if matches!(pattern.kind, PatternKind::Binding(_))
                    && !matches!(expected_ty, Type::Ref(_) | Type::MutRef(_))
                    && Self::is_fresh_owned_value(value)
                    && !self.lib_unwrapped_clone_view(value)
                {
                    self.owned_let_bindings
                        .insert(SpanKey::from_span(&pattern.span));
                }
                if self.cli_lint_overrides.strict_core
                    && matches!(pattern.kind, PatternKind::Binding(_))
                    && matches!(&value.kind, ExprKind::Identifier(n) if self.local_scope.is_view(n))
                    && !matches!(expected_ty, Type::Ref(_) | Type::MutRef(_))
                    && !self.is_copy_type_during_check(&expected_ty)
                {
                    self.view_let_bindings
                        .insert(SpanKey::from_span(&pattern.span));
                }
                // §4.6: `let mut next = team;` over a bare `for` element is a
                // view of the same element, so a move of `next` is fixed by
                // the loop's `.into_iter()` as a move of `team` is.
                if self.cli_lint_overrides.strict_core {
                    if let PatternKind::Binding(n) = &pattern.kind {
                        let view = matches!(
                            &value.kind,
                            ExprKind::Identifier(v) if self.local_scope.is_view(v)
                        ) || self
                            .view_let_bindings
                            .contains(&SpanKey::from_span(&pattern.span));
                        let inherited = view.then(|| self.core_for_into_iter_fix(value)).flatten();
                        if view && *is_mut {
                            let end = Span {
                                offset: value.span.offset + value.span.length,
                                length: 0,
                                ..value.span
                            };
                            let depth = self.local_scope.depth();
                            self.core_let_mut_views.insert(n.clone(), (end, depth));
                        } else {
                            self.core_let_mut_views.remove(n);
                        }
                        self.core_for_into_iter_aliases.remove(n);
                        match inherited {
                            Some(at) => {
                                let depth = self.local_scope.depth();
                                self.core_for_into_iter.insert(n.clone(), (at, depth));
                                self.core_for_into_iter_aliases.insert(n.clone());
                            }
                            None => {
                                self.core_for_into_iter.remove(n);
                            }
                        }
                    }
                }
                if borrowed_destructure {
                    for name in pattern.binding_names() {
                        self.local_scope.mark_view(&name);
                    }
                }
                // The MIR pipeline's typecheck marks no views, so it records
                // the names a pattern takes out of a place reached through a
                // `ref` (a bare parameter is one there) for
                // `reject_borrow_by_annotation` (B-2026-11-20-67).
                if !self.cli_lint_overrides.strict_core
                    && !matches!(pattern.kind, PatternKind::Binding(_))
                    && self.projection_of_a_ref_binding(value)
                {
                    for name in pattern.binding_names() {
                        self.local_scope.mark_borrowed_part(&name);
                    }
                }
                // B-2026-10-12-28: on the MIR pipeline a `SortedMap.floor` /
                // `ceiling` entry taken out with `.expect()` / `.unwrap()` is
                // the same clone view its `Some((k, v))` pattern binds, so
                // `*k` (and `*entry.0`) reads a `Copy` part of it.
                if self.lib_unwrapped_clone_view(value) {
                    for name in pattern.binding_names() {
                        let copy = self
                            .local_scope
                            .lookup(&name)
                            .is_some_and(|t| self.is_copy_type_during_check(t));
                        if copy {
                            self.local_scope.mark_view(&name);
                        }
                    }
                }
                // B-2026-10-13-6: `let mut it = c.iter();` keeps the view
                // its items are, for a later `it.next()`.
                if self.core_iter_call(value) {
                    if let PatternKind::Binding(n) = &pattern.kind {
                        self.local_scope.mark_lent_iter(n);
                    }
                }
                if ref_copy {
                    if let PatternKind::Binding(n) = &pattern.kind {
                        self.local_scope.mark_view(n);
                    }
                    self.core_ref_copy_spans
                        .insert(SpanKey::from_span(&value.span));
                    self.core_ref_copy_nodes.insert(value.id);
                }
                // The names this `let` binds as views of a place it does not
                // own, which their type (`R`) does not say: an editor shows
                // them `ref R` (B-2026-11-20-60).
                for name in pattern.binding_names() {
                    if self.local_scope.is_view(&name)
                        && !matches!(
                            self.local_scope.lookup(&name),
                            Some(Type::Ref(_) | Type::MutRef(_))
                        )
                    {
                        self.core_view_lets.push((pattern.span, name));
                    }
                }
                // B-2026-09-24-1 — a plain re-bind of a borrowed String
                // (`let t = r;` with `r: ref String`, a `Some(w)` payload, or
                // `let x = ref v[0]`) is `ref String`, which the `let`-route
                // recorder leaves unrecorded, so codegen registered no String
                // surface for `t` and `t.len()` found no dispatcher. Record
                // the peeled `String`, as the borrowed-tuple destructure above
                // does for its fields (B-2026-09-23-28); the alias's cleanup
                // is suppressed at codegen's Let arm via
                // `borrow_vec_typed_exprs`, which now admits `ref String`.
                // `mut ref String` is left out on purpose: a mutating method
                // through a bit-copied alias reallocates the owner's buffer
                // behind its header, so that spelling keeps its loud build
                // failure rather than becoming a double free.
                //
                // A bare-identifier initializer, or a field read (`let x =
                // p.source` over a field DECLARED `ref String`,
                // B-2026-09-24-8): those are the shapes the Let arm
                // borrow-elides. Codegen re-checks the field's declared type
                // before eliding, so a borrowed aggregate's OWNED field (the
                // B-2026-07-17-20 deep copy) keeps its own cleanup.
                if matches!(pattern.kind, PatternKind::Binding(_))
                    && matches!(
                        value.kind,
                        ExprKind::Identifier(_) | ExprKind::FieldAccess { .. }
                    )
                    && matches!(&expected_ty, Type::Ref(inner) if matches!(**inner, Type::Str))
                {
                    self.record_pattern_binding_surface_types(pattern, &expected_ty);
                }
                // `@`-bearing let patterns additionally route through
                // `check_pattern_against` (the `if let` / `let-else`
                // path): it owns the cannot-double-consume rule
                // (`let x @ Foo { a } = foo` is the let-form of the
                // match-arm conflict) and records the `Ref` borrow
                // modes codegen's ref-shims need for `let ref x @ …`.
                // Gated on `contains_at_binding` so ordinary lets keep
                // the `bind_pattern_types`-only path unchanged.
                if pattern.contains_at_binding() {
                    let (mode, dispatch_ty) = ScrutineeMode::classify(&expected_ty);
                    let dispatch_ty = dispatch_ty.clone();
                    // B-2026-09-16-24 — see `reject_partial_move_variant_pattern`.
                    let scrut_bp = self.projection_rooted_in_borrow(value);
                    let scrut_core = self.scrutinee_core_borrowed(value);
                    let scrut_ms = self.lib_mut_self_scrutinee(value);
                    let scrut_cv = self.lib_clone_view_scrutinee(value);
                    let prev_cv =
                        std::mem::replace(&mut self.current_scrutinee_clone_view, scrut_cv);
                    let prev_ms = std::mem::replace(&mut self.current_scrutinee_mut_self, scrut_ms);
                    let prev_core =
                        std::mem::replace(&mut self.current_scrutinee_core_borrowed, scrut_core);
                    let prev_bp =
                        std::mem::replace(&mut self.current_scrutinee_borrow_projection, scrut_bp);
                    self.check_scrutinee_pattern(pattern, &dispatch_ty, mode, value);
                    self.current_scrutinee_borrow_projection = prev_bp;
                    self.current_scrutinee_core_borrowed = prev_core;
                    self.current_scrutinee_mut_self = prev_ms;
                    self.current_scrutinee_clone_view = prev_cv;
                }
                self.mark_d5_parts_of(pattern, d5_root);
            }
            StmtKind::LetUninit {
                is_mut: _,
                name,
                name_span,
                ty,
            } => {
                let declared = self.lower_body_type_expr(ty, &[]);
                // Expose the declared type at the binding's name span so later
                // phases (ownership) can recover it without reaching into
                // `local_scope`. The Let arm above stores via bind_pattern_types;
                // LetUninit has no RHS so we record directly.
                self.expr_types
                    .insert(SpanKey::from_span(name_span), declared.clone());
                self.node_let_uninit_types.insert(stmt.id, declared.clone());
                self.local_scope.insert(name.clone(), declared);
            }
            StmtKind::LetElse {
                pattern,
                ty,
                value,
                else_block,
            } => {
                let expected_ty = if let Some(ty_expr) = ty {
                    // Lower with the enclosing fn's DIM params in scope so a
                    // shape param `let p: Tensor[f32, [D]]` resolves `D`; type
                    // params stay `Named` (B-2026-07-13-5 leg B).
                    let scope = self.current_body_dim_scope.clone();
                    let declared = self.lower_body_type_expr(ty_expr, &scope);
                    self.check_expr(value, &declared);
                    self.reject_slice_conversion(value, &declared, "`let`");
                    declared
                } else {
                    let inferred = self.infer_expr(value);
                    // design.md § Collection literals: an empty literal takes
                    // its element type from the expected type, and an
                    // unannotated `let` gives none. `let w = [];` typed as
                    // `Vec[Error]` and MIR refused it as "a type that failed
                    // to check is not lowered yet" (B-2026-11-04-44).
                    if matches!(&value.kind, ExprKind::ArrayLiteral(items) if items.is_empty()) {
                        self.report_empty_list_literal(&value.span);
                    } else {
                        self.report_unsolved_nested_empty_lists(value);
                    }
                    self.check_unsolved_type_param(&inferred, &value.span);
                    self.record_uninferrable_binding_origin(pattern, &inferred, value);
                    inferred
                };
                // B-2026-09-06-14 — the `let … else` spelling of the read the
                // plain `let` warns about (W0299): its bindings own a copy taken
                // off the borrow exactly as `let e = h.e`'s binding does.
                self.warn_scrutinee_projection_copy(value, &expected_ty);
                self.core_reject_ref_pattern_into_temp(pattern, value);
                // The else block runs on the NON-matching edge, so the
                // pattern's bindings are NOT in scope there — infer it first,
                // before binding the pattern. It must diverge.
                let else_ty = self.infer_block(else_block);
                if else_ty != Type::Never && else_ty != Type::Error {
                    self.type_error(
                        "let...else block must diverge (return, break, continue, or panic)"
                            .to_string(),
                        else_block.span,
                        TypeErrorKind::BranchTypeMismatch,
                    );
                }
                // Bind the pattern into the CURRENT scope (not a child scope) so
                // the bindings are live for the rest of the enclosing block.
                // Route through `check_pattern_against` — the same path `if let`
                // uses — so a variant pattern (`Some(x)`) extracts the payload
                // type for `x` and records `pattern_binding_types` for codegen.
                // (`bind_pattern_types`, the prior call, binds variant payloads
                // to `Type::Error`, which left `x` untyped.)
                let (mode, dispatch_ty) = ScrutineeMode::classify(&expected_ty);
                let dispatch_ty = dispatch_ty.clone();
                // B-2026-09-16-24 — see `reject_partial_move_variant_pattern`.
                let scrut_bp = self.projection_rooted_in_borrow(value);
                let scrut_core = self.scrutinee_core_borrowed(value);
                let scrut_ms = self.lib_mut_self_scrutinee(value);
                let scrut_cv = self.lib_clone_view_scrutinee(value);
                let prev_cv = std::mem::replace(&mut self.current_scrutinee_clone_view, scrut_cv);
                let prev_ms = std::mem::replace(&mut self.current_scrutinee_mut_self, scrut_ms);
                let prev_core =
                    std::mem::replace(&mut self.current_scrutinee_core_borrowed, scrut_core);
                let prev_bp =
                    std::mem::replace(&mut self.current_scrutinee_borrow_projection, scrut_bp);
                self.check_scrutinee_pattern(pattern, &dispatch_ty, mode, value);
                self.warn_irrefutable_let(pattern, &dispatch_ty, super::patterns::LetForm::Else);
                self.current_scrutinee_borrow_projection = prev_bp;
                self.current_scrutinee_core_borrowed = prev_core;
                self.current_scrutinee_mut_self = prev_ms;
                self.current_scrutinee_clone_view = prev_cv;
            }
            StmtKind::Defer { body } => {
                let prev = self.in_defer;
                self.in_defer = true;
                self.infer_block(body);
                self.in_defer = prev;
                self.reject_cleanup_exits(body);
            }
            StmtKind::ErrDefer { binding, body } => {
                let prev = self.in_defer;
                self.in_defer = true;
                // design.md § `defer` and `errdefer`: "The binding `e` has the
                // type of the function's `Err` variant", and "`errdefer(e)` is
                // only valid in functions returning `Result[T, E]`".
                //
                // B-2026-08-23-19: this used to bind `Type::Error` — the
                // error-recovery type — with a note that `Result` was not yet
                // fully implemented. `Type::Error` is unconstrained, so it
                // satisfied every use: `f"{e}"` typechecked on an `E` with no
                // `Display` impl, `let n: i32 = e` typechecked on `E = String`
                // (a universal cast, the B-2026-08-23-16 shape), and
                // `errdefer(e)` was accepted in `Option`- and non-`Result`-
                // returning functions the spec forbids outright. It also left
                // codegen with no static type for the binding, which is why the
                // backends had to guess the payload from the `Err` aggregate's
                // raw words and why the span-keyed Display tables had no entry
                // for `e` (a struct/tuple/enum `f"{e}"` failed to lower).
                // Binding the real `E` closes all of it at the source.
                if let Some(name) = binding {
                    let bound_ty = match &self.current_return_type {
                        Some(Type::Named { name: n, args }) if n == "Result" && args.len() == 2 => {
                            args[1].clone()
                        }
                        _ => {
                            self.type_error(
                                "errdefer with a binding requires Result return type; \
                                 use errdefer { ... } for cleanup on None-propagation"
                                    .to_string(),
                                stmt.span,
                                TypeErrorKind::TypeMismatch,
                            );
                            Type::Error
                        }
                    };
                    self.local_scope.push();
                    self.local_scope.insert(name.clone(), bound_ty);
                }
                self.infer_block(body);
                if binding.is_some() {
                    self.local_scope.pop();
                }
                self.in_defer = prev;
                self.reject_cleanup_exits(body);
                // design.md §10 Rules: with no failure exit, an `errdefer`
                // never runs. A closure's own return type is not tracked
                // here, so one inside a closure is left alone.
                let fails = match &self.current_return_type {
                    Some(Type::Named { name, .. }) => name == "Result" || name == "Option",
                    Some(Type::Error) => true,
                    _ => false,
                };
                if !fails && self.closure_return_types.is_empty() {
                    self.type_lint_warning(
                        "this function cannot return an error, so the errdefer never runs\n\
                         help: use `defer` if the cleanup should always run"
                            .to_string(),
                        stmt.span,
                        TypeErrorKind::StyleLint,
                        "unreachable_errdefer",
                    );
                }
            }
            StmtKind::Assign { target, value } => {
                self.note_last_mut_write(target);
                self.note_str_lit_assign(target, value);
                self.note_literal_feeds(target, value);
                // B-2026-12-30-6: an assignment drops the target's path
                // provenance and never restores it. The checker walks
                // branches sequentially with no join, so marking here
                // would let the last-walked arm (`else { p =
                // path.join(..) }`) prove a name another arm stored a
                // separator in; only a `let` binding proves provenance.
                if let ExprKind::Identifier(t) = &target.kind {
                    self.local_scope.unmark_path_proven(t);
                }
                // design.md § "The index operator (`expr[i]`)" — the RHS of an
                // assignment is a value position exactly as a `let` initializer
                // is, so `v[i] = v[j]` falls to the same rule
                // (B-2026-08-26-21). `Index.index_set` takes `val: T` by value,
                // which a `ref T` cannot supply.
                let errors_before_rhs = self.errors.len();
                let rhs_ty = {
                    // A binding or an element read whose number no use has
                    // fixed yet stays open here, so the place it is stored
                    // into fixes it below, as a typed `let` does: `res = k`
                    // after `let k = t[1]` with `t = Vec.filled(n, 0)` and
                    // `res: i32` (kata 1139). So does arithmetic on one
                    // (`dist[r][c] = dist[i][j] + 1` over a `Vec.filled(n,
                    // -1)`, design.md §8 Literals, B-2026-11-21-201).
                    let rhs_ty = if matches!(
                        value.kind,
                        ExprKind::Identifier(_) | ExprKind::Index { .. } | ExprKind::Binary { .. }
                    ) {
                        self.infer_expr_open(value)
                    } else {
                        self.infer_expr(value)
                    };
                    self.reject_index_move_non_copy(value, &rhs_ty);
                    // B-2026-09-01-4 — sibling of the rule above, same
                    // value position. v2 core §1.1: assigning to a `ref`
                    // local copies a reference, so nothing moves out of the
                    // borrowed place on the right (B-2026-10-14-38).
                    let ref_target = self.cli_lint_overrides.strict_core
                        && matches!(&target.kind, ExprKind::Identifier(t)
                            if matches!(self.local_scope.lookup(t.as_str()), Some(Type::Ref(_))));
                    if !ref_target {
                        self.warn_borrow_projection_copy(value, &rhs_ty);
                    }
                    self.warn_partial_move_of_drop_struct(value, &rhs_ty);
                    // B-2026-09-04-15 — the RC-owner spelling of the same shape.
                    self.reject_shared_field_move(value, &rhs_ty);
                    rhs_ty
                };
                self.note_list_lit_assign(target, &rhs_ty);
                if let ExprKind::Identifier(t) = &target.kind {
                    self.open_collection_lets.remove(t.as_str());
                    self.str_list_lets.remove(t.as_str());
                }
                self.reject_owned_value_into_ref_local(target, value, &rhs_ty);
                self.reject_plain_assign_through_mut_ref(target, &rhs_ty);
                // Reject `*r = v` when `r: ref T` — shared borrow is read-only.
                if let ExprKind::Unary {
                    op: UnaryOp::Deref,
                    operand,
                } = &target.kind
                {
                    // Read open: the place may hold a number no use has fixed
                    // yet, which the value stored fixes (B-2026-11-16-230).
                    let ref_ty = self.infer_expr_open(operand);
                    if matches!(ref_ty, Type::Ref(_)) {
                        self.type_error(
                            "cannot assign through a shared reference ('ref T'); use 'mut ref T'"
                                .to_string(),
                            target.span,
                            TypeErrorKind::InvalidUnaryOp,
                        );
                    } else if let Type::MutRef(inner) = &ref_ty {
                        // design.md § dyn Trait: the new value may have
                        // another type and size than the one viewed.
                        if let Type::Dyn { trait_name, .. } = inner.as_ref() {
                            self.type_error(
                                format!(
                                    "error[E_DYN_REPLACE_THROUGH_VIEW]: a `mut ref dyn \
                                     {trait_name}` cannot replace the value it views, because \
                                     the new value may have another type and size (design.md \
                                     § dyn Trait). Assign the owned `dyn {trait_name}` itself, \
                                     which drops the old value first, or call a `mut ref self` \
                                     method through the view"
                                ),
                                target.span,
                                TypeErrorKind::InvalidUnaryOp,
                            );
                        }
                    }
                }
                // Slice 5 of design.md § Module-Level Bindings — reject
                // assignment to a module-level immutable `let`. The
                // ownership checker's local-binding mutability rule does
                // not cover module bindings; this check runs at the
                // typechecker layer so the error surfaces even if the
                // pipeline never reaches the ownership pass.
                self.check_module_binding_assignment(target);
                self.check_const_assignment(target);
                // Flag the immediate LHS as a place expression so the
                // union field-read gate (line 549 slice 2a) doesn't fire
                // on `u.field = ...`. `infer_field_access` captures this
                // on entry and resets to false for nested reads.
                let saved = self.assigning_lhs;
                self.assigning_lhs = true;
                let saved_entry_target = self
                    .entry_copy_write_target
                    .replace(SpanKey::from_span(&target.span));
                let saved_set = self.index_set_target.take();
                if matches!(&target.kind, ExprKind::Index { index, .. }
                    if !matches!(index.kind, ExprKind::Range { .. }))
                {
                    self.index_set_target = Some(SpanKey::from_span(&target.span));
                }
                // A binding whose literal no use has fixed yet is fixed by
                // the value assigned to it (`b = y` with `y: i32`; design.md
                // § Type inference, B-2026-11-07-57).
                let mut open_target = false;
                let target_ty = if matches!(target.kind, ExprKind::Identifier(_)) {
                    let t = self.infer_expr_open(target);
                    open_target = self.unbound_literal_var(&t).is_some();
                    self.fix_literal_from_assigned(target, &t, value)
                } else if self.index_set_target.is_some() {
                    // An element of an open fill (`Vec.filled(3, 0)`) is a
                    // slot of its literal's variable: the value stored into
                    // it joins that variable, as `t[1] += 4` does, and does
                    // not settle it at the default, so a later
                    // `let r: i32 = t[1]` still fixes it (design.md §8
                    // Literals, B-2026-11-12-12).
                    self.infer_expr_open(target)
                } else if matches!(
                    target.kind,
                    ExprKind::Unary {
                        op: UnaryOp::Deref,
                        ..
                    }
                ) {
                    // The place behind a `mut ref` whose number no use has
                    // fixed yet (`*count.entry(m).or_insert(0) = 1`) is
                    // fixed by the value stored as an open binding is (`b =
                    // y`), and a literal stored joins it, so a later use fixes
                    // both
                    // (kata 1178, B-2026-11-16-230).
                    let t = self.infer_expr_open(target);
                    self.fix_literal_from_assigned(target, &t, value)
                } else {
                    self.infer_expr(target)
                };
                self.index_set_target = saved_set;
                self.assigning_lhs = saved;
                self.entry_copy_write_target = saved_entry_target;
                self.check_assignment_target_is_place(target, Some(value));
                self.check_read_only_slice_write(target);
                self.check_const_pointer_write(target);
                // B-2026-09-23-11 — the RHS is walked twice, once by the
                // value-position checks above and once here against the
                // target's type, so a fault INSIDE it (`s = s + y` with
                // `s: u8`, `y: i64`) was reported twice, identically. Keep
                // what the second walk adds and drop only exact repeats of
                // the first: the mismatch against the target is new
                // information, a second copy of the operand error is not.
                let errors_before_check = self.errors.len();
                // Through a `mut ref` binding the store writes the referent,
                // so a variant constructor (`x = Err(7)` with `x: mut ref
                // Result[R, i64]`) is checked against it: against the
                // reference type its own parameters stayed unsolved.
                let slot_ty = match &target_ty {
                    Type::MutRef(inner) | Type::Ref(inner)
                        if self.is_variant_constructor(value) =>
                    {
                        inner.as_ref().clone()
                    }
                    _ => target_ty.clone(),
                };
                let slot_ty = self.solve_open_slot_from(value, slot_ty);
                let slot_ty = self.range_assign_source_slot(target, value, slot_ty);
                // A cast stored into a binding no use has fixed yet is what
                // fixes it: `letter = b[j] as i64` after `let mut letter = -1`
                // makes `letter` an `i64`, and without the cast a `u8` that
                // `-1` cannot initialize. The slot's `i64` comes from the cast,
                // so `lossless_cast` must not call it unnecessary
                // (B-2026-11-12-8).
                if open_target && matches!(value.kind, ExprKind::Cast { .. }) {
                    self.cast_lints_reported
                        .insert(SpanKey::from_span(&value.span));
                }
                // `at = parent[at]` into `let mut at = start;`: a value wider
                // than the binding's first one is fixed by widening the
                // binding (B-2026-11-25-20).
                let widen_let = match &target.kind {
                    ExprKind::Identifier(name) => self
                        .resolve_result
                        .resolutions
                        .get(&SpanKey::from_span(&target.span))
                        .map(|id| self.resolve_result.symbol_table.get_symbol(*id).span)
                        .and_then(|decl| self.let_binding_ends.get(&SpanKey::from_span(&decl)))
                        .copied()
                        .flatten()
                        .map(|end| (SpanKey::from_span(&value.span), name.clone(), end)),
                    _ => None,
                };
                let outer_widen_let = std::mem::replace(&mut self.assign_widen_let, widen_let);
                self.check_expr(value, &slot_ty);
                self.assign_widen_let = outer_widen_let;
                // `parent[v] = u` with `u` an `i64` no literal typed: the
                // fill's elements hold a real `i64`, so a narrowing at a later
                // read is not fixed by the fill literal's suffix
                // (B-2026-11-25-20).
                if let Some((root, depth)) = Self::element_read_root(target) {
                    let fill = self
                        .literal_lets
                        .get(root)
                        .filter(|e| e.element && e.depth == depth)
                        .map(|e| e.at.offset);
                    let wide = self
                        .expr_types
                        .get(&SpanKey::from_span(&value.span))
                        .map(|t| match self.resolved_now(t) {
                            // `for u in order.iter()`: the loop's `u` is a
                            // view of an `i64`, which the store copies.
                            Type::Ref(inner) | Type::MutRef(inner) => self.resolved_now(&inner),
                            t => t,
                        })
                        == Some(Type::Int(IntSize::I64));
                    if let Some(at) = fill.filter(|_| wide) {
                        let from_literal = Self::unsuffixed_int_literal_value(value).is_some()
                            || self
                                .literal_let_annotation(
                                    value,
                                    &Type::Int(IntSize::I64),
                                    &Type::Int(IntSize::I32),
                                )
                                .is_some();
                        if !from_literal {
                            self.literal_fills_written_wide.insert(at);
                        }
                    }
                }
                // The first walk read a call with no slot, so a generic
                // constructor's parameters (`b = Bag.new()`, `m[1] =
                // PriorityQueue.new()`) stayed open there and were reported
                // unsolved though the slot fixes them, as a typed `let` does.
                // Join the first walk's type to the slot when it fits
                // (kata 2349, B-2026-11-21-39).
                if matches!(
                    value.kind,
                    ExprKind::Call { .. } | ExprKind::MethodCall { .. }
                ) {
                    let mut subs = self.env.substitutions.clone();
                    let mut consts = self.env.const_substitutions.clone();
                    if super::inference::unify_types(&rhs_ty, &slot_ty, &mut subs, &mut consts) {
                        self.env.substitutions = subs;
                        self.env.const_substitutions = consts;
                    }
                }
                self.name_d5_cursor_assign(target, &target_ty, value, errors_before_check);
                let mut errors_before_check = errors_before_check;
                // `v[i] = x` and `m[k] = x` into a `ref` element lend `x`, as
                // the storing call they stand for does (v2 core §5.3): no
                // element is moved out of `words[1]` in `v[0] = words[1]`,
                // and a local stays usable (B-2026-11-22-49).
                self.note_parts_lent_into_ref_slots(value, &slot_ty, false);
                // So does `h.r = x` and `t.0 = x` into a `ref` field or
                // tuple part, as the literal `Holder { r: x }` does (decided
                // 2026-11-23, B-2026-11-23-1). A `ref` local still takes
                // `r = ref x` (§5.1).
                let ref_part = matches!(
                    &target.kind,
                    ExprKind::FieldAccess { .. } | ExprKind::TupleIndex { .. }
                );
                if (ref_part
                    || matches!(&target.kind, ExprKind::Index { index, .. }
                        if !matches!(index.kind, ExprKind::Range { .. })))
                    && matches!(self.resolved_now(&target_ty), Type::Ref(_))
                {
                    self.note_view_lent_into_ref(value, &target_ty, true);
                    // The corpus backends check without the strict rules and
                    // lower the same borrow.
                    if matches!(value.kind, ExprKind::Index { .. })
                        && !self.core_expr_is_temp(value)
                    {
                        let mut i = errors_before_rhs;
                        while i < errors_before_check {
                            let e = &self.errors[i];
                            if e.span == value.span
                                && (e.kind == TypeErrorKind::IndexMoveNonCopy
                                    || e.lint_name.as_deref() == Some("borrow_projection_copy"))
                            {
                                self.errors.remove(i);
                                errors_before_check -= 1;
                            } else {
                                i += 1;
                            }
                        }
                    }
                }
                // An `if`, `if let` or `match` checked against the slot widens
                // each branch to it, as after `let y: i64 =`; the first walk
                // joined the branches with no slot to widen to, and its
                // mismatch (`y = if c { a } else { y }`, `a: u8`) is not this
                // value's fault (B-2026-11-12-7).
                let joins_branches = matches!(
                    &value.kind,
                    ExprKind::If {
                        else_branch: Some(_),
                        ..
                    } | ExprKind::IfLet {
                        else_branch: Some(_),
                        ..
                    } | ExprKind::Match { .. }
                );
                if joins_branches && self.errors.len() == errors_before_check {
                    let mut i = errors_before_rhs;
                    while i < errors_before_check {
                        if self.errors[i].kind == TypeErrorKind::BranchTypeMismatch
                            && self.errors[i].span == value.span
                        {
                            self.errors.remove(i);
                            errors_before_check -= 1;
                        } else {
                            i += 1;
                        }
                    }
                }
                self.reject_range_assign_non_copy(target, value, &target_ty);
                // `v[1..] = [5, 6]` writes elements through the range; it
                // rebinds no slice (B-2026-10-21-36).
                if !matches!(target.kind, ExprKind::Index { .. }) {
                    self.reject_slice_conversion(value, &slot_ty, "assignment");
                }
                self.drop_repeated_errors(errors_before_rhs, errors_before_check);
            }
            StmtKind::CompoundAssign { target, value, op } => {
                self.note_last_mut_write(target);
                self.note_literal_feeds(target, value);
                // B-2026-12-30-6: `p += x` builds new text of no proven
                // path provenance.
                if let ExprKind::Identifier(t) = &target.kind {
                    self.local_scope.unmark_path_proven(t);
                }
                self.check_const_assignment(target);
                // B-2026-08-14-29 — check the implied binary operation, not
                // just the two operands in isolation. This arm used to infer
                // each side and stop, so `s += 1i64` on a `String`, `n += "a"`
                // on an `i64`, and `p += 1i64` on a struct all cleared `karac
                // check` and then failed at CODEGEN with a message naming an
                // LLVM type and no source span — one that says of itself
                // "likely a typechecker gap". The plain spelling of the same
                // expression (`s = s + 1i64`) was rejected properly, so the
                // check existed and this statement form simply never reached
                // it.
                //
                // `infer_binary` infers both operands itself (once each,
                // exactly as the two calls it replaces did) and then applies
                // the operator's own rules — numeric / String-concat /
                // distinct-type / `T: Numeric` / operator-trait-bounded
                // parameter — so every shape the plain form accepts stays
                // accepted, including a `mut ref` operand on either side.
                let binop = Self::compound_op_binop(op);
                let saved_target = self.compound_assign_target.replace(target.id);
                let saved_op = self
                    .current_op_node
                    .replace((stmt.id, SpanKey::from_span(&stmt.span)));
                let saved_entry_target = self
                    .entry_copy_write_target
                    .replace(SpanKey::from_span(&target.span));
                let result = self.infer_binary(&binop, target, value, &stmt.span);
                self.entry_copy_write_target = saved_entry_target;
                self.current_op_node = saved_op;
                self.compound_assign_target = saved_target;
                // B-2026-10-14-30 — `a += b` on a user type is `a = a + b`, so
                // the impl's result must be the type of `a` (design.md
                // § Operator traits, compound assignment). So must a bounded
                // parameter's `T.Output` (B-2026-10-27-14).
                if self
                    .user_operator_calls
                    .contains_key(&SpanKey::from_span(&stmt.span))
                    || self.unfixed_operator_output(&result, None).is_some()
                {
                    if let Some(tt) = self
                        .expr_types
                        .get(&SpanKey::from_span(&target.span))
                        .cloned()
                    {
                        self.check_assignable(&tt, &result, value.span);
                    }
                } else if let Some(tt) = self
                    .expr_types
                    .get(&SpanKey::from_span(&target.span))
                    .cloned()
                {
                    // design.md §5, Compound assignment: "`p op= e` computes
                    // `p op e` by the same rule, and the result must then
                    // convert implicitly to the type of `p`". The mixed-width
                    // rule may have widened the result past `p`'s own type
                    // (`n_i32 += total_i64` is an `i64`), which must not
                    // narrow back silently (B-2026-11-04-59).
                    let mut place_ty = tt;
                    while let Type::Ref(inner) | Type::MutRef(inner) = place_ty {
                        place_ty = *inner;
                    }
                    let numeric =
                        |t: &Type| matches!(t, Type::Int(_) | Type::UInt(_) | Type::Float(_));
                    if numeric(&place_ty) && numeric(&result) && place_ty != result {
                        let value_ty = self
                            .expr_types
                            .get(&SpanKey::from_span(&value.span))
                            .cloned()
                            .unwrap_or_else(|| result.clone());
                        if self.check_assignable(&place_ty, &result, value.span) {
                            self.check_int_widening_coercion(value, &place_ty, &value_ty);
                            self.check_float_narrowing_coercion(value, &place_ty, &value_ty);
                        }
                    }
                }
                self.check_assignment_target_is_place(target, None);
                self.check_read_only_slice_write(target);
                self.check_const_pointer_write(target);
            }
            // Handled by the early return above; kept for exhaustiveness.
            StmtKind::Expr(_) => {}
        }
        Type::Unit
    }

    /// B-2026-10-18-40 — a local bound to a borrow (`let mut out = s;` with
    /// `s` a borrowed parameter) is a `ref` (core semantics §5.1), so it can
    /// only be rebound to another borrow. An owned temporary (`out = " " +
    /// out`) would be dropped at the end of the statement; check accepted it
    /// and the MIR builder then stored a `String` into a `ref String` local.
    /// A place on the right is left alone: a pattern binding over a borrowed
    /// scrutinee is typed by its value here although it is a borrow.
    /// Whether `value` makes a value nothing else holds: a call, a method
    /// call or a literal (B-2026-10-19-13).
    fn is_fresh_owned_value(value: &Expr) -> bool {
        // An `if` or `match` whose every branch makes a fresh value makes
        // one; a branch that names a binding (a view of a borrowed
        // scrutinee, perhaps) does not (B-2026-10-19-24). A branch that
        // leaves (`return`, `break`, `continue`) makes no value, so it does
        // not count against the others (B-2026-10-20-12).
        let leaves = |e: &Expr| {
            matches!(
                &e.kind,
                ExprKind::Return(_) | ExprKind::Break { .. } | ExprKind::Continue { .. }
            )
        };
        let branch = |e: &Expr| leaves(e) || Self::is_fresh_owned_value(e);
        let block_fresh = |b: &Block| match b.final_expr.as_deref() {
            Some(e) => branch(e),
            None => {
                matches!(b.stmts.last(), Some(s) if matches!(&s.kind, StmtKind::Expr(e) if leaves(e)))
            }
        };
        match &value.kind {
            ExprKind::If {
                then_block,
                else_branch: Some(e),
                ..
            } => return block_fresh(then_block) && branch(e),
            ExprKind::Block(b) => return block_fresh(b),
            ExprKind::Match { arms, .. } => {
                return !arms.is_empty() && arms.iter().all(|a| branch(&a.body))
            }
            _ => {}
        }
        matches!(
            &value.kind,
            ExprKind::Call { .. }
                | ExprKind::MethodCall { .. }
                | ExprKind::StringLit(_)
                | ExprKind::InterpolatedStringLit(_)
                | ExprKind::StructLiteral { .. }
                | ExprKind::ArrayLiteral(_)
                | ExprKind::PrefixCollectionLiteral { .. }
                | ExprKind::MapLiteral { .. }
        )
    }

    /// The bare parameter a `ref` local was bound from, with where its
    /// `own` goes: `Some` for `let mut s = s;` with `s` a bare `fn`
    /// parameter, `None` for a closure's parameter or any other borrow.
    fn own_param_of_local(&self, name: &str) -> Option<(String, Span)> {
        let param = self.local_scope.part_of(name)?;
        let at = *self.current_fn_d5_params.get(param)?;
        (!self.closure_d5_params.contains(param)).then(|| (param.to_string(), at))
    }

    /// `p = x` with `p` a `ref T` local and `x` a `Copy` value: the
    /// borrow is `p = ref x` when `x` is a place, and a temporary has
    /// nothing to borrow that outlives the statement.
    fn reject_copy_value_into_ref_local(
        &mut self,
        name: &str,
        inner: &Type,
        value: &Expr,
        rhs_ty: &Type,
    ) {
        if let ExprKind::Identifier(src) = &value.kind {
            self.type_error_with_fix_it(
                format!(
                    "`{name}` is a `ref {}` (it was bound to a borrow), so it cannot take \
                     `{src}` by value; write `{name} = ref {src}` to borrow it",
                    type_display(inner),
                ),
                value.span,
                TypeErrorKind::TypeMismatch,
                super::FixIt {
                    span: value.span,
                    replacement: format!("ref {src}"),
                },
            );
            return;
        }
        self.type_error(
            format!(
                "`{name}` is a `ref {}` (it was bound to a borrow), so it cannot hold this \
                 `{}` value, which is no borrow; bind it to a variable and write \
                 `{name} = ref <variable>`, or declare `{name}` without `ref`",
                type_display(inner),
                type_display(rhs_ty),
            ),
            value.span,
            TypeErrorKind::TypeMismatch,
        );
    }

    /// `cur = node.next` with `cur` bound out of a bare parameter (`let mut
    /// cur = Some(head)`): `cur` holds a borrow because the parameter is
    /// one, so an owned value does not fit it. The mismatch the slot check
    /// reported names the parameter and takes its `own` as the fix
    /// (B-2026-11-20-85).
    fn name_d5_cursor_assign(
        &mut self,
        target: &Expr,
        target_ty: &Type,
        value: &Expr,
        errors_before: usize,
    ) {
        if !self.cli_lint_overrides.strict_core {
            return;
        }
        let ExprKind::Identifier(name) = &target.kind else {
            return;
        };
        let Some(param) = self.local_scope.part_of(name).map(str::to_string) else {
            return;
        };
        let Some(&at) = self.current_fn_d5_params.get(&param) else {
            return;
        };
        if self.closure_d5_params.contains(&param) {
            return;
        }
        let (borrowed, option_slot) = match resolve_type_var_top(target_ty, &self.env.substitutions)
        {
            Type::Ref(_) => (true, false),
            Type::Named { name: n, args } if n == "Option" && args.len() == 1 => (
                matches!(
                    resolve_type_var_top(&args[0], &self.env.substitutions),
                    Type::Ref(_)
                ),
                true,
            ),
            _ => (false, false),
        };
        if !borrowed {
            return;
        }
        let Some(Type::Ref(inner)) = self.local_scope.lookup(&param).cloned() else {
            return;
        };
        let shown = type_display(&inner);
        let api_break = self.d5_own_breaks_api();
        let Some(e) = self.errors[errors_before..].iter_mut().find(|e| {
            e.span == value.span && e.kind == TypeErrorKind::TypeMismatch && e.fix_it.is_none()
        }) else {
            return;
        };
        let lead = format!(
            "{}: `{name}` is bound out of parameter `{param}`, and a bare parameter borrows \
             (core-semantics.md §4.1), so `{name}` holds borrows and an owned value does not \
             fit it",
            e.message
        );
        // The cursor borrows what it steps to: `.as_ref()` says that for an
        // `Option` field and `ref` for a plain one. That also answers the
        // move out of the borrowed place reported at the same site.
        let place = super::core_ref_write::place_text(value);
        let borrow_fix = match (&place, option_slot) {
            (Some(p), true) => Some((
                format!("`{p}.as_ref()`"),
                FixIt {
                    span: Span {
                        offset: value.span.offset + value.span.length,
                        length: 0,
                        ..value.span
                    },
                    replacement: ".as_ref()".to_string(),
                },
            )),
            (Some(p), false) => Some((
                format!("`ref {p}`"),
                FixIt {
                    span: Span {
                        length: 0,
                        ..value.span
                    },
                    replacement: "ref ".to_string(),
                },
            )),
            (None, _) => None,
        };
        if api_break {
            // A library's `pub fn` keeps its signature.
            let note = Self::d5_own_api_note(&param, &shown);
            match borrow_fix {
                Some((shown_fix, fix)) => {
                    e.message = format!(
                        "{lead}. Borrow what it steps to with {shown_fix}, which keeps \
                         `{param}` borrowed{note}"
                    );
                    e.fix_it = Some(fix);
                    self.drop_cursor_step_move(value.span);
                }
                None => e.message = lead + &note,
            }
            return;
        }
        // Anywhere else the step takes the parameter's `own`, unless the body
        // turns out to only read through the cursor: `settle_d5_cursor_steps`
        // decides once the body is checked.
        e.message = format!("{lead}. Take `{param}` by value with `{param}: own {shown}`");
        e.fix_it = Some(FixIt {
            span: at,
            replacement: "own ".to_string(),
        });
        if let Some(borrow) = borrow_fix {
            self.d5_cursor_steps.push(super::D5CursorStep {
                at: value.span,
                lead,
                param,
                borrow,
            });
        }
    }

    /// The move out of the borrowed place at `at`, which the cursor's borrow
    /// answers too. It was reported when the assignment's value was first
    /// inferred.
    fn drop_cursor_step_move(&mut self, at: Span) {
        self.errors.retain(|moved| {
            moved.span != at || moved.lint_name.as_deref() != Some("borrow_projection_copy")
        });
    }

    /// The cursor steps recorded since `mark`, once the body is checked: a
    /// body that reported nothing else only reads through its cursor, so
    /// each step borrows what it reaches (`node.next.as_ref()`), which keeps
    /// the parameter borrowed and every caller as it is; one with any other
    /// error keeps the parameter's `own` (B-2026-11-20-85).
    fn settle_d5_cursor_steps(&mut self, mark: usize, errors_before: usize) {
        if self.d5_cursor_steps.len() <= mark {
            return;
        }
        let steps: Vec<super::D5CursorStep> = self.d5_cursor_steps.drain(mark..).collect();
        let at_step = |e: &super::TypeError| steps.iter().any(|s| s.at == e.span);
        if self.errors.len() < errors_before
            || self.errors[errors_before..].iter().any(|e| !at_step(e))
        {
            return;
        }
        for step in &steps {
            let (shown_fix, fix) = &step.borrow;
            for e in self.errors[errors_before..].iter_mut().filter(|e| {
                e.span == step.at
                    && e.kind == TypeErrorKind::TypeMismatch
                    && e.message.starts_with(&step.lead)
            }) {
                e.message = format!(
                    "{}. Borrow what it steps to with {shown_fix}, which keeps `{}` borrowed",
                    step.lead, step.param
                );
                e.fix_it = Some(fix.clone());
            }
            self.drop_cursor_step_move(step.at);
        }
    }

    /// B-2026-11-25-22 (kata 1372): `at = n` with `at` a `ref` local
    /// and `n` a shared handle that is not a borrow in the MIR. A binding
    /// over a borrowed scrutinee (`let Some(n) = at.next else { .. }`)
    /// is let through as a borrow above (B-2026-10-19-13), but a shared
    /// handle read out of a field is counted (core semantics §6.1), and
    /// so is a `let` that took one by value. Neither fits a `ref` slot, and
    /// every lane stopped with "invalid MIR: assigning shared Node to _ of
    /// type ref shared Node". A bare parameter and a view of a `for` item
    /// are borrows in the MIR and stay allowed. The fix declares `at` as
    /// the handle, which counts it instead of borrowing it.
    fn reject_shared_handle_into_ref_local(
        &mut self,
        target: &Expr,
        name: &str,
        inner: &Type,
        value: &Expr,
        src: &str,
    ) {
        let decl_of = |e: &Expr| {
            self.resolve_result
                .resolutions
                .get(&SpanKey::from_span(&e.span))
                .map(|id| self.resolve_result.symbol_table.get_symbol(*id).span)
        };
        let Some(src_decl) = decl_of(value) else {
            return;
        };
        // Only where the MIR counts the handle: a binding over a borrowed
        // or shared scrutinee, or any other local but a parameter and a view
        // of a `for` item, which are borrows there. A binding over an owned
        // local holding the handle (`let next = at.left; let Some(child) =
        // next else { .. };`) is counted too (kata 1372's differential,
        // B-2026-11-25-64).
        let key = SpanKey::from_span(&src_decl);
        let param = src_decl.offset < self.current_fn_body_offset;
        let counted = self.pattern_view_bindings.contains(&key)
            || !(param || self.local_scope.is_view(src) || self.view_let_bindings.contains(&key));
        if !counted {
            return;
        }
        let shown = type_display(inner);
        let message = format!(
            "`{name}` is a `ref {shown}` (it was bound to a borrow), so it cannot take \
             `{src}`, a counted `{shown}` handle (core semantics §6.1); declare `{name}` \
             as a `{shown}` where it is bound, which counts the handle instead of \
             borrowing it"
        );
        let end = decl_of(target)
            .and_then(|decl| self.let_binding_ends.get(&SpanKey::from_span(&decl)))
            .copied()
            .flatten();
        match end {
            Some(end) => self.type_error_with_fix_it(
                message,
                value.span,
                TypeErrorKind::TypeMismatch,
                super::FixIt {
                    span: Span {
                        offset: end,
                        length: 0,
                        ..value.span
                    },
                    replacement: format!(": {shown}"),
                },
            ),
            None => self.type_error(message, value.span, TypeErrorKind::TypeMismatch),
        }
    }

    fn reject_owned_value_into_ref_local(&mut self, target: &Expr, value: &Expr, rhs_ty: &Type) {
        if !(self.cli_lint_overrides.strict_core || self.library_methods_from_source) {
            return;
        }
        let ExprKind::Identifier(name) = &target.kind else {
            return;
        };
        let mut of_item = false;
        let inner = match self.local_scope.lookup(name.as_str()).cloned() {
            Some(Type::Ref(inner)) => inner,
            // B-2026-10-20-15 — a local bound to a view of a `for` item.
            Some(t)
                if self
                    .resolve_result
                    .resolutions
                    .get(&SpanKey::from_span(&target.span))
                    .map(|id| self.resolve_result.symbol_table.get_symbol(*id).span)
                    .is_some_and(|decl| {
                        self.view_let_bindings.contains(&SpanKey::from_span(&decl))
                    }) =>
            {
                of_item = true;
                Box::new(t)
            }
            _ => return,
        };
        if matches!(
            rhs_ty,
            Type::Ref(_) | Type::MutRef(_) | Type::Error | Type::Never | Type::TypeVar(_)
        ) {
            return;
        }
        if self.is_copy_type_during_check(rhs_ty) {
            // A `Copy` value is no borrow either: `p = x` into a declared
            // `ref i64` local held the value where the MIR keeps an address,
            // and every lane stopped with invalid MIR (B-2026-11-19-134).
            // A view of a `for` item reads its element by value, so only a
            // local declared or bound as a `ref` is refused.
            if !of_item {
                self.reject_copy_value_into_ref_local(name, &inner, value, rhs_ty);
            }
            return;
        }
        if Self::is_place_expression(value) {
            // B-2026-10-19-13 — a place is refused only when it is a local
            // that owns a fresh value: a binding over a borrowed scrutinee
            // (`while let Some(n) = node.next { node = n; }`) is typed by
            // value here and is a borrow, so it is fine.
            //
            // `cur = node.next`, with `node` a borrow, would move the part
            // out of it (§3.7), and only a borrow fits a `ref` local: the
            // fix is `cur = ref node.next` (§5.1). Without it the MIR's move
            // check reported the move with no fix (B-2026-11-16-177).
            if matches!(
                value.kind,
                ExprKind::FieldAccess { .. } | ExprKind::TupleIndex { .. }
            ) && self.rooted_in_borrow(value, true)
            {
                self.type_error_with_fix_it(
                    format!(
                        "`{name}` is a `ref {}` (it was bound to a borrow), so it cannot take \
                         this part of a borrowed value by value, which would move it out of \
                         the borrowed place (core semantics §3.7); write `{name} = ref <place>` \
                         to borrow it",
                        type_display(&inner),
                    ),
                    value.span,
                    TypeErrorKind::TypeMismatch,
                    super::FixIt {
                        span: Span {
                            length: 0,
                            ..value.span
                        },
                        replacement: "ref ".to_string(),
                    },
                );
                return;
            }
            let ExprKind::Identifier(src) = &value.kind else {
                return;
            };
            let owned = self
                .resolve_result
                .resolutions
                .get(&SpanKey::from_span(&value.span))
                .map(|id| self.resolve_result.symbol_table.get_symbol(*id).span)
                .is_some_and(|decl| self.owned_let_bindings.contains(&SpanKey::from_span(&decl)));
            if !owned {
                if !of_item && self.is_shared_handle(rhs_ty) {
                    self.reject_shared_handle_into_ref_local(target, name, &inner, value, src);
                }
                return;
            }
            // Kata 2243: `let mut s = s; .. s = next;` with `s` a bare
            // parameter. The borrow is the parameter's, and the same pass
            // already writes `own` on it for its give-away, after which
            // `s = next` moves cleanly; `s = ref next` would borrow a value
            // that often dies first (a loop's `next`), and the next round
            // cloned it. So the fix is the parameter's `own`, as below
            // (B-2026-11-17-146). Only when `src` is declared deeper than
            // `name` and dies first: a `t` that lives as long as `name`
            // keeps the plain `ref` fix.
            let dies_first = matches!(
                (self.local_scope.depth_of(src), self.local_scope.depth_of(name)),
                (Some(a), Some(b)) if a > b
            );
            if let Some((param, at)) = dies_first.then(|| self.own_param_of_local(name)).flatten() {
                self.type_error_with_fix_it(
                    format!(
                        "`{name}` is a `ref {}` (it was bound to a borrow), so it cannot \
                         take `{src}` by value: take `{param}` as `own`",
                        type_display(&inner),
                    ),
                    value.span,
                    TypeErrorKind::TypeMismatch,
                    super::FixIt {
                        span: at,
                        replacement: "own ".to_string(),
                    },
                );
                return;
            }
            self.type_error_with_fix_it(
                format!(
                    "`{name}` is a `ref {}` (it was bound to a borrow), so it cannot take \
                     `{src}` by value; write `{name} = ref {src}` to borrow it, or bind an \
                     owned copy where `{name}` is declared (`.clone()`)",
                    type_display(&inner),
                ),
                value.span,
                TypeErrorKind::TypeMismatch,
                super::FixIt {
                    span: value.span,
                    replacement: format!("ref {src}"),
                },
            );
            return;
        }
        let message = format!(
            "`{name}` is a `ref {}` (it was bound to a borrow), so it cannot hold this \
             owned `{}`, which would be dropped at the end of the statement; bind an \
             owned copy where `{name}` is declared (`.clone()`){}",
            type_display(&inner),
            type_display(rhs_ty),
            if of_item {
                ""
            } else {
                ", or take the parameter it borrows as `own`"
            }
        );
        // Kata 2046: `let mut cur = head; .. cur = node.next.take();` with
        // `head` a bare parameter. The borrow is the parameter's, so the fix
        // is its `own` (Rust's by-value parameter), named in the message.
        let own_at = (!of_item).then(|| self.own_param_of_local(name)).flatten();
        match own_at {
            Some((param, at)) => self.type_error_with_fix_it(
                format!("{message}: take `{param}` as `own`"),
                value.span,
                TypeErrorKind::TypeMismatch,
                super::FixIt {
                    span: at,
                    replacement: "own ".to_string(),
                },
            ),
            None => self.type_error(message, value.span, TypeErrorKind::TypeMismatch),
        }
    }

    /// B-2026-10-19-16 — plain `=` does not write through a `mut ref` binding
    /// (design.md § auto-deref: "Plain `=` does not auto-deref: write `*x =
    /// v`"). `x = v` with `x: mut ref T` and `v` a `T` names the binding,
    /// which a value cannot rebind, so it is refused with the `*x = v` fix-it.
    /// A `mut ref` on the right rebinds a `let mut` binding and is left to
    /// the ownership check.
    fn reject_plain_assign_through_mut_ref(&mut self, target: &Expr, rhs_ty: &Type) {
        if !(self.cli_lint_overrides.strict_core || self.library_methods_from_source) {
            return;
        }
        // A `mut ref` field of a local (`g.value = v` on a `MutexGuard`,
        // kata 1117) is the same: `*g.value = v` writes through it.
        let (name, inner) = match &target.kind {
            ExprKind::Identifier(name) => {
                let Some(Type::MutRef(inner)) = self.local_scope.lookup(name.as_str()).cloned()
                else {
                    return;
                };
                (name.clone(), inner)
            }
            ExprKind::FieldAccess { object, field } => {
                let ExprKind::Identifier(local) = &object.kind else {
                    return;
                };
                let Some(Type::Named { name: ty, .. }) =
                    self.local_scope.lookup(local.as_str()).map(|t| match t {
                        Type::Ref(t) | Type::MutRef(t) => (**t).clone(),
                        t => t.clone(),
                    })
                else {
                    return;
                };
                let Some(Type::MutRef(inner)) = self.env.structs.get(&ty).and_then(|info| {
                    info.fields
                        .iter()
                        .find(|(f, _, _)| f == field)
                        .map(|(_, t, _)| t.clone())
                }) else {
                    return;
                };
                // `MutexGuard[T]`'s field is a `mut ref T`: name the value's
                // own type.
                let inner = match *inner {
                    Type::TypeParam(_) => {
                        Box::new(resolve_type_var_top(rhs_ty, &self.env.substitutions))
                    }
                    _ => inner,
                };
                (format!("{local}.{field}"), inner)
            }
            _ => return,
        };
        let rhs = resolve_type_var_top(rhs_ty, &self.env.substitutions);
        if matches!(
            rhs,
            Type::Ref(_) | Type::MutRef(_) | Type::Error | Type::Never | Type::TypeVar(_)
        ) {
            return;
        }
        self.type_error_with_fix_it(
            format!(
                "`{name}` is a `mut ref {}`, and plain `=` does not write through it: \
                 write `*{name} = ...` to store into the value it borrows (design.md \
                 § Auto-deref)",
                type_display(&inner)
            ),
            target.span,
            TypeErrorKind::TypeMismatch,
            super::FixIt {
                span: Span {
                    length: 0,
                    ..target.span
                },
                replacement: "*".to_string(),
            },
        );
    }

    /// The edit for `(a, b) = (c, d)`: drop the parentheses on BOTH sides.
    ///
    /// Both, because the half-edit is not a fix — `a, b = (c, d)` is a parse
    /// error (two targets, one value), so a fix-it that unwrapped only the
    /// target would hand `karac fix` a program that no longer parses. That is
    /// also why it is offered only when the value is a parenthesized tuple of
    /// the SAME arity: `(a, b) = pair` has no multi-assign spelling (the
    /// statement form takes as many values as targets), and a mismatched
    /// count is a different mistake that dropping parentheses cannot repair.
    ///
    /// The replacement is rendered from the AST rather than sliced from the
    /// source, which the typechecker does not see; each element comes back in
    /// the formatter's canonical spelling, which is what `karac fmt` would
    /// give it anyway.
    ///
    /// A multi-assign is a statement, and a `match` arm cannot hold one
    /// without braces: `'L' => dx, dy = -dy, dx,` reads its first `,` as the
    /// end of the arm. So when the assignment is a braceless arm's body
    /// (`braceless`), the edit braces it, `{ dx, dy = -dy, dx; }`
    /// (B-2026-11-03-22).
    fn unparenthesized_multi_assign_fix(
        target: &Expr,
        places: &[Expr],
        value: Option<&Expr>,
        braceless: bool,
    ) -> Option<super::FixIt> {
        let value = value?;
        let join = |es: &[Expr]| {
            es.iter()
                .map(crate::formatter::render_expr)
                .collect::<Vec<_>>()
                .join(", ")
        };
        // Any other value is taken apart as a tuple (`lo, hi = if c { .. }
        // else { .. };`, B-2026-11-09-38), so dropping the target's
        // parentheses is the whole fix. A braceless arm also needs braces
        // around the statement, which one edit of the target cannot add.
        let ExprKind::Tuple(values) = &value.kind else {
            if braceless || places.len() < 2 {
                return None;
            }
            return Some(super::FixIt {
                span: target.span,
                replacement: join(places),
            });
        };
        if places.len() != values.len() || places.len() < 2 {
            return None;
        }
        let end = value.span.offset + value.span.length;
        if end <= target.span.offset {
            return None;
        }
        Some(super::FixIt {
            span: Span {
                length: end - target.span.offset,
                ..target.span
            },
            replacement: if braceless {
                format!("{{ {} = {}; }}", join(places), join(values))
            } else {
                format!("{} = {}", join(places), join(values))
            },
        })
    }

    /// The start offset of the one assignment in `block` when the block is
    /// the parser's wrapper for a braceless `match` arm body: it holds that
    /// statement alone, and its span is the statement's own, where a written
    /// block's span takes in its braces.
    fn braceless_arm_block(block: &Block) -> Option<usize> {
        match block.stmts.as_slice() {
            [stmt]
                if block.final_expr.is_none()
                    && stmt.span.offset == block.span.offset
                    && stmt.span.length == block.span.length
                    && matches!(stmt.kind, StmtKind::Assign { .. }) =>
            {
                Some(stmt.span.offset)
            }
            _ => None,
        }
    }

    /// `impl Trait` slice 4 — walk `return_ty` for every `TypeKind::ImplTrait`
    /// occurrence and record its capture set into
    /// `self.impl_trait_captures` keyed by the impl-trait node's
    /// `SpanKey` (the same key used by `Type::Existential::origin`).
    ///
    /// Capture-set rule per design.md § "Capture set — what the
    /// existential carries from the surrounding signature":
    /// 1. **Type-parameter captures** — every generic-param name in `gp`
    ///    that textually appears inside the existential's trait args
    ///    (e.g., `impl Iterator[Item = T]` captures `T`).
    /// 2. **Input-borrow captures** — when the existential's trait args
    ///    contain a `Ref`/`MutRef` whose source elides to function inputs,
    ///    every `ref`/`mut ref` input parameter is captured. Kāra's
    ///    `-> ref T` elision over-approximates to "all ref inputs" in the
    ///    multi-input case (see safety_design.rs § multi-source comment);
    ///    slice 4 mirrors that conservatism for existentials so the
    ///    borrow-checker integration reuses the existing "drop of
    ///    borrowed source" diagnostic at every captured input. `ref self`
    ///    / `mut ref self` count as a ref input under the name `self`.
    fn record_impl_trait_captures(&mut self, return_ty: &TypeExpr, f: &Function, gp: &[String]) {
        // Collect ref-input param names. A name-less destructuring
        // pattern can't be cited at a call-site capture diagnostic, so
        // we skip such params (they would not be reachable as a borrow
        // source in any case — the destructuring binds fresh sub-names).
        let mut ref_inputs: Vec<String> = Vec::new();
        for param in &f.params {
            if matches!(&param.ty.kind, TypeKind::Ref(_) | TypeKind::MutRef(_)) {
                if let Some(name) = param.name() {
                    ref_inputs.push(name.to_string());
                }
            }
        }
        if matches!(f.self_param, Some(SelfParam::Ref) | Some(SelfParam::MutRef)) {
            ref_inputs.push("self".to_string());
        }
        let generic_param_names: std::collections::HashSet<String> = gp.iter().cloned().collect();

        Self::walk_for_impl_trait(return_ty, &mut |impl_trait_span, args, bindings| {
            let mut type_params: Vec<String> = Vec::new();
            let mut found_ref_in_args = false;
            for arg in args {
                if let GenericArg::Type(t) = arg {
                    Self::collect_capture_signals(
                        t,
                        &generic_param_names,
                        &mut type_params,
                        &mut found_ref_in_args,
                    );
                }
            }
            // An inline associated-type binding carries the same capture
            // signals a positional arg does, and design.md's own Map method
            // table puts the borrow THERE and nowhere else —
            // `fn keys(ref self) -> impl Iterator[Item = ref K]`. Skipping it
            // would leave that existential recorded as capturing no input
            // borrow, so dropping the map while the iterator is live would go
            // unreported (B-2026-08-22-4).
            for b in bindings {
                Self::collect_capture_signals(
                    &b.ty,
                    &generic_param_names,
                    &mut type_params,
                    &mut found_ref_in_args,
                );
            }
            type_params.sort();
            type_params.dedup();
            let input_borrows = if found_ref_in_args {
                ref_inputs.clone()
            } else {
                Vec::new()
            };
            self.impl_trait_captures.insert(
                SpanKey::from_span(impl_trait_span),
                crate::typechecker::ImplTraitCaptures {
                    type_params,
                    input_borrows,
                },
            );
        });
    }

    /// Visit every `TypeKind::ImplTrait` node nested inside `ty`,
    /// invoking the callback with the impl-trait's span + its trait
    /// args. Argument-position `impl Trait` was already desugared away
    /// by slice 2, so the only occurrences here are return-position /
    /// RPITIT-return / TAIT-RHS / structurally-similar shapes.
    fn walk_for_impl_trait<F: FnMut(&Span, &[GenericArg], &[AssocBinding])>(
        ty: &TypeExpr,
        f: &mut F,
    ) {
        match &ty.kind {
            TypeKind::ImplTrait {
                args,
                assoc_bindings,
                span: it_span,
                ..
            } => {
                f(it_span, args, assoc_bindings);
                for arg in args {
                    if let GenericArg::Type(t) = arg {
                        Self::walk_for_impl_trait(t, f);
                    }
                }
                for b in assoc_bindings {
                    Self::walk_for_impl_trait(&b.ty, f);
                }
            }
            TypeKind::Tuple(types) => {
                for t in types {
                    Self::walk_for_impl_trait(t, f);
                }
            }
            TypeKind::Array { element, .. } => Self::walk_for_impl_trait(element, f),
            TypeKind::Pointer { inner, .. } => Self::walk_for_impl_trait(inner, f),
            TypeKind::Ref(inner)
            | TypeKind::MutRef(inner)
            | TypeKind::Weak(inner)
            | TypeKind::Frozen(inner) => Self::walk_for_impl_trait(inner, f),
            TypeKind::MutSlice(element) => Self::walk_for_impl_trait(element, f),
            TypeKind::FnType {
                params,
                return_type,
                ..
            } => {
                for p in params {
                    Self::walk_for_impl_trait(p, f);
                }
                if let Some(ret) = return_type {
                    Self::walk_for_impl_trait(ret, f);
                }
            }
            TypeKind::Path(p) => {
                if let Some(ref args) = p.generic_args {
                    for arg in args {
                        if let GenericArg::Type(t) = arg {
                            Self::walk_for_impl_trait(t, f);
                        }
                    }
                }
            }
            // `dyn Trait` slice 5: `dyn` is the complement of `impl` —
            // walk generic args for any nested `impl Trait` occurrences
            // (defensive — current slice 5 surface forbids `impl Trait`
            // nested under `dyn Trait` via the slice-1 NestedGenericArg
            // block, but the walk stays uniform with `Path`).
            TypeKind::Dyn { args, .. } => {
                for arg in args {
                    if let GenericArg::Type(t) = arg {
                        Self::walk_for_impl_trait(t, f);
                    }
                }
            }
            TypeKind::Unit | TypeKind::Error => {}
        }
    }

    /// Walk a single trait-arg type-expression collecting (a) the
    /// generic-param names that appear textually (added to
    /// `type_params`) and (b) whether any `Ref`/`MutRef` occurs (sets
    /// `found_ref`). The recursion descends through every kind that
    /// can carry nested type expressions.
    fn collect_capture_signals(
        ty: &TypeExpr,
        generic_param_names: &std::collections::HashSet<String>,
        type_params: &mut Vec<String>,
        found_ref: &mut bool,
    ) {
        match &ty.kind {
            // `frozen T` is a borrow-like form, so it signals a reference
            // capture exactly as `ref`/`mut ref` do — the conservative side.
            TypeKind::Ref(inner) | TypeKind::MutRef(inner) | TypeKind::Frozen(inner) => {
                *found_ref = true;
                Self::collect_capture_signals(inner, generic_param_names, type_params, found_ref);
            }
            TypeKind::MutSlice(inner) | TypeKind::Weak(inner) => {
                Self::collect_capture_signals(inner, generic_param_names, type_params, found_ref);
            }
            TypeKind::Path(p) => {
                if p.segments.len() == 1 && generic_param_names.contains(&p.segments[0]) {
                    type_params.push(p.segments[0].clone());
                }
                if let Some(ref args) = p.generic_args {
                    for arg in args {
                        if let GenericArg::Type(t) = arg {
                            Self::collect_capture_signals(
                                t,
                                generic_param_names,
                                type_params,
                                found_ref,
                            );
                        }
                    }
                }
            }
            TypeKind::Tuple(types) => {
                for t in types {
                    Self::collect_capture_signals(t, generic_param_names, type_params, found_ref);
                }
            }
            TypeKind::Array { element, .. } => {
                Self::collect_capture_signals(element, generic_param_names, type_params, found_ref);
            }
            TypeKind::Pointer { inner, .. } => {
                Self::collect_capture_signals(inner, generic_param_names, type_params, found_ref);
            }
            TypeKind::FnType {
                params,
                return_type,
                ..
            } => {
                for p in params {
                    Self::collect_capture_signals(p, generic_param_names, type_params, found_ref);
                }
                if let Some(ret) = return_type {
                    Self::collect_capture_signals(ret, generic_param_names, type_params, found_ref);
                }
            }
            TypeKind::ImplTrait { args, .. } => {
                for arg in args {
                    if let GenericArg::Type(t) = arg {
                        Self::collect_capture_signals(
                            t,
                            generic_param_names,
                            type_params,
                            found_ref,
                        );
                    }
                }
            }
            // `dyn Trait` slice 5: walk generic args for type-param /
            // ref-flow signals nested under the `dyn` surface so the
            // capture-set rule applies uniformly even though slice 5
            // rejects every `dyn Trait` use site.
            TypeKind::Dyn { args, .. } => {
                for arg in args {
                    if let GenericArg::Type(t) = arg {
                        Self::collect_capture_signals(
                            t,
                            generic_param_names,
                            type_params,
                            found_ref,
                        );
                    }
                }
            }
            TypeKind::Unit | TypeKind::Error => {}
        }
    }
}

/// Collect every `old(arg)` occurrence in a contract expression, returning
/// `(old_call_span, arg_expr)` for each. Walks the contract-expression
/// grammar; the arg of an `old(...)` is captured but not recursed into.
/// Used to validate `old(...)` placement and Clone-ability (design.md
/// § Contracts rule 4).
fn collect_old_calls(expr: &Expr, out: &mut Vec<(Span, Expr)>) {
    match &expr.kind {
        ExprKind::Call { callee, args } => {
            if let ExprKind::Identifier(n) = &callee.kind {
                if n == "old" && args.len() == 1 {
                    out.push((expr.span, args[0].value.clone()));
                    return;
                }
            }
            collect_old_calls(callee, out);
            for a in args {
                collect_old_calls(&a.value, out);
            }
        }
        ExprKind::Binary { left, right, .. } => {
            collect_old_calls(left, out);
            collect_old_calls(right, out);
        }
        ExprKind::Unary { operand, .. } => collect_old_calls(operand, out),
        ExprKind::FieldAccess { object, .. } => collect_old_calls(object, out),
        ExprKind::MethodCall { object, args, .. } => {
            collect_old_calls(object, out);
            for a in args {
                collect_old_calls(&a.value, out);
            }
        }
        ExprKind::Index { object, index } => {
            collect_old_calls(object, out);
            collect_old_calls(index, out);
        }
        _ => {}
    }
}

/// Returns `true` if `expr` references `self` (the `ExprKind::SelfValue`
/// keyword) anywhere *outside* an `old(...)` capture. Used to enforce the
/// consumed-parameter rule (design.md § Contracts rule 4): a bare-`self`
/// receiver is moved by the postcondition point, so the postcondition must
/// route any `self` reference through `old(...)`.
fn references_self_outside_old(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::SelfValue => true,
        ExprKind::Call { callee, args } => {
            // `old(self.field)` is the sanctioned form — its arg is fine.
            if let ExprKind::Identifier(n) = &callee.kind {
                if n == "old" && args.len() == 1 {
                    return false;
                }
            }
            references_self_outside_old(callee)
                || args.iter().any(|a| references_self_outside_old(&a.value))
        }
        ExprKind::Binary { left, right, .. } => {
            references_self_outside_old(left) || references_self_outside_old(right)
        }
        ExprKind::Unary { operand, .. } => references_self_outside_old(operand),
        ExprKind::FieldAccess { object, .. } => references_self_outside_old(object),
        ExprKind::MethodCall { object, args, .. } => {
            references_self_outside_old(object)
                || args.iter().any(|a| references_self_outside_old(&a.value))
        }
        ExprKind::Index { object, index } => {
            references_self_outside_old(object) || references_self_outside_old(index)
        }
        _ => false,
    }
}

/// Whether `ty` mentions [`Type::Error`] anywhere in its structure.
///
/// The un-inferred element of `Vec[Type::Error]` is nested, not the type
/// itself, so a bare `matches!(ty, Type::Error)` misses exactly the case
/// B-2026-08-25-31 is about.
pub(super) fn type_mentions_error(ty: &Type) -> bool {
    match ty {
        Type::Error => true,
        Type::Named { args, .. } => args.iter().any(type_mentions_error),
        Type::Tuple(elems) => elems.iter().any(type_mentions_error),
        Type::Array { element, .. }
        | Type::Vector { element, .. }
        | Type::Slice { element, .. } => type_mentions_error(element),
        Type::Ref(inner)
        | Type::MutRef(inner)
        | Type::Rc(inner)
        | Type::Arc(inner)
        | Type::Weak(inner) => type_mentions_error(inner),
        _ => false,
    }
}

/// The span of the one bare empty `[]` literal in `expr`, or `None` when
/// there is not exactly one.
///
/// "Exactly one" is the whole point (B-2026-08-25-31): with two empty
/// literals in the same initializer there is no way to tell which produced
/// the un-inferred parameter, and pointing at either would be a guess. The
/// caller treats `None` as "say nothing new", which leaves the pre-existing
/// diagnostic exactly as it was.
///
/// Only the BARE form counts. `Vec[]` and friends already report at their
/// own span through `E_EMPTY_PREFIX_LITERAL_NEEDS_ANNOTATION`, so counting
/// them here would let a prefix literal claim a bare literal's diagnostic.
fn sole_bare_empty_literal_span(expr: &Expr) -> Option<Span> {
    let mut found: Vec<Span> = Vec::new();
    collect_bare_empty_literals(expr, &mut found);
    match found.as_slice() {
        [only] => Some(*only),
        _ => None,
    }
}

fn collect_bare_empty_literals(expr: &Expr, out: &mut Vec<Span>) {
    match &expr.kind {
        ExprKind::ArrayLiteral(elements) => {
            if elements.is_empty() {
                out.push(expr.span);
            } else {
                for e in elements {
                    collect_bare_empty_literals(e, out);
                }
            }
        }
        ExprKind::Call { callee, args } => {
            collect_bare_empty_literals(callee, out);
            for a in args {
                collect_bare_empty_literals(&a.value, out);
            }
        }
        ExprKind::MethodCall { object, args, .. } => {
            collect_bare_empty_literals(object, out);
            for a in args {
                collect_bare_empty_literals(&a.value, out);
            }
        }
        ExprKind::StructLiteral { fields, spread, .. } => {
            for f in fields {
                collect_bare_empty_literals(&f.value, out);
            }
            if let Some(s) = spread {
                collect_bare_empty_literals(s, out);
            }
        }
        ExprKind::Tuple(elems) => {
            for e in elems {
                collect_bare_empty_literals(e, out);
            }
        }
        ExprKind::PrefixCollectionLiteral { items, .. } => {
            for i in items {
                collect_bare_empty_literals(i, out);
            }
        }
        ExprKind::Binary { left, right, .. } => {
            collect_bare_empty_literals(left, out);
            collect_bare_empty_literals(right, out);
        }
        ExprKind::Unary { operand, .. } => collect_bare_empty_literals(operand, out),
        ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
            collect_bare_empty_literals(object, out)
        }
        ExprKind::Cast { expr: inner, .. } => collect_bare_empty_literals(inner, out),
        ExprKind::Index { object, index } => {
            collect_bare_empty_literals(object, out);
            collect_bare_empty_literals(index, out);
        }
        // Every other shape either cannot host a bare literal in a position
        // that feeds this binding's type, or is a body whose literals belong
        // to their own bindings. Missing one costs a `None` — the pre-fix
        // diagnostic — never a wrong caret.
        _ => {}
    }
}

/// The whole `String.new()` that is the default of `o.unwrap_or(..)` or
/// `o ?? ..`, as a span to replace.
fn string_new_default(value: &Expr) -> Option<Span> {
    let d = match &value.kind {
        ExprKind::MethodCall { method, args, .. } if method == "unwrap_or" && args.len() == 1 => {
            &args[0].value
        }
        ExprKind::NilCoalesce { right, .. } => right,
        _ => return None,
    };
    match &d.kind {
        ExprKind::MethodCall {
            object,
            method,
            args,
            args_close_span,
            ..
        } if method == "new"
            && args.is_empty()
            && matches!(&object.kind, ExprKind::Identifier(n) if n == "String")
            && args_close_span.offset > d.span.offset =>
        {
            Some(Span {
                length: args_close_span.offset + 1 - d.span.offset,
                ..d.span
            })
        }
        ExprKind::Call { callee, args }
            if args.is_empty()
                && matches!(&callee.kind, ExprKind::Path { segments, .. }
                    if segments.len() == 2 && segments[0] == "String" && segments[1] == "new") =>
        {
            Some(d.span)
        }
        _ => None,
    }
}

/// B-2026-10-27-9: a trait method's type read at an impl: `Self.A` becomes
/// the impl's binding, then every generic in `subs` its stand-in.
fn at_impl(ty: &Type, bindings: &[(String, Type)], subs: &HashMap<String, SubstValue>) -> Type {
    let t = match ty {
        Type::Existential { .. } | Type::Dyn { .. } => {
            map_existential(ty, |x| at_impl(x, bindings, subs))
        }
        _ => substitute_existential_assoc_bindings(ty, "Self", bindings),
    };
    substitute_type_params(&t, subs)
}

/// The type under a parameter's or a return's mode; §4.7 checks the mode.
fn peel_mode(ty: &Type) -> &Type {
    match ty {
        Type::Ref(inner) | Type::MutRef(inner) => inner,
        _ => ty,
    }
}

/// True only when `a` and `b` are known to be different types. Anything not
/// yet known on either side (an inference variable, a projection, an error,
/// an `impl Trait` against a concrete type) is taken to agree.
fn sig_types_differ(a: &Type, b: &Type) -> bool {
    let all = |x: &[Type], y: &[Type]| {
        x.len() != y.len() || x.iter().zip(y).any(|(p, q)| sig_types_differ(p, q))
    };
    match (a, b) {
        (Type::Error | Type::TypeVar(_) | Type::AssocProjection { .. } | Type::Never, _)
        | (_, Type::Error | Type::TypeVar(_) | Type::AssocProjection { .. } | Type::Never) => false,
        (
            Type::Existential {
                trait_name: t1,
                assoc_bindings: b1,
                ..
            },
            Type::Existential {
                trait_name: t2,
                assoc_bindings: b2,
                ..
            },
        ) => {
            t1 != t2
                || b1.iter().any(|(n, x)| {
                    b2.iter()
                        .find(|(m, _)| m == n)
                        .is_some_and(|(_, y)| sig_types_differ(x, y))
                })
        }
        (Type::Existential { .. }, _) | (_, Type::Existential { .. }) => false,
        (Type::Ref(x), Type::Ref(y))
        | (Type::MutRef(x), Type::MutRef(y))
        | (Type::Rc(x), Type::Rc(y))
        | (Type::Arc(x), Type::Arc(y))
        | (Type::Weak(x), Type::Weak(y)) => sig_types_differ(x, y),
        (Type::Tuple(x), Type::Tuple(y)) => all(x, y),
        (Type::Named { name: n1, args: a1 }, Type::Named { name: n2, args: a2 }) => {
            n1 != n2 || (a1.len() == a2.len() && all(a1, a2))
        }
        (
            Type::Function {
                params: p1,
                return_type: r1,
                ..
            },
            Type::Function {
                params: p2,
                return_type: r2,
                ..
            },
        )
        | (
            Type::OnceFunction {
                params: p1,
                return_type: r1,
                ..
            },
            Type::OnceFunction {
                params: p2,
                return_type: r2,
                ..
            },
        ) => {
            // A function type's parameter modes are D5's rewrite, which the
            // library's own items do not get: `Fn(A, T)` there is owned and
            // borrowed in a user impl. The types under them must agree.
            p1.len() != p2.len()
                || p1
                    .iter()
                    .zip(p2)
                    .any(|(p, q)| sig_types_differ(peel_mode(p), peel_mode(q)))
                || sig_types_differ(r1, r2)
        }
        (Type::Array { element: x, .. }, Type::Array { element: y, .. }) => sig_types_differ(x, y),
        (
            Type::Slice {
                element: x,
                mutable: m1,
            },
            Type::Slice {
                element: y,
                mutable: m2,
            },
        ) => m1 != m2 || sig_types_differ(x, y),
        (
            Type::Pointer {
                is_mut: m1,
                inner: x,
            },
            Type::Pointer {
                is_mut: m2,
                inner: y,
            },
        ) => m1 != m2 || sig_types_differ(x, y),
        _ => a != b,
    }
}

/// The `comptime fn`s that back a `#[derive]`: each `comptime fn derive_*`
/// and, transitively, the `comptime fn`s it calls by name (B-2026-11-01-41).
fn derive_backers(items: &[Item]) -> HashSet<String> {
    let comptime: HashMap<&str, &Function> = items
        .iter()
        .filter_map(|i| match i {
            Item::Function(f) if f.is_comptime => Some((f.name.as_str(), f)),
            _ => None,
        })
        .collect();
    let mut out: HashSet<String> = HashSet::new();
    let mut work: Vec<&Function> = comptime
        .values()
        .filter(|f| f.name.starts_with("derive_"))
        .copied()
        .collect();
    while let Some(f) = work.pop() {
        if !out.insert(f.name.clone()) {
            continue;
        }
        crate::span_visitor::for_each_expr_in_block(&f.body, &mut |e| {
            if let ExprKind::Call { callee, .. } = &e.kind {
                if let ExprKind::Identifier(n) = &callee.kind {
                    if let Some(g) = comptime.get(n.as_str()) {
                        if !out.contains(&g.name) {
                            work.push(g);
                        }
                    }
                }
            }
        });
    }
    out
}

/// Whether `.into_iter()` may consume `root` (or its field `field`, when
/// the loop iterates one) at the loop spanning `lp` in `body`: no use of it
/// that the loop can reach afterwards, and no loop or closure around the
/// loop that began before `root` was declared (a parameter is declared
/// before everything), which would reach the loop again (B-2026-11-07-30).
/// A use of another field of `root` is no use of `field`, and a use past
/// the end of a block that holds the loop and ends in `return` is not
/// reached from it.
pub(super) fn consumable_after(body: &Block, root: &str, field: Option<&str>, lp: &Span) -> bool {
    use crate::index_disjoint::{for_each_block_child, for_each_child_public, Child};
    struct Scan<'a> {
        root: &'a str,
        field: Option<&'a str>,
        lp: (usize, usize),
        declared: usize,
        later: Vec<usize>,
        reach: usize,
        around: Vec<usize>,
    }
    fn returns(e: &Expr) -> bool {
        matches!(e.kind, ExprKind::Return(_))
    }
    fn block(b: &Block, s: &mut Scan<'_>) {
        let end = b.span.offset + b.span.length;
        let ends_in_return = match (&b.final_expr, b.stmts.last()) {
            (Some(e), _) => returns(e),
            (None, Some(stmt)) => matches!(&stmt.kind, StmtKind::Expr(e) if returns(e)),
            (None, None) => false,
        };
        if ends_in_return && b.span.offset <= s.lp.0 && end >= s.lp.1 {
            s.reach = s.reach.min(end);
        }
        for stmt in &b.stmts {
            if let StmtKind::Let { pattern, .. } = &stmt.kind {
                if stmt.span.offset < s.lp.0 && pattern.binding_names().iter().any(|n| n == s.root)
                {
                    s.declared = s.declared.max(stmt.span.offset);
                }
            }
        }
        for_each_block_child(b, &mut |ch| child(ch, s));
    }
    fn child(ch: Child<'_>, s: &mut Scan<'_>) {
        let e = match ch {
            Child::Block(b) => return block(b, s),
            Child::Expr(e) => e,
        };
        let (start, end) = (e.span.offset, e.span.offset + e.span.length);
        // A loop or `match` around the loop whose pattern binds `root`
        // declares it afresh each time round.
        let binds = match &e.kind {
            ExprKind::For { pattern, .. } | ExprKind::WhileLet { pattern, .. } => {
                pattern.binding_names().iter().any(|n| n == s.root)
            }
            ExprKind::Match { arms, .. } => arms.iter().any(|arm| {
                arm.span.offset <= s.lp.0
                    && arm.span.offset + arm.span.length >= s.lp.1
                    && arm.pattern.binding_names().iter().any(|n| n == s.root)
            }),
            _ => false,
        };
        if binds && start < s.lp.0 && end >= s.lp.1 {
            s.declared = s.declared.max(start + 1);
        }
        match &e.kind {
            ExprKind::FieldAccess { object, field }
                if matches!(&object.kind, ExprKind::Identifier(n) if n == s.root)
                    && s.field.is_some_and(|f| f != field) =>
            {
                return;
            }
            ExprKind::Identifier(n) if n == s.root && start >= s.lp.1 => s.later.push(start),
            ExprKind::For { .. }
            | ExprKind::While { .. }
            | ExprKind::WhileLet { .. }
            | ExprKind::Loop { .. }
            | ExprKind::Closure { .. }
                if start < s.lp.0 && end >= s.lp.1 =>
            {
                s.around.push(start)
            }
            _ => {}
        }
        for_each_child_public(e, &mut |ch| child(ch, s));
    }
    let mut s = Scan {
        root,
        field,
        lp: (lp.offset, lp.offset + lp.length),
        declared: 0,
        later: Vec::new(),
        reach: usize::MAX,
        around: Vec::new(),
    };
    block(body, &mut s);
    s.later.iter().all(|&u| u >= s.reach) && s.around.iter().all(|&a| s.declared > a)
}

/// Each un-annotated `let name = [..];` in `body` (its name, the name's span
/// and the statement's offset), and every identifier, for
/// [`TypeChecker::offer_ref_list_annotations`].
/// `t` with each whole type name `from` written `to`.
fn word_swap(t: &str, from: &str, to: &str) -> String {
    let mut out = String::new();
    let mut word = String::new();
    for ch in t.chars().chain(std::iter::once(' ')) {
        if ch.is_alphanumeric() || ch == '_' {
            word.push(ch);
            continue;
        }
        out.push_str(if word == from { to } else { &word });
        word.clear();
        out.push(ch);
    }
    out.pop();
    out
}

/// An unannotated `let` of a list literal: its name, pattern span, statement
/// offset, and the spans of the elements (or tuple elements' parts) that are
/// not string literals, which an annotation naming `Str` would not retype.
type ListLet = (String, Span, usize, Vec<Span>);

fn list_lets(body: &Block, lets: &mut Vec<ListLet>, idents: &mut Vec<(Span, String)>) {
    use crate::index_disjoint::{for_each_block_child, for_each_child_public, Child};
    fn leaves(e: &Expr, out: &mut Vec<Span>) {
        match &e.kind {
            ExprKind::StringLit(_) => {}
            ExprKind::Tuple(parts) => parts.iter().for_each(|p| leaves(p, out)),
            _ => out.push(e.span),
        }
    }
    fn block(b: &Block, lets: &mut Vec<ListLet>, idents: &mut Vec<(Span, String)>) {
        for stmt in &b.stmts {
            if let StmtKind::Let {
                pattern,
                ty: None,
                value,
                ..
            } = &stmt.kind
            {
                if let (PatternKind::Binding(n), ExprKind::ArrayLiteral(items)) =
                    (&pattern.kind, &value.kind)
                {
                    if !items.is_empty() {
                        let mut other = Vec::new();
                        items.iter().for_each(|i| leaves(i, &mut other));
                        lets.push((n.clone(), pattern.span, stmt.span.offset, other));
                    }
                }
            }
        }
        for_each_block_child(b, &mut |ch| child(ch, lets, idents));
    }
    fn child(ch: Child<'_>, lets: &mut Vec<ListLet>, idents: &mut Vec<(Span, String)>) {
        let e = match ch {
            Child::Block(b) => return block(b, lets, idents),
            Child::Expr(e) => e,
        };
        if let ExprKind::Identifier(n) = &e.kind {
            idents.push((e.span, n.clone()));
        }
        for_each_child_public(e, &mut |ch| child(ch, lets, idents));
    }
    block(body, lets, idents);
}

/// Each identifier in `body` that is the object of an index (`words` in
/// `words[i]`), with its span, for
/// [`TypeChecker::offer_literal_list_index_annotations`].
fn indexed_idents(body: &Block, out: &mut Vec<(Span, String)>) {
    use crate::index_disjoint::{for_each_block_child, for_each_child_public, Child};
    fn child(ch: Child<'_>, out: &mut Vec<(Span, String)>) {
        let e = match ch {
            Child::Block(b) => return for_each_block_child(b, &mut |ch| child(ch, out)),
            Child::Expr(e) => e,
        };
        if let ExprKind::Index { object, .. } = &e.kind {
            if let ExprKind::Identifier(n) = &object.kind {
                out.push((object.span, n.clone()));
            }
        }
        for_each_child_public(e, &mut |ch| child(ch, out));
    }
    for_each_block_child(body, &mut |ch| child(ch, out));
}

/// Kata 2121: whether `name`, bound once in `body`, is used after `from`
/// only where a reference serves as well as a value: as the receiver of a
/// method that does not consume it (`into_*`), a field, tuple-field or
/// index base, an operand of an operator, an interpolation hole, or a
/// bare `for`'s collection. Any other use (an argument, a `let` or
/// assignment source, a block's value, a capture by a closure that is not
/// a borrowing call argument) answers no, as does a second binding of the
/// same name anywhere in the body.
fn only_read_after(body: &Block, name: &str, from: usize) -> bool {
    use crate::index_disjoint::{for_each_block_child, for_each_child_public, Child};
    struct Scan<'a> {
        name: &'a str,
        from: usize,
        binders: usize,
        uses: usize,
        reads: usize,
        arg_closures: Vec<usize>,
    }
    fn is_name(e: &Expr, s: &Scan<'_>) -> bool {
        matches!(&e.kind, ExprKind::Identifier(n) if n == s.name) && e.span.offset >= s.from
    }
    fn binds(p: &Pattern, s: &mut Scan<'_>) {
        s.binders += p.binding_names().iter().filter(|n| *n == s.name).count();
    }
    fn block(b: &Block, s: &mut Scan<'_>) {
        for stmt in &b.stmts {
            if let StmtKind::Let { pattern, .. } = &stmt.kind {
                binds(pattern, s);
            }
        }
        for_each_block_child(b, &mut |ch| child(ch, s));
    }
    fn child(ch: Child<'_>, s: &mut Scan<'_>) {
        let e = match ch {
            Child::Block(b) => return block(b, s),
            Child::Expr(e) => e,
        };
        if is_name(e, s) {
            s.uses += 1;
        }
        match &e.kind {
            ExprKind::For { pattern, .. } | ExprKind::WhileLet { pattern, .. } => binds(pattern, s),
            ExprKind::IfLet { pattern, .. } => binds(pattern, s),
            ExprKind::Match { arms, .. } => {
                for arm in arms {
                    binds(&arm.pattern, s);
                }
            }
            ExprKind::Closure {
                params,
                capture_mode,
                ..
            } => {
                // B-2026-11-15-1: a closure passed straight to a call
                // (`small.iter().map(|x| large.get(x))`) whose capture is
                // inferred or `ref` borrows what it only reads, so its uses
                // are judged like any other (its parameters count as
                // binders, so a shadowing one answers no). A closure that
                // could outlive the call (bound, returned, stored) or takes
                // its captures `own` / `mut ref` answers no.
                let borrowing = matches!(capture_mode, None | Some(CaptureMode::Ref))
                    && s.arg_closures.contains(&e.span.offset);
                if borrowing {
                    for p in params {
                        binds(&p.pattern, s);
                    }
                } else {
                    let mut inside = false;
                    for_each_child_public(e, &mut |c| {
                        if let Child::Expr(c) = c {
                            inside |= mentions(c, s.name);
                        }
                    });
                    if inside {
                        s.binders += 2;
                    }
                }
            }
            _ => {}
        }
        if let ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. } = &e.kind {
            for a in args {
                if matches!(a.value.kind, ExprKind::Closure { .. }) {
                    s.arg_closures.push(a.value.span.offset);
                }
            }
        }
        let read = |c: &Expr| is_name(c, s);
        let reads = match &e.kind {
            ExprKind::MethodCall { object, method, .. }
                if read(object) && !method.starts_with("into") =>
            {
                1
            }
            ExprKind::FieldAccess { object, .. }
            | ExprKind::TupleIndex { object, .. }
            | ExprKind::Index { object, .. } => usize::from(read(object)),
            ExprKind::Binary { left, right, .. } => {
                usize::from(read(left)) + usize::from(read(right))
            }
            ExprKind::For { iterable, .. } => usize::from(read(iterable)),
            ExprKind::InterpolatedStringLit(parts) => parts
                .iter()
                .filter(|p| matches!(p, ParsedInterpolationPart::Expr(x, _) if read(x)))
                .count(),
            _ => 0,
        };
        s.reads += reads;
        for_each_child_public(e, &mut |c| child(c, s));
    }
    fn mentions(e: &Expr, name: &str) -> bool {
        if matches!(&e.kind, ExprKind::Identifier(n) if n == name) {
            return true;
        }
        let mut found = false;
        for_each_child_public(e, &mut |c| match c {
            Child::Expr(c) => found |= mentions(c, name),
            Child::Block(b) => for_each_block_child(b, &mut |c| {
                if let Child::Expr(c) = c {
                    found |= mentions(c, name);
                }
            }),
        });
        found
    }
    let mut s = Scan {
        name,
        from,
        binders: 0,
        uses: 0,
        reads: 0,
        arg_closures: Vec::new(),
    };
    block(body, &mut s);
    s.binders == 1 && s.uses == s.reads
}

impl<'a> super::TypeChecker<'a> {
    /// design.md §10 Rules: a `defer` or `errdefer` block runs while its
    /// scope is being left, so it may not start another exit. Each `?`,
    /// `return`, and `break` or `continue` whose loop (or labeled block)
    /// is not written inside the block is refused, one diagnostic for the
    /// four. A closure in the block exits only itself; a cleanup block
    /// nested in this one reports its own exits. The control-flow graph
    /// and MIR builders lowered such an exit by running the cleanup again,
    /// without end (a stack overflow in `karac check`).
    pub(super) fn reject_cleanup_exits(&mut self, body: &Block) {
        let within = |inner: &Span, outer: &Span| {
            inner.offset >= outer.offset && inner.offset < outer.offset + outer.length.max(1)
        };
        // Where an exit may go: the bodies of loops (unlabeled `break` and
        // `continue`, or their label) and of labeled blocks.
        let mut loops: Vec<(Span, Option<String>)> = Vec::new();
        let mut labeled: Vec<(Span, String)> = Vec::new();
        let mut apart: Vec<Span> = Vec::new();
        let mut exits: Vec<(Span, Option<Option<String>>)> = Vec::new();
        crate::span_visitor::for_each_expr_in_block(body, &mut |e: &Expr| match &e.kind {
            ExprKind::While { label, body, .. }
            | ExprKind::WhileLet { label, body, .. }
            | ExprKind::For { label, body, .. }
            | ExprKind::Loop { label, body, .. } => loops.push((body.span, label.clone())),
            ExprKind::LabeledBlock { label, body, .. } => labeled.push((body.span, label.clone())),
            ExprKind::Closure { body, .. } => apart.push(body.span),
            ExprKind::Return(_) | ExprKind::Question(_) => exits.push((e.span, None)),
            ExprKind::Break { label, .. } | ExprKind::Continue { label, .. } => {
                exits.push((e.span, Some(label.clone())))
            }
            _ => {}
        });
        crate::span_visitor::for_each_stmt_in_block(body, &mut |st: &Stmt| {
            if let StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } = &st.kind {
                apart.push(body.span);
            }
        });
        for (at, target) in exits {
            if apart.iter().any(|a| within(&at, a)) {
                continue;
            }
            let inside = match &target {
                None => false,
                Some(None) => loops.iter().any(|(s, _)| within(&at, s)),
                Some(Some(l)) => {
                    loops
                        .iter()
                        .any(|(s, ll)| ll.as_deref() == Some(l.as_str()) && within(&at, s))
                        || labeled.iter().any(|(s, ll)| ll == l && within(&at, s))
                }
            };
            if !inside {
                self.type_error(
                    "a defer/errdefer block cannot leave its scope early \
                     (`?`, `return`, `break`, `continue`)"
                        .to_string(),
                    at,
                    TypeErrorKind::TypeMismatch,
                );
            }
        }
    }
}

/// Whether `body` writes through the binding `is_root` recognizes: an
/// assignment to a place projected from it (`self.n += 1`, `v[0] = x`), a
/// `mut ref` borrow of one, a `mut`-marked argument rooted at it, or a call
/// of a receiver-writing method on it (a collection's mutating builtin, or
/// one of `mut_self_methods`). Syntactic and conservative: a write it cannot
/// see by name is a method this impl does not declare.
fn body_writes_through(
    body: &Block,
    is_root: &dyn Fn(&Expr) -> bool,
    mut_self_methods: &HashSet<String>,
) -> bool {
    fn rooted(e: &Expr, is_root: &dyn Fn(&Expr) -> bool) -> bool {
        let mut t = e;
        loop {
            match &t.kind {
                ExprKind::FieldAccess { object, .. }
                | ExprKind::TupleIndex { object, .. }
                | ExprKind::Index { object, .. } => t = object,
                ExprKind::Unary {
                    op: UnaryOp::Deref,
                    operand,
                } => t = operand,
                _ => return is_root(t),
            }
        }
    }
    let mut found = false;
    crate::span_visitor::for_each_stmt_in_block(body, &mut |s| {
        if let StmtKind::Assign { target, .. } | StmtKind::CompoundAssign { target, .. } = &s.kind {
            found |= rooted(target, is_root);
        }
    });
    crate::span_visitor::for_each_expr_in_block(body, &mut |e| match &e.kind {
        ExprKind::Unary {
            op: UnaryOp::MutRef,
            operand,
        } => found |= rooted(operand, is_root),
        ExprKind::MethodCall {
            object,
            method,
            args,
            ..
        } => {
            found |= rooted(object, is_root)
                && (super::core_ref_write::MUTATING_BUILTINS.contains(&method.as_str())
                    || crate::ast::is_mutating_collection_method(method)
                    || mut_self_methods.contains(method));
            found |= args
                .iter()
                .any(|a| a.mut_marker && rooted(&a.value, is_root));
        }
        ExprKind::Call { args, .. } => {
            found |= args
                .iter()
                .any(|a| a.mut_marker && rooted(&a.value, is_root));
        }
        _ => {}
    });
    found
}

/// Whether `value`, checked at `ty`, has a list literal at a `Slice` and
/// holds only constants: literals, negated numbers, and tuples and lists of
/// them. Such a constant is static data (B-2026-12-03-25).
fn const_slice_of_constants(value: &Expr, ty: &Type) -> bool {
    fn constant(e: &Expr) -> bool {
        match &e.kind {
            ExprKind::StringLit(_)
            | ExprKind::Integer(..)
            | ExprKind::Float(..)
            | ExprKind::Bool(_)
            | ExprKind::CharLit(_) => true,
            ExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => matches!(operand.kind, ExprKind::Integer(..) | ExprKind::Float(..)),
            ExprKind::Tuple(es) | ExprKind::ArrayLiteral(es) => es.iter().all(constant),
            _ => false,
        }
    }
    fn slice_at_list(e: &Expr, ty: &Type) -> bool {
        let ExprKind::ArrayLiteral(items) = &e.kind else {
            return false;
        };
        match ty {
            Type::Slice { mutable: false, .. } => true,
            Type::Array { element, .. } => items.iter().any(|i| slice_at_list(i, element)),
            _ => false,
        }
    }
    slice_at_list(value, ty) && constant(value)
}

/// What a constant's type becomes once each list literal it holds at a
/// `Slice` is an `Array` of that literal's length (design.md § Constants).
enum ConstSliceType {
    /// No list literal sits at a `Slice`: the type as written.
    Same(String),
    /// The type with each such `Slice` an `Array`.
    Array(String),
    /// Lists at one `Slice` differ in length, so no `Array` holds them:
    /// the lengths, as written in the message (`1, 2 and 4`).
    Ragged(String),
}

fn const_slice_literal_type(ty: &TypeExpr, value: &Expr) -> ConstSliceType {
    let written = crate::formatter::render_type_expr(ty);
    // Rust's `const MAGIC: &[u8] = b"KV\n"`, which `karac fix` writes
    // `Slice[u8] = b".."`: a byte-string literal is an `Array[u8, N]`
    // (design.md § Byte and byte-string literals), so the constant is one
    // too (B-2026-11-27-98).
    if let ExprKind::ByteStringLit(bytes) = &value.kind {
        let byte_slice = matches!(&ty.kind, TypeKind::Path(p) if p.segments.len() == 1
            && p.segments[0] == "Slice"
            && matches!(p.generic_args.as_deref(), Some([GenericArg::Type(e)])
                if crate::formatter::render_type_expr(e) == "u8"));
        if byte_slice {
            return ConstSliceType::Array(format!("Array[u8, {}]", bytes.len()));
        }
        return ConstSliceType::Same(written);
    }
    let ExprKind::ArrayLiteral(items) = &value.kind else {
        return ConstSliceType::Same(written);
    };
    // `Slice[E]`, or `Array[E, N]` written either way, with its `E`.
    let (element, slice, size) = match &ty.kind {
        TypeKind::Path(p) if p.segments.len() == 1 => {
            match (p.segments[0].as_str(), p.generic_args.as_deref()) {
                ("Slice", Some([GenericArg::Type(e)])) => (e, true, None),
                ("Array", Some([GenericArg::Type(e), GenericArg::Const(n)])) => (e, false, Some(n)),
                _ => return ConstSliceType::Same(written),
            }
        }
        TypeKind::Array { element, size } => (&**element, false, Some(&**size)),
        _ => return ConstSliceType::Same(written),
    };
    let mut rows: Vec<String> = Vec::new();
    let mut changed = slice;
    for item in items {
        match const_slice_literal_type(element, item) {
            ConstSliceType::Same(t) => rows.push(t),
            ConstSliceType::Array(t) => {
                changed = true;
                rows.push(t);
            }
            ragged @ ConstSliceType::Ragged(_) => return ragged,
        }
    }
    if !changed {
        return ConstSliceType::Same(written);
    }
    let first = rows
        .first()
        .cloned()
        .unwrap_or_else(|| crate::formatter::render_type_expr(element));
    if rows.iter().any(|r| *r != first) {
        // The rows' own lengths, each list's count of items.
        let mut lengths: Vec<usize> = items
            .iter()
            .map(|i| match &i.kind {
                ExprKind::ArrayLiteral(inner) => inner.len(),
                _ => 0,
            })
            .collect();
        lengths.sort_unstable();
        lengths.dedup();
        let shown: Vec<String> = lengths.iter().map(|l| l.to_string()).collect();
        let text = match shown.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
            _ => shown.join(""),
        };
        return ConstSliceType::Ragged(text);
    }
    let length = match size {
        Some(n) if !slice => crate::formatter::render_expr(n),
        _ => items.len().to_string(),
    };
    ConstSliceType::Array(format!("Array[{first}, {length}]"))
}

/// `ty` with each `Slice[E]` a `Vec[E]`: the owning type a ragged table
/// built at run time takes (`Array[Slice[usize], 5]` is `Array[Vec[usize],
/// 5]`).
fn owned_type_text(ty: &TypeExpr) -> String {
    match &ty.kind {
        TypeKind::Path(p) if p.segments.len() == 1 => {
            match (p.segments[0].as_str(), p.generic_args.as_deref()) {
                ("Slice", Some([GenericArg::Type(e)])) => format!("Vec[{}]", owned_type_text(e)),
                ("Array", Some([GenericArg::Type(e), GenericArg::Const(n)])) => format!(
                    "Array[{}, {}]",
                    owned_type_text(e),
                    crate::formatter::render_expr(n)
                ),
                _ => crate::formatter::render_type_expr(ty),
            }
        }
        TypeKind::Array { element, size } => format!(
            "Array[{}, {}]",
            owned_type_text(element),
            crate::formatter::render_expr(size)
        ),
        _ => crate::formatter::render_type_expr(ty),
    }
}
