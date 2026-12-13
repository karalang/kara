//! Doc comment extraction + HTML rendering for `karac doc`.
//!
//! v1 MVP: walks a `ProgramTree`, collects every public-or-default item
//! that carries a `doc_comment`, and emits one HTML page per item under
//! `<output_dir>/<module_path>/<item_name>.html`. Plus a flat
//! `index.html` listing every page.
//!
//! Markdown rendering uses `pulldown-cmark` with HTML output. The
//! signature line is rendered verbatim above the prose so users see
//! `fn double(n: i64) -> i64` even before the prose explains anything.
//!
//! Deferred (follow-ups): full-site nav and `//!` module-level doc
//! comments. Cross-references (`[Vec]`-style links), per-item struct
//! field / enum variant tables, per-field / per-variant doc comments,
//! the JSON search index, and effect display in `pub fn` signatures
//! have all shipped against this skeleton.

use crate::ast::{
    EffectVerbKind, EnumDef, ExternFunction, ExternItem, Function, ImplBlock, ImplItem, Item,
    OpaqueTypeDecl, StructDef, StructField, TraitDef, TraitItem, TypeExpr, TypeKind, Variant,
    VariantKind,
};
use crate::module::{ModulePath, ProgramTree};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// Per-public-function effect summary used by the signature renderer.
/// Mirrors `effectchecker::DeclaredEffects` but flattened to what the
/// renderer actually needs — no traced origins, no `EffectSet` nesting,
/// no dependency on `effectchecker` types from inside `doc.rs`.
///
/// `effects` is the concrete (verb, resource) list. `polymorphic` is
/// `true` when the function carries `with _` (or `with fixed + _`); the
/// renderer appends a trailing ` + _` in that case.
#[derive(Debug, Clone, Default)]
pub struct EffectDisplay {
    pub effects: Vec<(EffectVerbKind, String)>,
    pub polymorphic: bool,
}

/// Map from `(module_path, function_name)` to its rendered effect set.
/// `cmd_doc` populates this from `EffectCheckResult` and passes it into
/// `build_docs`; `None` means "no effect display" (the MVP behavior).
pub type EffectsByItem = HashMap<(ModulePath, String), EffectDisplay>;

/// Result of a successful `karac doc` build: the list of HTML files
/// written, in source-order. Used by the CLI for the success summary
/// and by tests for assertions about output layout.
#[derive(Debug, Default)]
pub struct DocBuildResult {
    pub written: Vec<PathBuf>,
}

/// Errors `build_docs` can surface up to the CLI.
#[derive(Debug)]
pub enum DocBuildError {
    /// Failed to create an output directory.
    CreateDir { path: PathBuf, source: String },
    /// Failed to write an HTML file.
    WriteFile { path: PathBuf, source: String },
}

impl std::fmt::Display for DocBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DocBuildError::CreateDir { path, source } => {
                write!(
                    f,
                    "failed to create directory {}: {}",
                    path.display(),
                    source
                )
            }
            DocBuildError::WriteFile { path, source } => {
                write!(f, "failed to write {}: {}", path.display(), source)
            }
        }
    }
}

/// A compiler builtin surfaced in `karac doc` via the doc-only registry.
///
/// The builtins here (`assert` / `assert_eq` / `assert_ne`, `todo`,
/// `unreachable`, `panic`, `dbg`) are *intercept-only*: the
/// typechecker and codegen recognise them by name, and there is no stdlib
/// `#[compiler_builtin]` declaration for the renderer to walk. Their
/// signatures take an optional argument (`todo()` / `todo(msg)`)
/// or are effect-shaped in ways a single Kāra decl can't express — see
/// design.md § Compiler builtins — so a real stdlib decl is either
/// impossible or actively misleading (an under-specified arity risks
/// effect-attribution interference). Without this registry they were
/// invisible to `karac doc`. This is the "doc-only builtin-signature
/// registry" that closes that gap: it feeds the same page / index / search
/// machinery as ordinary items, but the signature and prose are authored
/// here rather than parsed from source, and the typechecker never sees them.
struct BuiltinDoc {
    name: &'static str,
    signature: &'static str,
    doc: &'static str,
}

/// The synthetic module path the builtins are grouped under in the doc
/// site (`<root>/builtins/`).
fn builtins_module_path() -> ModulePath {
    vec!["builtins".to_string()]
}

/// Module-level prose shown atop the `builtins` module index and as the
/// module-doc row on the global index.
const BUILTINS_MODULE_DOC: &str = "Compiler builtins — callable from every \
module without an `import`.\n\nThese are recognised by the compiler itself, \
not defined in stdlib source: their semantics (the `Never` bottom type, \
source-location capture, release-mode elision, the optional message) \
cannot be expressed in pure Kāra. They are documented here so `karac doc` \
and IDE tooling surface the same signatures the compiler enforces.";

/// The doc-only builtin registry. Signatures and prose are authored from
/// design.md § Compiler builtins; kept in source order matching that table.
fn builtin_docs() -> Vec<BuiltinDoc> {
    vec![
        BuiltinDoc {
            name: "assert",
            signature: "fn assert(cond: bool) with panics",
            doc: "Panics unless `cond` is `true`. Use for invariants whose \
violation indicates a bug. Carries the `panics` effect, which propagates \
to the caller's inferred effect set.\n\nAn optional second argument, a \
`String` or `Str`, is the panic message in place of `assertion failed: \
<cond>`, evaluated only when the assertion fails: `assert(n > 0, \
\"n must be positive\")`.\n\nAnnotated `#[track_caller]`: a failing \
`assert` reports the *caller's* source location, not a frame inside the \
builtin.",
        },
        BuiltinDoc {
            name: "assert_eq",
            signature: "fn assert_eq[T: PartialEq + Debug](a: T, b: T) with panics",
            doc: "Panics unless `a == b`. Requires `T: PartialEq + Debug`: \
`PartialEq` to compare, `Debug` to print both operands in the failure \
message:\n\n```\nassertion failed: a == b\n  left:  <a>\n  right: <b>\n```\n\n\
Both operands are borrowed, so neither moves, and they are checked as \
`a == b` is. An optional third argument, a `String` or `Str`, replaces the \
first line of the message, evaluated only when the assertion fails. \
Propagates `panics`; annotated `#[track_caller]` so the report points at \
the call site.",
        },
        BuiltinDoc {
            name: "assert_ne",
            signature: "fn assert_ne[T: PartialEq + Debug](a: T, b: T) with panics",
            doc: "Panics unless `a != b`. Requires `T: PartialEq + Debug`. On \
failure:\n\n```\nassertion failed: a != b\n  value: <a>\n```\n\n\
Both operands are borrowed, and checked as `a != b` is. An optional \
third argument, a `String` or `Str`, replaces the first line of the \
message. Propagates `panics`; annotated `#[track_caller]`.",
        },
        BuiltinDoc {
            name: "dbg",
            signature: "fn dbg[T: Debug](value: T) -> T",
            doc: "Prints `value` (via `Debug`) to stderr with the source \
file, line, and expression text, then returns it unchanged for inline use: \
`let y = dbg(compute(x))`.\n\nUses the transparent `debugs` effect, so it \
never changes a function's effect signature or concurrency behaviour, and \
it is **stripped from release builds** (`karac build --release`). Use \
`print` / `println` for intentional program output; `dbg` is for temporary \
developer instrumentation only.",
        },
        BuiltinDoc {
            name: "todo",
            signature: "fn todo(message: String) -> Never with panics",
            doc: "Marks unfinished code. Panics at runtime with the given \
message, or `\"not yet implemented\"` when called as `todo()` with no \
argument (the `message` argument is optional — both `todo()` and \
`todo(\"reason\")` are valid).\n\nReturns `Never`, the bottom type, so it \
type-checks in any expression position (an arm body, an `if` branch, a \
`let` initializer). Propagates `panics`; annotated `#[track_caller]`.",
        },
        BuiltinDoc {
            name: "unreachable",
            signature: "fn unreachable(message: String) -> Never with panics",
            doc: "Asserts a code path cannot be reached. Panics with the \
given message, or `\"entered unreachable code\"` when called as \
`unreachable()` (the `message` argument is optional). Returns `Never`, so \
it is valid in any expression position and satisfies the divergence \
requirement of a `let … else` block. Propagates `panics`; annotated \
`#[track_caller]`.",
        },
        BuiltinDoc {
            name: "panic",
            signature: "fn panic(message: String) -> Never with panics",
            doc: "Ends the program with the given message: a panic is for an \
unrecoverable condition, and a recoverable one returns a `Result`. The \
`message` argument is optional (`panic()` and `panic(\"reason\")` are both \
valid). Returns `Never`, so it type-checks in any expression position. \
Propagates `panics`; annotated `#[track_caller]`.",
        },
    ]
}

/// Render the doc tree for `tree` into `output_dir`. Each module produces
/// one subdirectory; each documented item in that module produces one
/// HTML page. A flat `index.html` at the root lists every page.
///
/// Items without a `doc_comment` are skipped. Items in the synthetic
/// `std.prelude` module are skipped (they're compiler-internal stubs,
/// not user-facing API).
///
/// The compiler builtins (`assert`, `todo`, `dbg`, `panic`, …) are
/// always surfaced under a synthetic `builtins` module via the doc-only
/// registry ([`builtin_docs`]) — they're callable from every project, so
/// they appear in the sidebar, global index, and search index regardless
/// of what the project itself documents.
pub fn build_docs(
    tree: &ProgramTree,
    output_dir: &Path,
    effects: Option<&EffectsByItem>,
    public_only: bool,
) -> Result<DocBuildResult, DocBuildError> {
    build_docs_with(
        tree,
        output_dir,
        effects,
        &DocOptions {
            public_only,
            ..DocOptions::default()
        },
    )
}

/// What a site other than a package's own differs in: the standard
/// library's (`karac doc --std`, [`crate::doc_std`]).
#[derive(Default)]
pub struct DocOptions {
    /// Only `pub` items and fields: a library package's surface.
    pub public_only: bool,
    /// The standard library's surface: its methods are callable without
    /// `pub`, so list them all, but only `pub` fields can be named
    /// (B-2026-12-04-72).
    pub callable_surface: bool,
    /// How a program brings an item in, shown under its signature: the
    /// `import` line, or that the prelude already has it. Given the item's
    /// module and name.
    #[allow(clippy::type_complexity)]
    pub use_note: Option<Box<dyn Fn(&ModulePath, &str) -> String>>,
    /// The parser's signature side tables for every module, when the items
    /// do not come from a module's own file.
    pub tables: Option<crate::formatter::SignatureTables>,
}

pub fn build_docs_with(
    tree: &ProgramTree,
    output_dir: &Path,
    effects: Option<&EffectsByItem>,
    opts: &DocOptions,
) -> Result<DocBuildResult, DocBuildError> {
    let public_only = opts.public_only;
    let callable_surface = opts.callable_surface;
    let mut result = DocBuildResult::default();

    create_dir_all(output_dir)?;

    // Build the cross-reference link table once. Maps every documentable
    // item name to its path relative to `output_dir`. Doc comments resolve
    // CommonMark `[Name]` and `[Name][]` references against this table; an
    // unresolved reference renders as plain text (no warning — too noisy
    // for in-progress projects). When two modules expose items with the
    // same name, the first one walked wins; this mirrors the index's
    // tie-breaker, which is sorted later anyway.
    let link_table = build_link_table(tree, public_only);

    // Pre-walk: collect `IndexEntry` for every documented item before
    // rendering any page. The sidebar (rendered into every page) needs
    // the full entry list, so we can't accumulate it during the write
    // loop the way the MVP did.
    let mut index_entries: Vec<IndexEntry> = Vec::new();
    for module in &tree.modules {
        if module.is_synthetic {
            continue;
        }
        for d in documentables(&module.items) {
            if !is_shown(d, public_only) {
                continue;
            }
            let Some(doc) = documentable_doc(d) else {
                continue;
            };
            let name = documentable_name(d).to_string();
            let module_dir = module_output_dir(output_dir, &module.path);
            let file_path = module_dir.join(format!("{name}.html"));
            index_entries.push(IndexEntry {
                module_path: module.path.clone(),
                item_name: name,
                kind: documentable_kind(d),
                relative_href: relative_href(&file_path, output_dir),
                summary: summarize_doc(&doc),
            });
        }
    }

    // A `pub import` re-exports an item at the importing module's path
    // (design.md § Re-exports: "users see it at the shorter path"), so the
    // item is listed there too, linking to its one page.
    let reexports = reexport_entries(tree, &index_entries);
    index_entries.extend(reexports);

    // Append the compiler-builtin doc entries. These are always present —
    // the builtins are callable from every module — so they surface in the
    // sidebar, global index, and search index of every generated site
    // regardless of what the project documents.
    let builtins = builtin_docs();
    let builtins_mod = builtins_module_path();
    let builtins_dir = module_output_dir(output_dir, &builtins_mod);
    for b in &builtins {
        let file_path = builtins_dir.join(format!("{}.html", b.name));
        index_entries.push(IndexEntry {
            module_path: builtins_mod.clone(),
            item_name: b.name.to_string(),
            kind: ItemKind::Function,
            relative_href: relative_href(&file_path, output_dir),
            summary: summarize_doc(b.doc),
        });
    }

    // Build the per-module doc lookup. Synthetic modules (e.g. the
    // prelude stub) are excluded — they don't have user-authored `//!`
    // doc and shouldn't show up in navigation.
    let mut module_docs: Vec<(ModulePath, Option<String>)> = tree
        .modules
        .iter()
        .filter(|m| !m.is_synthetic)
        .map(|m| (m.path.clone(), m.module_doc_comment.clone()))
        .collect();
    // The synthetic `builtins` module carries its own prose so both the
    // global index and the per-module index render an explanatory header.
    module_docs.push((builtins_mod.clone(), Some(BUILTINS_MODULE_DOC.to_string())));

    // Render pass: write item pages with the global sidebar.
    for module in &tree.modules {
        if module.is_synthetic {
            continue;
        }
        let module_dir = module_output_dir(output_dir, &module.path);
        let mut module_had_docs = false;
        // The parser keeps some of a signature's spelling (`escaping`,
        // `MutFn`, `+ CrossTask`, a parenthesised return type, a map's
        // hasher) in side tables on the parsed `Program` rather than in
        // the AST, and the tree keeps only the items. Re-read them so a
        // signature renders as written (B-2026-11-24-1).
        let tables = opts
            .tables
            .clone()
            .unwrap_or_else(|| module_signature_tables(module));

        for d in documentables(&module.items) {
            if !is_shown(d, public_only) {
                continue;
            }
            let Some(doc) = documentable_doc(d) else {
                continue;
            };
            let name = documentable_name(d).to_string();
            let kind = documentable_kind(d);
            let (signature, extras) =
                crate::formatter::with_signature_tables(tables.clone(), || {
                    let file_path = module_dir.join(format!("{name}.html"));
                    let page_dir = file_path.parent().unwrap_or(output_dir).to_path_buf();
                    (
                        render_signature(d, &module.path, effects),
                        render_item_extras(
                            d,
                            &module.items,
                            &link_table,
                            &page_dir,
                            output_dir,
                            public_only,
                            callable_surface,
                            &|ty: &str, f: &Function| {
                                effect_clause(f, &format!("{ty}.{}", f.name), &module.path, effects)
                            },
                        ),
                    )
                });

            if !module_had_docs {
                create_dir_all(&module_dir)?;
                module_had_docs = true;
            }

            let file_path = module_dir.join(format!("{name}.html"));
            let page_dir = file_path.parent().unwrap_or(output_dir).to_path_buf();
            let sidebar = render_sidebar(&index_entries, &module_docs, &page_dir, output_dir);
            let use_note = opts
                .use_note
                .as_ref()
                .map(|f| f(&module.path, &name))
                .unwrap_or_default();
            let html = render_item_page_with_links(
                &name,
                kind,
                &signature,
                &use_note,
                &doc,
                &extras,
                &sidebar,
                &link_table,
                &page_dir,
                output_dir,
            );
            std::fs::write(&file_path, &html).map_err(|e| DocBuildError::WriteFile {
                path: file_path.clone(),
                source: e.to_string(),
            })?;
            result.written.push(file_path);
        }
    }

    // Render the compiler-builtin pages under `<root>/builtins/`, then the
    // builtins module index. These reuse the same item-page / module-index
    // renderers as ordinary items — only the signature and prose come from
    // the registry instead of parsed source.
    create_dir_all(&builtins_dir)?;
    for b in &builtins {
        let file_path = builtins_dir.join(format!("{}.html", b.name));
        let sidebar = render_sidebar(&index_entries, &module_docs, &builtins_dir, output_dir);
        let html = render_item_page_with_links(
            b.name,
            ItemKind::Function,
            b.signature,
            &opts
                .use_note
                .as_ref()
                .map(|f| f(&builtins_mod, b.name))
                .unwrap_or_default(),
            b.doc,
            "", // no field/param extras for builtins
            &sidebar,
            &link_table,
            &builtins_dir,
            output_dir,
        );
        std::fs::write(&file_path, &html).map_err(|e| DocBuildError::WriteFile {
            path: file_path.clone(),
            source: e.to_string(),
        })?;
        result.written.push(file_path);
    }
    {
        let items_in_module: Vec<&IndexEntry> = index_entries
            .iter()
            .filter(|e| e.module_path == builtins_mod)
            .collect();
        let module_index_path = builtins_dir.join("index.html");
        let sidebar = render_sidebar(&index_entries, &module_docs, &builtins_dir, output_dir);
        let html = render_module_index(
            &builtins_mod,
            &items_in_module,
            Some(BUILTINS_MODULE_DOC),
            &sidebar,
            &link_table,
            &builtins_dir,
            output_dir,
        );
        std::fs::write(&module_index_path, html).map_err(|e| DocBuildError::WriteFile {
            path: module_index_path.clone(),
            source: e.to_string(),
        })?;
        result.written.push(module_index_path);
    }

    // Per-module index pages. Each non-synthetic module outside the
    // crate root that has at least one documented item or carries a
    // `//!` module doc gets its own `<module_dir>/index.html`. The
    // crate root's index is the global one written below.
    for module in &tree.modules {
        if module.is_synthetic || module.path.is_empty() {
            continue;
        }
        let items_in_module: Vec<&IndexEntry> = index_entries
            .iter()
            .filter(|e| e.module_path == module.path)
            .collect();
        if items_in_module.is_empty() && module.module_doc_comment.is_none() {
            continue;
        }
        let module_dir = module_output_dir(output_dir, &module.path);
        create_dir_all(&module_dir)?;
        let module_index_path = module_dir.join("index.html");
        let sidebar = render_sidebar(&index_entries, &module_docs, &module_dir, output_dir);
        let html = render_module_index(
            &module.path,
            &items_in_module,
            module.module_doc_comment.as_deref(),
            &sidebar,
            &link_table,
            &module_dir,
            output_dir,
        );
        std::fs::write(&module_index_path, html).map_err(|e| DocBuildError::WriteFile {
            path: module_index_path.clone(),
            source: e.to_string(),
        })?;
        result.written.push(module_index_path);
    }

    // Write the global crate-root index.
    let crate_sidebar = render_sidebar(&index_entries, &module_docs, output_dir, output_dir);
    let index_html = render_index(
        &index_entries,
        &module_docs,
        &crate_sidebar,
        &link_table,
        output_dir,
    );
    let index_path = output_dir.join("index.html");
    std::fs::write(&index_path, index_html).map_err(|e| DocBuildError::WriteFile {
        path: index_path.clone(),
        source: e.to_string(),
    })?;
    result.written.push(index_path);

    // Write the JSON search index. Always emitted (even when empty) so a
    // deployed doc site has a stable URL for client-side search to fetch.
    // Not added to `result.written` — the CLI summary counts HTML pages.
    let search_json = render_search_index(&index_entries);
    let search_path = output_dir.join("search-index.json");
    std::fs::write(&search_path, search_json).map_err(|e| DocBuildError::WriteFile {
        path: search_path,
        source: e.to_string(),
    })?;

    Ok(result)
}

/// Whether `d` gets a page. A library's docs are for its users, who see
/// only `pub` items (design.md § Visibility), so `public_only` leaves the
/// package-internal and `private` ones out; an executable's docs are for
/// the people working on it and keep every item.
fn is_shown(d: Documentable<'_>, public_only: bool) -> bool {
    if !public_only {
        return true;
    }
    match d {
        Documentable::Top(item) => match item {
            Item::Function(f) => f.is_pub,
            Item::StructDef(s) => s.is_pub,
            Item::EnumDef(e) => e.is_pub,
            Item::TraitDef(t) => t.is_pub,
            Item::ConstDecl(c) => c.is_pub,
            Item::TypeAlias(t) => t.is_pub,
            Item::DistinctType(d) => d.is_pub,
            Item::ExternFunction(e) => e.is_pub,
            Item::LayoutDef(l) => l.is_pub,
            _ => false,
        },
        Documentable::ExternBlockChild { function, .. } => function.is_pub,
        Documentable::ExternBlockOpaqueType { opaque_type, .. } => {
            matches!(opaque_type.visibility(), crate::ast::Visibility::Pub)
        }
    }
}

/// The parser's signature side tables for `module`'s own file, keyed in
/// the tree's rebased spans. Empty when the file cannot be re-read.
fn module_signature_tables(module: &crate::module::Module) -> crate::formatter::SignatureTables {
    match std::fs::read_to_string(&module.file) {
        Ok(source) => crate::formatter::SignatureTables::from_program(
            &crate::parse_items_only(&source).program,
            module.span_base,
        ),
        Err(_) => crate::formatter::SignatureTables::default(),
    }
}

/// One index entry per name a `pub import` re-exports, listed under the
/// re-exporting module (by its alias, when it has one) and linking to the
/// item's page in its defining module.
fn reexport_entries(tree: &ProgramTree, entries: &[IndexEntry]) -> Vec<IndexEntry> {
    let mut out = Vec::new();
    for module in &tree.modules {
        if module.is_synthetic {
            continue;
        }
        for import in module.imports.iter().filter(|i| i.is_pub) {
            for it in &import.items {
                let Some(target) = entries
                    .iter()
                    .find(|e| e.module_path == import.path && e.item_name == it.name)
                else {
                    continue;
                };
                let name = it.alias.clone().unwrap_or_else(|| it.name.clone());
                if entries
                    .iter()
                    .chain(out.iter())
                    .any(|e: &IndexEntry| e.module_path == module.path && e.item_name == name)
                {
                    continue;
                }
                out.push(IndexEntry {
                    module_path: module.path.clone(),
                    item_name: name,
                    kind: target.kind,
                    relative_href: target.relative_href.clone(),
                    summary: target.summary.clone(),
                });
            }
        }
    }
    out
}

fn create_dir_all(path: &Path) -> Result<(), DocBuildError> {
    std::fs::create_dir_all(path).map_err(|e| DocBuildError::CreateDir {
        path: path.to_path_buf(),
        source: e.to_string(),
    })
}

/// Map a module path (e.g. `["db", "connection"]`) to its output
/// directory under the doc root: `<root>/db/connection/`. The crate-root
/// module (empty path) renders into `<root>/` directly.
fn module_output_dir(root: &Path, path: &ModulePath) -> PathBuf {
    let mut p = root.to_path_buf();
    for seg in path {
        p.push(seg);
    }
    p
}

fn relative_href(file_path: &Path, root: &Path) -> String {
    let rel = file_path.strip_prefix(root).unwrap_or(file_path);
    rel.to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/")
}

/// Per-item kind tag rendered in the index ("fn", "struct", etc.).
#[derive(Debug, Clone, Copy)]
pub enum ItemKind {
    Function,
    Struct,
    Enum,
    Trait,
    Const,
    TypeAlias,
    DistinctType,
    ExternFn,
    ExternOpaqueType,
    Layout,
}

impl ItemKind {
    fn as_str(self) -> &'static str {
        match self {
            ItemKind::Function => "fn",
            ItemKind::Struct => "struct",
            ItemKind::Enum => "enum",
            ItemKind::Trait => "trait",
            ItemKind::Const => "const",
            ItemKind::TypeAlias => "type",
            ItemKind::DistinctType => "distinct",
            ItemKind::ExternFn => "extern fn",
            ItemKind::ExternOpaqueType => "extern type",
            ItemKind::Layout => "layout",
        }
    }
}

struct IndexEntry {
    module_path: ModulePath,
    item_name: String,
    kind: ItemKind,
    relative_href: String,
    /// One-line summary of the doc comment (markdown-stripped, first
    /// non-empty line). Used by the JSON search index so a search bar
    /// can preview match candidates without fetching each page.
    summary: String,
}

/// One documentable view in a module's source order. `Top` is a
/// top-level item; `ExternBlockChild` is one item drawn from inside an
/// `unsafe extern "ABI" { ... }` block. Each child gets its own doc
/// page exactly like the pre-block standalone `extern "ABI" fn ...;`
/// shape did, so the `///` prose on a foreign-import declaration still
/// surfaces in `karac doc`.
///
/// `block_doc` on the extern-block variants holds the enclosing
/// `ExternBlock.doc_comment` so each child page can surface the block's
/// `# Safety` contract alongside the child's own prose. Same carrier
/// the `undocumented_unsafe` lint reads (`src/unsafe_lint.rs`) — authors
/// write the safety justification once and both the lint and the
/// renderer consume it.
#[derive(Copy, Clone)]
enum Documentable<'a> {
    Top(&'a Item),
    ExternBlockChild {
        abi: &'a str,
        function: &'a ExternFunction,
        block_doc: Option<&'a str>,
    },
    ExternBlockOpaqueType {
        opaque_type: &'a OpaqueTypeDecl,
        block_doc: Option<&'a str>,
    },
}

/// Walk `items` in source order, expanding each `Item::ExternBlock`
/// into one `Documentable` per child. The block itself does not produce
/// a separate documentable view — block-level `///` prose is threaded
/// through each child's `block_doc` field and inlined at the top of the
/// child's rendered page. This makes the safety contract reachable for
/// every documented import without introducing a separate URL whose
/// naming, link-table key, and sidebar entry would all be open design
/// questions (slice 5b of the FFI hardening epic, phase-5-diagnostics.md).
fn documentables(items: &[Item]) -> Vec<Documentable<'_>> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Item::ExternBlock(block) => {
                let block_doc = block.doc_comment.as_deref();
                for ext in &block.items {
                    match ext {
                        ExternItem::Function(f) => out.push(Documentable::ExternBlockChild {
                            abi: &block.abi,
                            function: f,
                            block_doc,
                        }),
                        ExternItem::OpaqueType(o) => {
                            out.push(Documentable::ExternBlockOpaqueType {
                                opaque_type: o,
                                block_doc,
                            })
                        }
                    }
                }
            }
            _ => out.push(Documentable::Top(item)),
        }
    }
    out
}

/// Pull the effective doc-comment off a documentable, if any. Returns
/// `None` for kinds the MVP doesn't render (impl blocks, use decls,
/// etc.) and for items with no `///` prose. For extern-block children,
/// the block-level `///` prose is prepended to the child's own prose so
/// the safety contract surfaces on every documented child page. When
/// only one of the two is present, returns it borrowed without
/// allocation; when both are present, returns an owned concatenation
/// joined by a blank line so the child markdown still parses cleanly.
fn documentable_doc(d: Documentable<'_>) -> Option<Cow<'_, str>> {
    match d {
        Documentable::Top(item) => doc_for_top_item(item).map(Cow::Borrowed),
        Documentable::ExternBlockChild {
            function,
            block_doc,
            ..
        } => combine_doc(block_doc, function.doc_comment.as_deref()),
        Documentable::ExternBlockOpaqueType {
            opaque_type,
            block_doc,
        } => combine_doc(block_doc, opaque_type.doc_comment.as_deref()),
    }
}

fn doc_for_top_item(item: &Item) -> Option<&str> {
    match item {
        Item::Function(f) => f.doc_comment.as_deref(),
        Item::StructDef(s) => s.doc_comment.as_deref(),
        Item::EnumDef(e) => e.doc_comment.as_deref(),
        Item::TraitDef(t) => t.doc_comment.as_deref(),
        Item::ConstDecl(c) => c.doc_comment.as_deref(),
        Item::TypeAlias(t) => t.doc_comment.as_deref(),
        Item::DistinctType(d) => d.doc_comment.as_deref(),
        Item::ExternFunction(e) => e.doc_comment.as_deref(),
        Item::LayoutDef(l) => l.doc_comment.as_deref(),
        _ => None,
    }
}

fn combine_doc<'a>(block_doc: Option<&'a str>, own_doc: Option<&'a str>) -> Option<Cow<'a, str>> {
    match (block_doc, own_doc) {
        (None, None) => None,
        (None, Some(c)) | (Some(c), None) => Some(Cow::Borrowed(c)),
        (Some(b), Some(c)) => Some(Cow::Owned(format!("{b}\n\n{c}"))),
    }
}

fn documentable_name(d: Documentable<'_>) -> &str {
    match d {
        Documentable::Top(item) => match item {
            Item::Function(f) => &f.name,
            Item::StructDef(s) => &s.name,
            Item::EnumDef(e) => &e.name,
            Item::TraitDef(t) => &t.name,
            Item::ConstDecl(c) => &c.name,
            Item::TypeAlias(t) => &t.name,
            Item::DistinctType(d) => &d.name,
            Item::ExternFunction(e) => &e.name,
            Item::LayoutDef(l) => &l.name,
            _ => "",
        },
        Documentable::ExternBlockChild { function, .. } => &function.name,
        Documentable::ExternBlockOpaqueType { opaque_type, .. } => &opaque_type.name,
    }
}

fn documentable_kind(d: Documentable<'_>) -> ItemKind {
    match d {
        Documentable::Top(item) => match item {
            Item::Function(_) => ItemKind::Function,
            Item::StructDef(_) => ItemKind::Struct,
            Item::EnumDef(_) => ItemKind::Enum,
            Item::TraitDef(_) => ItemKind::Trait,
            Item::ConstDecl(_) => ItemKind::Const,
            Item::TypeAlias(_) => ItemKind::TypeAlias,
            Item::DistinctType(_) => ItemKind::DistinctType,
            Item::ExternFunction(_) => ItemKind::ExternFn,
            Item::LayoutDef(_) => ItemKind::Layout,
            _ => ItemKind::Function,
        },
        Documentable::ExternBlockChild { .. } => ItemKind::ExternFn,
        Documentable::ExternBlockOpaqueType { .. } => ItemKind::ExternOpaqueType,
    }
}

/// Best-effort one-line signature for an item. The MVP renders a
/// pretty-but-minimal form; full faithful round-trip rendering belongs
/// in the formatter, which this MVP intentionally does not invoke.
///
/// When `effects` is provided and the item is a `pub fn` whose entry in
/// the map is non-empty, the signature is suffixed with the rendered
/// `with <effects>` clause (e.g. ` with reads(File) writes(Stdout)`).
/// Private fns and items without an entry in the map are unchanged.
fn render_signature(
    d: Documentable<'_>,
    module_path: &[String],
    effects: Option<&EffectsByItem>,
) -> String {
    let item = match d {
        Documentable::Top(item) => item,
        Documentable::ExternBlockChild { abi, function, .. } => {
            return crate::formatter::render_extern_fn_head(function, Some(abi));
        }
        Documentable::ExternBlockOpaqueType { opaque_type, .. } => {
            return format!("extern type {}", opaque_type.name);
        }
    };
    use crate::formatter::{render_fn_head, render_generic_params, render_where_clause};
    match item {
        Item::Function(f) => {
            format!(
                "{}{}",
                render_fn_head(f),
                effect_clause(f, &f.name, module_path, effects)
            )
        }
        Item::StructDef(s) => format!(
            "struct {}{}{}",
            s.name,
            render_generic_params(&s.generic_params),
            render_where_clause(&s.where_clause)
        ),
        Item::EnumDef(e) => format!(
            "enum {}{}{}",
            e.name,
            render_generic_params(&e.generic_params),
            render_where_clause(&e.where_clause)
        ),
        Item::TraitDef(t) => {
            let supers = if t.supertraits.is_empty() {
                String::new()
            } else {
                format!(
                    ": {}",
                    t.supertraits
                        .iter()
                        .map(crate::formatter::render_trait_bound)
                        .collect::<Vec<_>>()
                        .join(" + ")
                )
            };
            format!(
                "trait {}{}{supers}{}",
                t.name,
                render_generic_params(&t.generic_params),
                render_where_clause(&t.where_clause)
            )
        }
        Item::ConstDecl(c) => format!("const {}: {}", c.name, type_repr(&c.ty)),
        Item::TypeAlias(t) => format!(
            "type {}{} = {}",
            t.name,
            render_generic_params(&t.generic_params),
            type_repr(&t.ty)
        ),
        Item::DistinctType(d) => format!(
            "distinct type {}{} = {}",
            d.name,
            render_generic_params(&d.generic_params),
            type_repr(&d.base_type)
        ),
        Item::ExternFunction(e) => crate::formatter::render_extern_fn_head(e, None),
        Item::LayoutDef(l) => format!("layout {}", l.name),
        _ => String::new(),
    }
}

/// Render the per-item structured surface that goes between the
/// signature block and the doc-comment prose. For structs this is a
/// `<dl class="fields">` of `name: TypeExpr` rows; for enums it's a
/// `<ul class="variants">` of variant declarations with their payload
/// shape (unit / tuple / struct). Returns an empty string for kinds
/// that don't carry public surface here (functions, consts, etc. — the
/// signature line already shows everything).
///
/// A struct or enum page also lists the public methods of the `impl`
/// blocks in its module and the traits it implements there; a trait page
/// lists its associated types and methods (B-2026-11-08-34).
#[allow(clippy::too_many_arguments)]
fn render_item_extras(
    d: Documentable<'_>,
    module_items: &[Item],
    link_table: &HashMap<String, String>,
    page_dir: &Path,
    doc_root: &Path,
    public_only: bool,
    callable_surface: bool,
    // The effect clause for a method of the named type (B-2026-11-24-5).
    method_clause: &dyn Fn(&str, &Function) -> String,
) -> String {
    let item = match d {
        Documentable::Top(item) => item,
        // Foreign-import declarations don't carry per-param `///` prose
        // through the parser today; matches pre-block standalone-form
        // parity. Lift if param-doc surface lands for extern fns.
        Documentable::ExternBlockChild { .. } => return String::new(),
        // Opaque foreign types have no fields, methods, or derives —
        // the signature line is the entire structural surface.
        Documentable::ExternBlockOpaqueType { .. } => return String::new(),
    };
    match item {
        Item::StructDef(s) => {
            render_struct_extras(
                s,
                link_table,
                page_dir,
                doc_root,
                public_only || callable_surface,
            ) + &render_impl_extras(
                &s.name,
                module_items,
                link_table,
                page_dir,
                doc_root,
                callable_surface,
                &|f: &Function| method_clause(&s.name, f),
            )
        }
        Item::EnumDef(e) => {
            render_enum_extras(e, link_table, page_dir, doc_root)
                + &render_impl_extras(
                    &e.name,
                    module_items,
                    link_table,
                    page_dir,
                    doc_root,
                    callable_surface,
                    &|f: &Function| method_clause(&e.name, f),
                )
        }
        Item::TraitDef(t) => render_trait_extras(t, link_table, page_dir, doc_root),
        Item::Function(f) => render_param_extras(f, link_table, page_dir, doc_root),
        _ => String::new(),
    }
}

/// The `impl` blocks in `items` whose target is the type `name`, written
/// bare or with generic arguments (`Point`, `Stack[T]`).
fn impls_for<'a>(items: &'a [Item], name: &str) -> Vec<&'a ImplBlock> {
    items
        .iter()
        .filter_map(|item| match item {
            Item::ImplBlock(imp) => match &imp.target_type.kind {
                TypeKind::Path(p) if p.segments.len() == 1 && p.segments[0] == name => Some(imp),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// One `<dt>` signature / `<dd>` prose row of a method list.
/// The method's documented parameters follow its prose, as a free
/// function's do on its own page.
fn push_method_row(
    out: &mut String,
    signature: &str,
    doc: Option<&str>,
    params: &[crate::ast::Param],
    link_table: &HashMap<String, String>,
    page_dir: &Path,
    doc_root: &Path,
) {
    out.push_str("<dt>");
    out.push_str(&html_escape(signature));
    out.push_str("</dt>\n<dd>");
    if let Some(doc) = doc {
        out.push_str(&markdown_to_html(doc, link_table, page_dir, doc_root));
    }
    out.push_str(&render_param_list(params, link_table, page_dir, doc_root));
    out.push_str("</dd>\n");
}

/// The Methods (public inherent methods) and Trait implementations
/// sections of a struct or enum page.
fn render_impl_extras(
    name: &str,
    module_items: &[Item],
    link_table: &HashMap<String, String>,
    page_dir: &Path,
    doc_root: &Path,
    callable_surface: bool,
    method_effects: &dyn Fn(&Function) -> String,
) -> String {
    let impls = impls_for(module_items, name);
    let mut out = String::new();
    let mut seen = std::collections::HashSet::new();
    let methods: Vec<&Function> = impls
        .iter()
        .filter(|imp| imp.trait_name.is_none())
        .flat_map(|imp| imp.items.iter())
        .filter_map(|it| match it {
            ImplItem::Method(f)
                if (callable_surface || f.is_pub)
                    && !(callable_surface && f.name.starts_with("__"))
                    && seen.insert(f.name.clone()) =>
            {
                Some(&**f)
            }
            _ => None,
        })
        .collect();
    if !methods.is_empty() {
        out.push_str("<h2>Methods</h2>\n<dl class=\"methods\">\n");
        for f in methods {
            let sig = crate::formatter::render_fn_head(f) + &method_effects(f);
            push_method_row(
                &mut out,
                &sig,
                f.doc_comment.as_deref(),
                &f.params,
                link_table,
                page_dir,
                doc_root,
            );
        }
        out.push_str("</dl>\n");
    }
    let trait_impls: Vec<&&ImplBlock> = impls
        .iter()
        .filter(|imp| imp.trait_name.is_some())
        .collect();
    if !trait_impls.is_empty() {
        out.push_str("<h2>Trait implementations</h2>\n<ul class=\"impls\">\n");
        for imp in trait_impls {
            out.push_str("<li>");
            out.push_str(&html_escape(&crate::formatter::render_impl_head(imp)));
            out.push_str("</li>\n");
        }
        out.push_str("</ul>\n");
    }
    out
}

/// A trait page's Associated types, Required methods and Provided methods
/// sections.
fn render_trait_extras(
    t: &TraitDef,
    link_table: &HashMap<String, String>,
    page_dir: &Path,
    doc_root: &Path,
) -> String {
    let mut out = String::new();
    let assoc: Vec<String> = t
        .items
        .iter()
        .filter_map(|it| match it {
            TraitItem::AssocType(a) => {
                let bounds = if a.bounds.is_empty() {
                    String::new()
                } else {
                    format!(
                        ": {}",
                        a.bounds
                            .iter()
                            .map(crate::formatter::render_trait_bound)
                            .collect::<Vec<_>>()
                            .join(" + ")
                    )
                };
                Some(format!(
                    "type {}{}{bounds}",
                    a.name,
                    crate::formatter::render_generic_params(&a.generic_params)
                ))
            }
            _ => None,
        })
        .collect();
    if !assoc.is_empty() {
        out.push_str("<h2>Associated types</h2>\n<ul class=\"assoc-types\">\n");
        for a in assoc {
            out.push_str("<li>");
            out.push_str(&html_escape(&a));
            out.push_str("</li>\n");
        }
        out.push_str("</ul>\n");
    }
    for (heading, provided) in [("Required methods", false), ("Provided methods", true)] {
        let methods: Vec<_> = t
            .items
            .iter()
            .filter_map(|it| match it {
                TraitItem::Method(m) if m.body.is_some() == provided => Some(m),
                _ => None,
            })
            .collect();
        if methods.is_empty() {
            continue;
        }
        out.push_str(&format!("<h2>{heading}</h2>\n<dl class=\"methods\">\n"));
        for m in methods {
            let sig = crate::formatter::render_trait_method_head(m);
            push_method_row(
                &mut out,
                &sig,
                m.doc_comment.as_deref(),
                &m.params,
                link_table,
                page_dir,
                doc_root,
            );
        }
        out.push_str("</dl>\n");
    }
    out
}

fn render_param_extras(
    f: &Function,
    link_table: &HashMap<String, String>,
    page_dir: &Path,
    doc_root: &Path,
) -> String {
    match render_param_list(&f.params, link_table, page_dir, doc_root) {
        list if list.is_empty() => list,
        list => format!("<h2>Parameters</h2>\n{list}"),
    }
}

/// A `<dl class="params">` of `params`, each with its `///` prose; empty
/// when none has any.
fn render_param_list(
    params: &[crate::ast::Param],
    link_table: &HashMap<String, String>,
    page_dir: &Path,
    doc_root: &Path,
) -> String {
    if !params.iter().any(|p| p.doc_comment.is_some()) {
        return String::new();
    }
    let mut out = String::from("<dl class=\"params\">\n");
    for p in params {
        let name = p.name().unwrap_or("_");
        out.push_str("<dt>");
        out.push_str(&html_escape(name));
        out.push_str(": ");
        out.push_str(&html_escape(&type_repr(&p.ty)));
        out.push_str("</dt>\n<dd>");
        if let Some(doc) = &p.doc_comment {
            out.push_str(&markdown_to_html(doc, link_table, page_dir, doc_root));
        }
        out.push_str("</dd>\n");
    }
    out.push_str("</dl>\n");
    out
}

fn render_struct_extras(
    s: &StructDef,
    link_table: &HashMap<String, String>,
    page_dir: &Path,
    doc_root: &Path,
    public_only: bool,
) -> String {
    // A library's reader cannot name a non-`pub` field, so its page does
    // not list one.
    let fields: Vec<_> = s
        .fields
        .iter()
        .filter(|f| !public_only || f.is_pub)
        .collect();
    if fields.is_empty() {
        return String::new();
    }
    let mut out = String::from("<h2>Fields</h2>\n<dl class=\"fields\">\n");
    for f in fields {
        out.push_str("<dt>");
        out.push_str(&html_escape(&f.name));
        out.push_str("</dt>\n<dd>");
        out.push_str(&html_escape(&type_repr(&f.ty)));
        if let Some(doc) = &f.doc_comment {
            out.push('\n');
            out.push_str(&markdown_to_html(doc, link_table, page_dir, doc_root));
        }
        out.push_str("</dd>\n");
    }
    out.push_str("</dl>\n");
    out
}

fn render_enum_extras(
    e: &EnumDef,
    link_table: &HashMap<String, String>,
    page_dir: &Path,
    doc_root: &Path,
) -> String {
    if e.variants.is_empty() {
        return String::new();
    }
    let mut out = String::from("<h2>Variants</h2>\n<ul class=\"variants\">\n");
    for v in &e.variants {
        out.push_str("<li>");
        match &v.kind {
            VariantKind::Struct(fields) if fields.iter().any(|f| f.doc_comment.is_some()) => {
                // At least one field carries a `///` — render the body as
                // a nested per-field `<dl>` so each field's prose lands
                // next to it, while keeping the `Variant { ... }` shell.
                out.push_str(&html_escape(&v.name));
                out.push_str(" {\n<dl class=\"variant-fields\">\n");
                for f in fields {
                    out.push_str("<dt>");
                    out.push_str(&html_escape(&f.name));
                    out.push_str(": ");
                    out.push_str(&html_escape(&type_repr(&f.ty)));
                    out.push_str("</dt>\n<dd>");
                    if let Some(doc) = &f.doc_comment {
                        out.push_str(&markdown_to_html(doc, link_table, page_dir, doc_root));
                    }
                    out.push_str("</dd>\n");
                }
                out.push_str("</dl>\n}");
            }
            _ => {
                // Unit / Tuple / struct-variant without any field docs:
                // keep the original inline signature line.
                out.push_str(&html_escape(&render_variant(v)));
            }
        }
        if let Some(doc) = &v.doc_comment {
            out.push('\n');
            out.push_str(&markdown_to_html(doc, link_table, page_dir, doc_root));
        }
        out.push_str("</li>\n");
    }
    out.push_str("</ul>\n");
    out
}

fn render_variant(v: &Variant) -> String {
    match &v.kind {
        VariantKind::Unit => v.name.clone(),
        VariantKind::Tuple(types) => {
            let parts = types.iter().map(type_repr).collect::<Vec<_>>().join(", ");
            format!("{}({})", v.name, parts)
        }
        VariantKind::Struct(fields) => {
            let parts = fields
                .iter()
                .map(|f: &StructField| format!("{}: {}", f.name, type_repr(&f.ty)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{} {{ {} }}", v.name, parts)
        }
    }
}

/// Rough type display. The formatter has the canonical version; the doc
/// renderer just needs something readable. Falls back to the type's
/// `{:?}` debug form when the structural cases don't match.
fn type_repr(t: &TypeExpr) -> String {
    crate::formatter::render_type_expr(t)
}

/// Shared CSS for every doc page. Defines the two-column flex layout
/// (sidebar on the left, main on the right) plus the per-element typography
/// rules used by item pages, per-module indexes, and the global index.
const SHARED_CSS: &str = r#"body { font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
        margin: 0; padding: 0; line-height: 1.5; display: flex;
        max-width: 1200px; margin-left: auto; margin-right: auto; }
aside.sidebar { width: 240px; flex-shrink: 0; padding: 1.5em 1em;
                border-right: 1px solid #eee; font-size: 0.9em;
                box-sizing: border-box; }
aside.sidebar h2 { margin: 0 0 0.5em 0; font-size: 1em; }
aside.sidebar h2 a { color: #333; text-decoration: none; }
aside.sidebar ul { list-style: none; padding-left: 1em; margin: 0.2em 0; }
aside.sidebar li { margin: 0.15em 0; }
aside.sidebar details { margin: 0.4em 0; }
aside.sidebar summary { cursor: pointer; font-family: ui-monospace, "SF Mono", Menlo, monospace;
                        font-weight: 600; }
aside.sidebar summary a { color: #333; text-decoration: none; }
aside.sidebar a:hover { text-decoration: underline; }
main { flex-grow: 1; padding: 1.5em 1.5em; min-width: 0; max-width: 800px; }
nav.local { font-size: 0.9em; margin-bottom: 1em; }
.kind { color: #888; font-size: 0.9em; }
.signature { background: #f4f4f4; padding: 0.6em 0.8em; border-radius: 4px;
             font-family: ui-monospace, "SF Mono", Menlo, monospace;
             white-space: pre-wrap; }
.fields dt, .methods dt { font-family: ui-monospace, "SF Mono", Menlo, monospace;
             font-weight: 600; margin-top: 0.4em; }
.fields dd { margin: 0 0 0.6em 1.5em;
             font-family: ui-monospace, "SF Mono", Menlo, monospace;
             color: #555; }
.methods dd { margin: 0 0 0.6em 1.5em; }
.variants li, .impls li, .assoc-types li { font-family: ui-monospace, "SF Mono", Menlo, monospace;
               margin: 0.2em 0; }
table { border-collapse: collapse; width: 100%; }
th, td { text-align: left; padding: 0.4em 0.6em; border-bottom: 1px solid #eee; }
th { background: #f4f4f4; }
.module-doc { font-size: 0.95em; color: #555; }
.crate-root-doc { margin-bottom: 1em; }
"#;

#[allow(clippy::too_many_arguments)]
fn render_item_page_with_links(
    name: &str,
    kind: ItemKind,
    signature: &str,
    use_note: &str,
    markdown: &str,
    extras_html: &str,
    sidebar_html: &str,
    link_table: &HashMap<String, String>,
    page_dir: &Path,
    doc_root: &Path,
) -> String {
    let html_body = markdown_to_html(markdown, link_table, page_dir, doc_root);
    let title_kind = kind.as_str();
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>{title_kind} {name}</title>
<style>
{SHARED_CSS}</style>
</head>
<body>
{sidebar_html}<main>
<nav class="local"><a href="index.html">← back to module index</a></nav>
<p class="kind">{title_kind}</p>
<h1>{escaped_name}</h1>
<pre class="signature">{escaped_sig}</pre>
{use_html}{html_body}{extras_html}
</main>
</body>
</html>
"#,
        escaped_name = html_escape(name),
        escaped_sig = html_escape(signature),
        use_html = if use_note.is_empty() {
            String::new()
        } else {
            format!("<p class=\"use\">{use_note}</p>\n")
        },
    )
}

/// Render the global sidebar shown on every doc page. Modules sort
/// alphabetically; items within each module sort alphabetically. A
/// module appears iff it contains at least one documented item or
/// carries a `//!` block — i.e. exactly the set of modules that have
/// a per-module `index.html` page.
///
/// All hrefs are rewritten via `relative_link` so the same logical
/// link works from a crate-root page (`Foo.html`), a deep page
/// (`../Foo.html`), or the root index itself.
fn render_sidebar(
    entries: &[IndexEntry],
    module_docs: &[(ModulePath, Option<String>)],
    page_dir: &Path,
    doc_root: &Path,
) -> String {
    let mut by_module: BTreeMap<ModulePath, Vec<&IndexEntry>> = BTreeMap::new();
    for e in entries {
        by_module.entry(e.module_path.clone()).or_default().push(e);
    }
    for v in by_module.values_mut() {
        v.sort_by(|a, b| a.item_name.cmp(&b.item_name));
    }

    // Modules that should appear in the sidebar: those with at least
    // one documented item OR a `//!` block. This matches the per-module
    // index emit condition in `build_docs`.
    let mut sidebar_modules: BTreeSet<ModulePath> = BTreeSet::new();
    for (p, doc) in module_docs {
        if !p.is_empty() && doc.is_some() {
            sidebar_modules.insert(p.clone());
        }
    }
    for e in entries {
        if !e.module_path.is_empty() {
            sidebar_modules.insert(e.module_path.clone());
        }
    }

    let crate_root_href = relative_link(page_dir, doc_root, "index.html");
    let mut s = String::new();
    s.push_str("<aside class=\"sidebar\">\n");
    s.push_str(&format!(
        "<h2><a href=\"{}\">Crate</a></h2>\n",
        html_escape(&crate_root_href)
    ));

    if let Some(root_items) = by_module.get(&Vec::<String>::new()) {
        s.push_str("<ul>\n");
        for e in root_items {
            let href = relative_link(page_dir, doc_root, &e.relative_href);
            s.push_str(&format!(
                "<li><a href=\"{}\">{}</a></li>\n",
                html_escape(&href),
                html_escape(&e.item_name)
            ));
        }
        s.push_str("</ul>\n");
    }

    for module_path in &sidebar_modules {
        let title = module_path.join(".");
        let mut module_index_rel = String::new();
        for seg in module_path {
            if !module_index_rel.is_empty() {
                module_index_rel.push('/');
            }
            module_index_rel.push_str(seg);
        }
        module_index_rel.push_str("/index.html");
        let mod_href = relative_link(page_dir, doc_root, &module_index_rel);
        s.push_str("<details open>\n");
        s.push_str(&format!(
            "<summary><a href=\"{}\">{}</a></summary>\n",
            html_escape(&mod_href),
            html_escape(&title)
        ));
        if let Some(items) = by_module.get(module_path) {
            s.push_str("<ul>\n");
            for e in items {
                let href = relative_link(page_dir, doc_root, &e.relative_href);
                s.push_str(&format!(
                    "<li><a href=\"{}\">{}</a></li>\n",
                    html_escape(&href),
                    html_escape(&e.item_name)
                ));
            }
            s.push_str("</ul>\n");
        }
        s.push_str("</details>\n");
    }

    s.push_str("</aside>\n");
    s
}

fn render_index(
    entries: &[IndexEntry],
    module_docs: &[(ModulePath, Option<String>)],
    sidebar_html: &str,
    link_table: &HashMap<String, String>,
    doc_root: &Path,
) -> String {
    let mut rows = String::new();
    let mut sorted: Vec<&IndexEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| {
        a.module_path
            .cmp(&b.module_path)
            .then(a.item_name.cmp(&b.item_name))
    });

    // Track the current module so we can emit a module-doc row before the
    // first item row of each non-root module.
    let docs_by_path: HashMap<&ModulePath, &str> = module_docs
        .iter()
        .filter_map(|(p, d)| d.as_deref().map(|s| (p, s)))
        .collect();
    let mut last_module: Option<&ModulePath> = None;

    for entry in sorted {
        if last_module != Some(&entry.module_path) {
            // Module changed — emit a module-doc row if this non-root
            // module carries a `//!`. The crate root's doc renders above
            // the table; skip it here.
            if !entry.module_path.is_empty() {
                if let Some(doc) = docs_by_path.get(&entry.module_path) {
                    let body = markdown_to_html(doc, link_table, doc_root, doc_root);
                    rows.push_str(&format!(
                        "<tr><td colspan=\"3\"><div class=\"module-doc\">{body}</div></td></tr>\n"
                    ));
                }
            }
            last_module = Some(&entry.module_path);
        }
        let mod_disp = if entry.module_path.is_empty() {
            "(crate root)".to_string()
        } else {
            entry.module_path.join(".")
        };
        rows.push_str(&format!(
            "<tr><td><code>{}</code></td><td>{}</td><td><a href=\"{}\">{}</a></td></tr>\n",
            html_escape(&mod_disp),
            entry.kind.as_str(),
            html_escape(&entry.relative_href),
            html_escape(&entry.item_name),
        ));
    }

    // Crate-root `//!` renders above the table.
    let crate_root_doc = module_docs
        .iter()
        .find(|(p, _)| p.is_empty())
        .and_then(|(_, d)| d.as_deref())
        .map(|doc| {
            let body = markdown_to_html(doc, link_table, doc_root, doc_root);
            format!("<div class=\"module-doc crate-root-doc\">{body}</div>\n")
        })
        .unwrap_or_default();

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Kāra documentation</title>
<style>
{SHARED_CSS}</style>
</head>
<body>
{sidebar_html}<main>
<h1>Kāra documentation</h1>
{crate_root_doc}<table>
<thead><tr><th>Module</th><th>Kind</th><th>Item</th></tr></thead>
<tbody>
{rows}</tbody>
</table>
</main>
</body>
</html>
"#
    )
}

/// Render the per-module `index.html` for a non-crate-root module: lists
/// only this module's items (sorted by name), with the module's `//!`
/// doc above the table when present. Includes a "back to crate root"
/// nav link computed relative to this page's directory.
#[allow(clippy::too_many_arguments)]
fn render_module_index(
    module_path: &ModulePath,
    items: &[&IndexEntry],
    module_doc: Option<&str>,
    sidebar_html: &str,
    link_table: &HashMap<String, String>,
    page_dir: &Path,
    doc_root: &Path,
) -> String {
    let title = module_path.join(".");
    let mut rows = String::new();
    let mut sorted: Vec<&&IndexEntry> = items.iter().collect();
    sorted.sort_by(|a, b| a.item_name.cmp(&b.item_name));
    for entry in sorted {
        // The IndexEntry's `relative_href` is relative to the doc root,
        // but this page lives at `<doc_root>/<module>/index.html` — for
        // an item at `<doc_root>/<module>/Foo.html` we want a bare
        // `Foo.html` link, so rewrite via `relative_link`.
        let href = relative_link(page_dir, doc_root, &entry.relative_href);
        rows.push_str(&format!(
            "<tr><td>{}</td><td><a href=\"{}\">{}</a></td></tr>\n",
            entry.kind.as_str(),
            html_escape(&href),
            html_escape(&entry.item_name),
        ));
    }

    let module_doc_html = module_doc
        .map(|doc| {
            let body = markdown_to_html(doc, link_table, page_dir, doc_root);
            format!("<div class=\"module-doc\">{body}</div>\n")
        })
        .unwrap_or_default();

    let crate_root_href = relative_link(page_dir, doc_root, "index.html");
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>module {title}</title>
<style>
{SHARED_CSS}</style>
</head>
<body>
{sidebar_html}<main>
<nav class="local"><a href="{crate_root_href}">← crate root</a></nav>
<h1>module <code>{escaped_title}</code></h1>
{module_doc_html}<table>
<thead><tr><th>Kind</th><th>Item</th></tr></thead>
<tbody>
{rows}</tbody>
</table>
</main>
</body>
</html>
"#,
        escaped_title = html_escape(&title),
    )
}

/// Render a doc-comment Markdown blob to HTML, resolving CommonMark
/// `[Name]` / `[Name][]` link references against `link_table` (item name
/// → href relative to `doc_root`). Hrefs are rewritten to be relative to
/// `page_dir` so a deep-module page can link back to a crate-root item
/// via `../Vec.html`. Unresolved references render as plain text — see
/// `build_docs` for the no-warn rationale.
fn markdown_to_html(
    input: &str,
    link_table: &HashMap<String, String>,
    page_dir: &Path,
    doc_root: &Path,
) -> String {
    use pulldown_cmark::{html, BrokenLink, CowStr, Options, Parser};
    let mut callback = |link: BrokenLink<'_>| -> Option<(CowStr<'_>, CowStr<'_>)> {
        let target_rel = link_table.get(link.reference.as_ref())?;
        let resolved = relative_link(page_dir, doc_root, target_rel);
        Some((CowStr::from(resolved), CowStr::from("")))
    };
    let parser = Parser::new_with_broken_link_callback(input, Options::all(), Some(&mut callback));
    let mut out = String::new();
    html::push_html(&mut out, parser);
    out
}

/// Compute a forward-slash relative path from `page_dir` to a target
/// expressed as a path relative to `doc_root`. Caller-side: `target_rel`
/// is the value stored in `link_table`, e.g. `"Vec.html"` or
/// `"db/connection.html"`. The result is suitable as an `href` attribute
/// in HTML — it's URL-style (always `/`) regardless of the host
/// filesystem's path separator.
fn relative_link(page_dir: &Path, doc_root: &Path, target_rel: &str) -> String {
    let target_abs = doc_root.join(target_rel);
    let from_components: Vec<_> = page_dir
        .strip_prefix(doc_root)
        .unwrap_or(Path::new(""))
        .components()
        .collect();
    let to_components: Vec<_> = target_abs
        .strip_prefix(doc_root)
        .unwrap_or(Path::new(target_rel))
        .components()
        .collect();
    // Walk past the shared prefix.
    let mut shared = 0;
    while shared < from_components.len()
        && shared < to_components.len()
        && from_components[shared] == to_components[shared]
    {
        shared += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in 0..(from_components.len() - shared) {
        parts.push("..".to_string());
    }
    for c in &to_components[shared..] {
        parts.push(c.as_os_str().to_string_lossy().into_owned());
    }
    if parts.is_empty() {
        // Self-link — degenerate but possible if a page references itself.
        ".".to_string()
    } else {
        parts.join("/")
    }
}

/// Build the cross-reference table consumed by the broken-link callback.
/// Walks every non-synthetic module in `tree` and records each
/// documentable item's name → `<module-dirs>/Item.html` (path relative
/// to the doc root). An item without a `doc_comment` has no page, so it is
/// left out and a reference to it renders as plain text.
pub(crate) fn build_link_table(tree: &ProgramTree, public_only: bool) -> HashMap<String, String> {
    let mut table: HashMap<String, (usize, String)> = HashMap::new();
    for module in &tree.modules {
        if module.is_synthetic {
            continue;
        }
        for d in documentables(&module.items) {
            if !is_shown(d, public_only) {
                continue;
            }
            let name = documentable_name(d);
            // Only a documented item gets a page; a reference to any other
            // renders as plain text (DC2), never as a link to a page that
            // is not written.
            if name.is_empty() || documentable_doc(d).is_none() {
                continue;
            }
            let mut href = String::new();
            for seg in &module.path {
                href.push_str(seg);
                href.push('/');
            }
            href.push_str(name);
            href.push_str(".html");
            // Two modules that define one name (`std.time` and the wasm
            // target's `std.web.time` both define `Duration`): a link goes
            // to the shorter path, the general module, whichever is walked
            // first.
            let depth = module.path.len();
            match table.entry(name.to_string()) {
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert((depth, href));
                }
                std::collections::hash_map::Entry::Occupied(mut o) if o.get().0 > depth => {
                    o.insert((depth, href));
                }
                std::collections::hash_map::Entry::Occupied(_) => {}
            }
        }
    }
    table.into_iter().map(|(k, (_, href))| (k, href)).collect()
}

/// The ` with ...` clause shown after a `pub` function's or method's head
/// when it declares none: the set the effect checker recorded under `key`
/// (a free fn's name, a method's `Type.method`). Empty otherwise.
fn effect_clause(
    f: &Function,
    key: &str,
    module_path: &[String],
    effects: Option<&EffectsByItem>,
) -> String {
    if !f.is_pub || f.effects.is_some() {
        return String::new();
    }
    effects
        .and_then(|map| map.get(&(module_path.to_vec(), key.to_string())))
        .and_then(format_with_clause)
        .unwrap_or_default()
}

/// Format the trailing ` with <effects>` clause for a `pub fn` signature.
/// Returns `None` when there's nothing to render (no effects and not
/// polymorphic). The leading space is part of the returned string so
/// the caller can concatenate unconditionally.
fn format_with_clause(display: &EffectDisplay) -> Option<String> {
    if display.effects.is_empty() && !display.polymorphic {
        return None;
    }
    let mut parts: Vec<String> = display
        .effects
        .iter()
        .map(|(verb, resource)| {
            if resource.is_empty() {
                effect_verb_name(verb).to_string()
            } else {
                format!("{}({resource})", effect_verb_name(verb))
            }
        })
        .collect();
    if display.polymorphic {
        parts.push("_".to_string());
    }
    // Effects are written side by side (design.md § Effects > Syntax).
    Some(format!(" with {}", parts.join(" ")))
}

fn effect_verb_name(v: &EffectVerbKind) -> &str {
    // Single source of truth for the verb→keyword spelling (`effect_render`).
    crate::effect_render::verb_keyword(v)
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Extract a one-line summary from a doc comment. Picks the first
/// non-empty line, strips leading `#` heading markers, trims whitespace.
/// Not a full markdown-to-text pass — for a search-result preview the
/// signal is the leading prose, and a perfect strip would be over-
/// engineering for v1.
fn summarize_doc(doc: &str) -> String {
    for line in doc.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Drop ATX heading markers ("# Title" → "Title") so a doc that
        // opens with `# Overview\n...` doesn't surface the hash in the
        // preview. Other markdown (bold, code spans, etc.) renders fine
        // as plain text in a search dropdown.
        let stripped = trimmed.trim_start_matches('#').trim_start();
        return stripped.to_string();
    }
    String::new()
}

/// Render the JSON search index. Schema: a JSON array of objects, one
/// per documented item, shape:
/// `{"name": "...", "kind": "...", "href": "...", "summary": "..."}`.
/// Always sorted by `(module_path, item_name)` to match the HTML index
/// for deterministic output.
fn render_search_index(entries: &[IndexEntry]) -> String {
    let mut sorted: Vec<&IndexEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| {
        a.module_path
            .cmp(&b.module_path)
            .then(a.item_name.cmp(&b.item_name))
    });
    let mut out = String::from("[");
    for (i, e) in sorted.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"name\":");
        out.push_str(&json_escape_string(&e.item_name));
        out.push_str(",\"kind\":");
        out.push_str(&json_escape_string(e.kind.as_str()));
        out.push_str(",\"module\":");
        out.push_str(&json_escape_string(&e.module_path.join(".")));
        out.push_str(",\"href\":");
        out.push_str(&json_escape_string(&e.relative_href));
        out.push_str(",\"summary\":");
        out.push_str(&json_escape_string(&e.summary));
        out.push('}');
    }
    out.push(']');
    out
}

/// Escape `s` per RFC 8259 and wrap in double quotes. Mirrors the
/// hand-rolled JSON helper in `cli.rs::json_string` — kept private here
/// rather than centralised to avoid coupling `doc.rs` to the CLI module.
fn json_escape_string(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                write!(out, "\\u{:04x}", c as u32).unwrap();
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_escape_basic() {
        assert_eq!(html_escape("a < b > c"), "a &lt; b &gt; c");
        assert_eq!(html_escape("\"x\""), "&quot;x&quot;");
        assert_eq!(html_escape("&amp;"), "&amp;amp;");
    }

    #[test]
    fn markdown_renders_paragraphs() {
        let h = markdown_to_html(
            "Hello **world**.",
            &HashMap::new(),
            Path::new(""),
            Path::new(""),
        );
        assert!(h.contains("<p>"));
        assert!(h.contains("<strong>world</strong>"));
    }

    #[test]
    fn markdown_resolves_known_link_reference() {
        // `[Vec]` shortcut reference rewrites to a real link when the
        // target name is in the table; URL is computed relative to the
        // current page directory.
        let mut table = HashMap::new();
        table.insert("Vec".to_string(), "Vec.html".to_string());
        let h = markdown_to_html(
            "See [Vec] for details.",
            &table,
            Path::new("/doc"),
            Path::new("/doc"),
        );
        assert!(h.contains("href=\"Vec.html\""), "got: {h}");
        assert!(h.contains(">Vec</a>"));
    }

    #[test]
    fn markdown_unknown_link_reference_renders_as_text() {
        // No entry → callback returns None → pulldown emits the
        // original `[Missing]` text without an anchor.
        let h = markdown_to_html(
            "See [Missing] for details.",
            &HashMap::new(),
            Path::new("/doc"),
            Path::new("/doc"),
        );
        assert!(!h.contains("<a "), "should not produce a link; got: {h}");
        assert!(h.contains("[Missing]"));
    }

    #[test]
    fn relative_link_walks_up_from_deep_module() {
        // From a page at `/doc/db/connection.html` linking to `/doc/Vec.html`,
        // the href should be `../Vec.html`.
        let href = relative_link(Path::new("/doc/db"), Path::new("/doc"), "Vec.html");
        assert_eq!(href, "../Vec.html");
    }

    #[test]
    fn render_item_page_includes_signature_and_body() {
        let html = render_item_page_with_links(
            "double",
            ItemKind::Function,
            "fn double(n: i64) -> i64",
            "",
            "Doubles its argument.",
            "",
            "",
            &HashMap::new(),
            Path::new(""),
            Path::new(""),
        );
        assert!(html.contains("<title>fn double</title>"));
        assert!(html.contains("fn double(n: i64) -&gt; i64"));
        assert!(html.contains("Doubles its argument."));
        assert!(html.contains("← back to module index"));
    }

    #[test]
    fn summarize_doc_picks_first_nonempty_line() {
        assert_eq!(summarize_doc("First line.\nSecond line."), "First line.");
        assert_eq!(summarize_doc(""), "");
        // Leading blank line skipped.
        assert_eq!(summarize_doc("\n\nReal content."), "Real content.");
        // ATX heading markers stripped — `# Overview` → `Overview`.
        assert_eq!(summarize_doc("# Overview\n\nMore."), "Overview");
        assert_eq!(summarize_doc("### Deep heading"), "Deep heading");
    }

    #[test]
    fn format_with_clause_handles_each_shape() {
        // Empty + non-polymorphic → no clause.
        let empty = EffectDisplay::default();
        assert_eq!(format_with_clause(&empty), None);

        // Single explicit effect.
        let one = EffectDisplay {
            effects: vec![(EffectVerbKind::Reads, "File".to_string())],
            polymorphic: false,
        };
        assert_eq!(
            format_with_clause(&one).as_deref(),
            Some(" with reads(File)")
        );

        // Multiple effects written side by side, in caller-provided order.
        let two = EffectDisplay {
            effects: vec![
                (EffectVerbKind::Reads, "File".to_string()),
                (EffectVerbKind::Writes, "Stdout".to_string()),
            ],
            polymorphic: false,
        };
        assert_eq!(
            format_with_clause(&two).as_deref(),
            Some(" with reads(File) writes(Stdout)")
        );

        // `with _` only.
        let poly = EffectDisplay {
            effects: Vec::new(),
            polymorphic: true,
        };
        assert_eq!(format_with_clause(&poly).as_deref(), Some(" with _"));

        // Polymorphic with fixed — `_` appears last.
        let mixed = EffectDisplay {
            effects: vec![(EffectVerbKind::Reads, "File".to_string())],
            polymorphic: true,
        };
        assert_eq!(
            format_with_clause(&mixed).as_deref(),
            Some(" with reads(File) _")
        );

        // Verb without resource (effects whose verb takes no resource —
        // `panics`, `blocks`, `suspends` — pass an empty resource string).
        let bare = EffectDisplay {
            effects: vec![(EffectVerbKind::Panics, String::new())],
            polymorphic: false,
        };
        assert_eq!(format_with_clause(&bare).as_deref(), Some(" with panics"));
    }

    #[test]
    fn json_escape_string_handles_specials() {
        assert_eq!(json_escape_string("plain"), "\"plain\"");
        assert_eq!(
            json_escape_string("with \"quotes\""),
            "\"with \\\"quotes\\\"\""
        );
        assert_eq!(json_escape_string("a\nb"), "\"a\\nb\"");
        assert_eq!(json_escape_string("a\\b"), "\"a\\\\b\"");
        // Control char below 0x20 → `\u00XX`.
        assert_eq!(json_escape_string("\x01"), "\"\\u0001\"");
    }
}
