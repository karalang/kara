//! Module-system scaffolding and graph construction for the multi-file
//! pipeline.
//!
//! Slice 1 introduced the type shape (`Module`, `ModulePath`, `ModuleGraph`,
//! `ProgramTree`). Slice 4 adds the first real population of that shape:
//! [`build_program_tree`] consumes a [`walker::WalkResult`], parses every
//! discovered file into its own `Program`, indexes the modules by path, and
//! assembles a [`ProgramTree`]. Import edges feed a [`ModuleGraph`] that
//! [`detect_cycles`] runs Tarjan's SCC over — any SCC of size > 1 (or a
//! size-1 SCC with a self-loop) is a circular module dependency and surfaces
//! as `E0223 CircularModuleDependency`.
//!
//! Slice 5 flipped the parser to emit `Item::Import` so this module now sees
//! real import edges; unresolvable paths are still silently dropped here —
//! the per-module resolver pass owns `E0112 UnknownModule` / `E0113
//! UnknownItemInModule`.
//!
//! Shape mirrors `brainstorming/brainstorming_v41.md § C1` so the plan and
//! the code agree. See `docs/design.md § Module System` for the full design.
//!
//! `ModulePath` is a plain `Vec<String>` for v1; interning is a later
//! optimization once lookup / clone becomes a hotspot.

use crate::ast::{ExternItem, ImportDecl, ImportItem, Item, Program, Visibility};
use crate::parser::ParseError;
use crate::prelude;
use crate::token::Span;
use crate::walker::{self, WalkResult};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Handle into `ProgramTree::modules`. Cheap to copy; stable across a single
/// compilation.
pub type ModuleId = usize;

/// Dotted module path, e.g. `["db", "connection"]` for `src/db/connection.kara`.
pub type ModulePath = Vec<String>;

/// One Kāra source file, parsed but not yet resolved.
///
/// The `items` vector holds the top-level items as produced by the parser,
/// and `imports` is a side-table of `import` declarations extracted from those
/// items for faster dependency-graph construction. Keeping both lets each
/// phase iterate items directly while the module graph builder walks only the
/// imports.
#[derive(Debug, Clone)]
pub struct Module {
    pub id: ModuleId,
    pub path: ModulePath,
    pub file: PathBuf,
    pub items: Vec<Item>,
    pub imports: Vec<ImportDecl>,
    /// Joined `//!` doc-comment text at the top of the source file.
    /// `None` for files with no leading `//!` lines and for the
    /// synthetic prelude module.
    pub module_doc_comment: Option<String>,
    pub is_test_file: bool,
    /// `true` for the compiler-injected `std.prelude` placeholder added by
    /// CR-24 slice 8. Per-module passes (resolver, typechecker) skip
    /// synthetic modules so the placeholder's stub items never participate
    /// in inference; cross-module lookups continue to see them.
    pub is_synthetic: bool,
    /// Set by `build_program_tree_with(BuildTreeOpts { merge_test_companions:
    /// true, .. })`. When `Some(n)`, items[..n] originated from the
    /// production sibling and items[n..] originated from the merged test
    /// companion (`_test.kara`). When `None`, no test companion was merged.
    /// The `karac test` runner walks items[n..] for `test_*`-prefixed
    /// functions to discover tests.
    pub test_items_start: Option<usize>,
    /// Path to the `_test.kara` file when `test_items_start` is set. Test
    /// failures use this for the `location.file` field so diagnostics point
    /// at the test source, not the production sibling.
    pub test_file: Option<PathBuf>,
    /// `Some(pkg)` when this module belongs to a resolved dependency package
    /// (cross-package module loading, phase-5 line 898); `None` for the root
    /// package's own modules and for synthetic stdlib modules. Dependency
    /// modules are registered in `ModuleGraph::by_path` under paths prefixed
    /// with the package name (`["http", "client"]`), and their own `import`
    /// declarations are rewritten at tree-build time to carry the prefix, so
    /// every downstream pass sees one self-consistent flat namespace. The
    /// resolver reads this field to enforce cross-package visibility (only
    /// `pub` items are importable from another package).
    pub package: Option<String>,
    /// What every span offset of `items` adds to its offset in `file`: each
    /// module's spans are rebased into a disjoint range of the tree (#46), so
    /// an edit a diagnostic carries is an offset into the file only after
    /// this is taken off. `0` for the first module and synthetic ones.
    pub span_base: usize,
    /// Where a merged test companion's spans start, past the production
    /// file's, before `span_base` is added: the two files' offsets would
    /// otherwise overlap, and nothing could tell which file a diagnostic's
    /// span is in (B-2026-10-31-1). `0` when no companion was merged into a
    /// production sibling.
    pub test_span_base: usize,
    /// The file's `Program::unsuffixed_u128_literals` marks, kept with the
    /// items: a per-module `Program` rebuilt from `items` alone lost them,
    /// so an unsuffixed literal past `i128::MAX` in an imported module read
    /// as an explicit `u128` (the bare-numeric mend proof rewrote it, #122).
    /// Keys shift with the items' spans (`test_span_base`, then `span_base`).
    pub unsuffixed_u128_literals: rustc_hash::FxHashSet<crate::resolver::SpanKey>,
}

/// Directed importer → importee edges plus a path-to-id index.
///
/// Edges are collected during the file walker / resolver's first pass and
/// feed Tarjan's SCC for cycle detection (`E0223 CircularModuleDependency`).
#[derive(Debug, Clone, Default)]
pub struct ModuleGraph {
    pub edges: Vec<(ModuleId, ModuleId)>,
    pub by_path: HashMap<ModulePath, ModuleId>,
    /// The edges only a merged test companion's imports make. A test file
    /// is a leaf nothing imports, so they close no cycle (design.md §
    /// Colocated tests; example:litesql's `stmt_test` importing `conn`).
    pub test_only_edges: std::collections::HashSet<(ModuleId, ModuleId)>,
}

impl ModuleGraph {
    pub fn new() -> Self {
        ModuleGraph::default()
    }

    pub fn lookup(&self, path: &[String]) -> Option<ModuleId> {
        self.by_path.get(path).copied()
    }

    /// Append an import edge. Duplicate edges are permitted — Tarjan's SCC
    /// doesn't care, and filtering during collection would cost O(E) per
    /// insert without benefit.
    pub fn add_edge(&mut self, importer: ModuleId, importee: ModuleId) {
        self.edges.push((importer, importee));
    }
}

/// A whole Kāra project: every `.kara` file parsed into a `Module`, plus the
/// import graph that connects them. `root` is the entry module — the file
/// containing `main.kara` (binary) or `lib.kara` (library).
#[derive(Debug, Clone)]
pub struct ProgramTree {
    pub modules: Vec<Module>,
    pub root: ModuleId,
    pub graph: ModuleGraph,
    /// Phase-10 `#[target(...)]`: item name → rendered target spec for
    /// every item `target::filter_inactive_items` removed while the tree
    /// was built (merged across modules). Resolver sessions adopt this
    /// via `with_tree` so references to filtered items report "not
    /// available on target X".
    pub target_tombstones: std::collections::HashMap<String, String>,
    /// Per-module fallout of design.md's second wildcard-precedence rule:
    /// "two wildcards that both expose the same name are not an error at the
    /// import site. The name becomes ambiguous and produces a compile error
    /// **at the use site**". [`expand_wildcard_imports`] binds neither
    /// candidate and records `name -> [module path, …]` here instead;
    /// `Resolver::with_tree` adopts the importing module's entry and turns a
    /// use of such a name into `E0124 AmbiguousWildcardImport` rather than
    /// `E0100 undefined name`. Empty for every module without a collision.
    pub wildcard_ambiguities:
        std::collections::HashMap<ModuleId, std::collections::HashMap<String, Vec<String>>>,
    /// Per dependency (by its registered import name), the renames its own
    /// imports took ([`DepPackageWalk::renames`]). The tree's modules carry
    /// the renamed paths already; a pass that re-parses a dependency's file
    /// applies them with [`ProgramTree::rename_dependency_import`].
    pub import_renames: std::collections::HashMap<String, Vec<(String, String)>>,
    /// The package's modules that only other platforms' files define, with
    /// those platforms' suffixes ([`crate::walker::WalkResult::elsewhere`]).
    pub elsewhere: HashMap<ModulePath, Vec<&'static str>>,
    /// Per package (`None` for the root, else the dependency's name), the
    /// registered import names of the packages it may import: those its
    /// own manifest declares, and itself. A package absent here is not
    /// checked (B-2026-11-17-38).
    pub dependency_scope: HashMap<Option<String>, std::collections::HashSet<String>>,
    /// Registered import name -> package name, for every dependency merged
    /// into the tree.
    pub dependency_packages: HashMap<String, String>,
}

impl ProgramTree {
    pub fn module(&self, id: ModuleId) -> &Module {
        &self.modules[id]
    }

    /// Rename the first segment of an import `path` written in dependency
    /// module `m`'s source to the import name that dependency is registered
    /// under, as the tree builder did. A path into `m`'s own package is left
    /// alone.
    pub fn rename_dependency_import(&self, m: &Module, path: &mut [String]) {
        let (Some(pkg), Some(first)) = (m.package.as_ref(), path.first()) else {
            return;
        };
        let intra = self
            .modules
            .iter()
            .any(|o| o.path.len() > 1 && o.path[0] == *pkg && o.path[1] == *first);
        if intra {
            return;
        }
        if let Some((_, registered)) = self
            .import_renames
            .get(pkg)
            .and_then(|r| r.iter().find(|(written, _)| written == first))
        {
            path[0] = registered.clone();
        }
    }
}

// ── Parse-time errors ───────────────────────────────────────────

/// Parse errors surfaced for one specific module file. The CLI formats these
/// per-file so the user sees diagnostics grouped by source.
#[derive(Debug, Clone)]
pub struct ModuleParseErrors {
    pub file: PathBuf,
    pub errors: Vec<ParseError>,
    /// The parse's machine-applicable edits, keyed by the diagnostic's
    /// span (`ParseResult::fix_edits`, `fix_diffs`), so a package's check
    /// reports the fixes a lone file's does (B-2026-11-21-74).
    pub fix_edits: rustc_hash::FxHashMap<crate::resolver::SpanKey, crate::resolver::TextEdit>,
    pub fix_diffs: rustc_hash::FxHashMap<crate::resolver::SpanKey, Vec<crate::resolver::TextEdit>>,
}

/// Output of [`build_program_tree`]: the assembled tree plus any per-file
/// parse errors collected along the way. Parse errors are non-fatal for tree
/// construction — we continue building so the graph covers as much of the
/// project as possible and downstream phases can emit cleaner cascades.
#[derive(Debug)]
pub struct BuildTreeOk {
    pub tree: ProgramTree,
    pub parse_errors: Vec<ModuleParseErrors>,
}

/// One resolved dependency package's walked source set, ready to merge into
/// the root project's [`ProgramTree`] (cross-package module loading, phase-5
/// line 898). `name` is the package name from the dependency graph — the
/// first segment user code writes in `import <name>.…` — and `walked` is the
/// output of running [`walker::walk_project`] against the dependency's own
/// package root. The caller (CLI) validates that the dependency is a library
/// (`EntryKind::Lib`) before constructing this.
#[derive(Debug, Clone)]
pub struct DepPackageWalk {
    pub name: String,
    /// The path segment the package's modules are registered under: the
    /// root package's `alias` for it, else its `[package].import`, else its
    /// name with `-` mapped to `_` (design.md § Packages and manifests).
    pub import_name: String,
    /// `(written, registered)`: an import name this package's own source
    /// uses for one of ITS dependencies that differs from the name that
    /// dependency is registered under (its own `alias` for it, say). Each
    /// import whose first segment is `written` is rewritten to `registered`.
    pub renames: Vec<(String, String)>,
    /// The import names of the packages this one declares in its own
    /// manifest, as registered; `None` when no manifest was read, which
    /// leaves its imports of other packages unchecked (B-2026-11-17-38).
    pub declares: Option<Vec<String>>,
    /// Whether the root package's manifest declares this one. A package it
    /// reaches only through another is not its to import.
    pub direct: bool,
    pub walked: WalkResult,
}

/// Each dependency's `[link]` table joins the program's, every package's
/// libraries before those of the packages it depends on (design.md §
/// Linking foreign libraries, review-thread ruling 2026-12-02; example:litesql,
/// whose demo could not call the `sqlite3` its library links).
fn install_dependency_links(deps: &[DepPackageWalk]) {
    // Depth-first over `declares`, each package after everything it
    // depends on; reversed, each comes before them.
    fn visit<'a>(
        d: &'a DepPackageWalk,
        deps: &'a [DepPackageWalk],
        seen: &mut std::collections::HashSet<&'a str>,
        out: &mut Vec<&'a DepPackageWalk>,
    ) {
        if !seen.insert(d.import_name.as_str()) {
            return;
        }
        for name in d.declares.iter().flatten() {
            if let Some(next) = deps.iter().find(|x| &x.import_name == name) {
                visit(next, deps, seen, out);
            }
        }
        out.push(d);
    }
    let mut seen = std::collections::HashSet::new();
    let mut order = Vec::new();
    for d in deps.iter().filter(|d| d.direct) {
        visit(d, deps, &mut seen, &mut order);
    }
    for d in deps {
        visit(d, deps, &mut seen, &mut order);
    }
    for d in order.into_iter().rev() {
        let Some(root) = d.walked.src_dir.parent() else {
            continue;
        };
        let Ok(m) = crate::manifest::load_from_root(root) else {
            continue;
        };
        let paths: Vec<String> = m
            .link_search_paths
            .iter()
            .map(|p| {
                let p = std::path::Path::new(p);
                if p.is_absolute() {
                    p.display().to_string()
                } else {
                    root.join(p).display().to_string()
                }
            })
            .collect();
        crate::target::extend_native_link_config(&d.name, &m.link_libs, &paths);
    }
}

/// Per-call options for tree construction.
#[derive(Debug, Clone, Copy, Default)]
pub struct BuildTreeOpts {
    /// When `true`, `_test.kara` files in the [`WalkResult`] are merged into
    /// their production sibling's [`Module`] entry (production items first,
    /// then test items). The merged module records `test_items_start` so the
    /// `karac test` runner can identify which top-level functions originated
    /// from the test companion. When `false` (default — used by `karac
    /// build`), test files reach this function only when the walker was
    /// invoked with `WalkerOpts::include_tests = true`; if both are false
    /// no test files appear at all.
    pub merge_test_companions: bool,
    /// Give the overlay's module span base 0, the others theirs after it,
    /// so the editor's buffer offsets are the tree's own for that module
    /// (B-2026-11-17-71). The order is otherwise the walk's.
    pub overlay_first: bool,
}

/// Fatal errors that stop tree construction entirely.
#[derive(Debug)]
pub enum BuildTreeError {
    /// Filesystem read failed for a specific source file.
    Io { path: PathBuf, error: String },
    /// `src/` exists but contains no compilable `.kara` files after platform
    /// / test filtering. Not buildable — there's nothing to compile.
    EmptyProject { src_dir: PathBuf },
    /// Neither `src/main.kara` nor `src/lib.kara` was found. A Kāra package
    /// must declare one entry file or the other.
    NoEntryFile { src_dir: PathBuf },
}

impl BuildTreeError {
    /// Diagnostic code, when one is assigned. Slice 4 does not reserve codes
    /// for the tree-build layer — these surface through the generic CLI
    /// bucket like walker errors do.
    pub fn code(&self) -> Option<&'static str> {
        None
    }
}

impl std::fmt::Display for BuildTreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildTreeError::Io { path, error } => {
                write!(f, "cannot read `{}`: {}", path.display(), error)
            }
            BuildTreeError::EmptyProject { src_dir } => write!(
                f,
                "`{}` contains no compilable `.kara` files. Add `src/main.kara` or `src/lib.kara`.",
                src_dir.display(),
            ),
            BuildTreeError::NoEntryFile { src_dir } => write!(
                f,
                "`{}` has no entry file. A Kāra package needs either `src/main.kara` (binary) or `src/lib.kara` (library).",
                src_dir.display(),
            ),
        }
    }
}

// ── Tree construction ───────────────────────────────────────────

/// Parse every file in `walked` into its own `Program`, build the
/// [`ProgramTree`], and collect import edges into [`ModuleGraph`]. Does not
/// run [`detect_cycles`] — that's the caller's job so per-file parse errors
/// can be reported before cycle detection kicks in (a cycle report that
/// races unresolved imports reads badly).
pub fn build_program_tree(walked: &WalkResult) -> Result<BuildTreeOk, BuildTreeError> {
    build_program_tree_with(walked, BuildTreeOpts::default())
}

/// As [`build_program_tree`] but with explicit per-call options. Used by
/// `karac test` (with `merge_test_companions: true`) to fold each
/// `_test.kara` file's items into its production sibling so resolver and
/// typechecker see one logical module per directory entry.
pub fn build_program_tree_with(
    walked: &WalkResult,
    opts: BuildTreeOpts,
) -> Result<BuildTreeOk, BuildTreeError> {
    build_program_tree_with_deps(walked, &[], opts)
}

/// As [`build_program_tree_with`] but merging resolved dependency packages
/// into the tree (cross-package module loading, phase-5 line 898).
///
/// Each dependency's modules are registered under package-prefixed paths —
/// dep `http`'s `src/client.kara` becomes module `["http", "client"]`, and
/// its `src/lib.kara` entry becomes `["http"]` (so `import http.Item`
/// reaches items hoisted from the dep's `lib.kara`, per design.md § Package
/// name in paths). Dependency modules' own `import` declarations are
/// rewritten in place to carry the prefix whenever they reference the dep's
/// own module tree, so intra-dep imports keep working unmodified in source.
///
/// Shadowing follows design.md § Resolution order: if the root package has
/// any module whose first path segment equals a dependency's import name,
/// that dependency is skipped entirely — the local module wins and the
/// external package is reachable only through an `alias` in `kara.toml`.
pub fn build_program_tree_with_deps(
    walked: &WalkResult,
    deps: &[DepPackageWalk],
    opts: BuildTreeOpts,
) -> Result<BuildTreeOk, BuildTreeError> {
    build_program_tree_with_overlay(walked, deps, opts, None)
}

/// As [`build_program_tree_with_deps`], with one file's text taken from
/// `overlay` instead of the disk: the editor's buffer for that file, which
/// may not be saved yet (B-2026-11-05-15). Matched by canonical path.
pub fn build_program_tree_with_overlay(
    walked: &WalkResult,
    deps: &[DepPackageWalk],
    opts: BuildTreeOpts,
    overlay: Option<(&Path, &str)>,
) -> Result<BuildTreeOk, BuildTreeError> {
    let overlay = overlay.map(|(p, text)| {
        (
            fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()),
            text,
        )
    });
    if walked.modules.is_empty() {
        return Err(BuildTreeError::EmptyProject {
            src_dir: walked.src_dir.clone(),
        });
    }
    if walked.entry == walker::EntryKind::None {
        return Err(BuildTreeError::NoEntryFile {
            src_dir: walked.src_dir.clone(),
        });
    }

    // Parse every walked file once. The parsed records buffer module data
    // before we decide whether to merge test companions into their siblings.
    struct ParsedFile {
        path: ModulePath,
        file: PathBuf,
        items: Vec<Item>,
        imports: Vec<ImportDecl>,
        module_doc_comment: Option<String>,
        role: walker::ModuleRole,
        unsuffixed_u128_literals: rustc_hash::FxHashSet<crate::resolver::SpanKey>,
    }
    let mut parsed_files: Vec<ParsedFile> = Vec::with_capacity(walked.modules.len());
    let mut parse_errors: Vec<ModuleParseErrors> = Vec::new();
    for w in &walked.modules {
        let buffer = overlay.as_ref().and_then(|(p, text)| {
            (fs::canonicalize(&w.file).as_ref().unwrap_or(&w.file) == p).then(|| text.to_string())
        });
        let source = match buffer {
            Some(text) => text,
            None => fs::read_to_string(&w.file).map_err(|e| BuildTreeError::Io {
                path: w.file.clone(),
                error: e.to_string(),
            })?,
        };
        let mut parsed = crate::parse_items_only(&source);
        // A block's `const` is marked by span on the file's own parse, which
        // a module keeps no copy of: it becomes its module-scope constant
        // here, as `desugar_program` makes it for a lone file
        // (B-2026-11-08-60). Read later from the module's items, the mark
        // was gone and the `const` a binding (B-2026-11-24-12).
        crate::block_consts::hoist_block_consts(&mut parsed.program);
        // `import std.io.{File as F};` names a global under another name: the
        // module's uses of `F` become `File`, as in a lone file
        // (B-2026-11-23-14).
        crate::prelude::alias_library_globals(&mut parsed.program);
        let imports = extract_imports(&parsed.program);
        if !parsed.errors.is_empty() {
            parse_errors.push(ModuleParseErrors {
                file: w.file.clone(),
                errors: parsed.errors.clone(),
                fix_edits: parsed.fix_edits.clone(),
                fix_diffs: parsed.fix_diffs.clone(),
            });
        }
        parsed_files.push(ParsedFile {
            path: w.path.clone(),
            file: w.file.clone(),
            items: parsed.program.items,
            imports,
            module_doc_comment: parsed.program.module_doc_comment,
            role: w.role,
            unsuffixed_u128_literals: parsed.program.unsuffixed_u128_literals,
        });
    }

    let mut modules: Vec<Module> = Vec::with_capacity(parsed_files.len());
    let mut by_path: HashMap<ModulePath, ModuleId> = HashMap::new();
    let mut root: Option<ModuleId> = None;

    if opts.merge_test_companions {
        // Group by path: at most one production file and at most one test
        // companion per path in v1. When both are present, the production
        // file's items come first and the test items are appended.
        let mut production_idx: HashMap<ModulePath, usize> = HashMap::new();
        let mut test_idx: HashMap<ModulePath, usize> = HashMap::new();
        for (i, pf) in parsed_files.iter().enumerate() {
            if pf.role == walker::ModuleRole::Test {
                test_idx.insert(pf.path.clone(), i);
            } else {
                production_idx.insert(pf.path.clone(), i);
            }
        }

        // Emit one merged Module per unique path. Iterate the original walk
        // order so module IDs stay stable for tests that depend on
        // declaration order.
        let mut emitted: HashMap<ModulePath, ()> = HashMap::new();
        for pf in &parsed_files {
            if emitted.contains_key(&pf.path) {
                continue;
            }
            emitted.insert(pf.path.clone(), ());
            let id = modules.len();

            let prod = production_idx.get(&pf.path).map(|&i| &parsed_files[i]);
            let test = test_idx.get(&pf.path).map(|&i| &parsed_files[i]);

            let mut test_span_base = 0;
            let (
                file,
                mut items,
                mut imports,
                module_doc_comment,
                is_entry,
                test_items_start,
                test_file,
                unsuffixed_u128_literals,
            ) =
                match (prod, test) {
                    (Some(p), Some(t)) => {
                        let mut items = p.items.clone();
                        let prod_count = items.len();
                        // A test companion legitimately re-declares imports its
                        // production sibling already has — each file states its
                        // own imports, and the natural companion imports the
                        // same helpers the code under test uses. Exact
                        // re-imports (same module path, same source name, same
                        // binding) are deduped here so the merged module does
                        // not trip E0101 duplicate-definition; a same-binding
                        // import from a *different* path or source name is kept
                        // and surfaces as the genuine conflict it is.
                        let prod_bound: std::collections::HashSet<(&[String], &str, Option<&str>)> =
                            p.imports
                                .iter()
                                .flat_map(|d| {
                                    d.items.iter().map(|ii| {
                                        (d.path.as_slice(), ii.name.as_str(), ii.alias.as_deref())
                                    })
                                })
                                .collect();
                        // A companion shares its sibling's module path, so an
                        // import naming *that same module* is a no-op once the two
                        // files are merged — those items are already in scope.
                        // Left in, the import resolves back to the merged module
                        // itself, `collect_import_edges` records a self-edge, and
                        // Tarjan reports a bogus size-1-SCC-with-self-loop cycle
                        // (`thing → thing`, E0223). That is what made the
                        // idiomatic `foo.kara` / `foo_test.kara` layout unusable
                        // under `karac test` while `karac build` — which skips
                        // companions entirely — accepted the same package.
                        // Dropped rather than diagnosed: the identical import is
                        // meaningful when the companion is checked as a standalone
                        // file, so it is the merge that makes it redundant, not
                        // the source.
                        let own_path = pf.path.as_slice();
                        let is_self_import = |path: &[String], name: &str| -> bool {
                            // `import thing.double;` from module `thing`, and
                            // `import db.connection;` from module `db.connection`.
                            path == own_path
                                || (path.len() + 1 == own_path.len()
                                    && own_path.starts_with(path)
                                    && own_path[path.len()].as_str() == name)
                        };
                        let dedup_import = |d: &ImportDecl| -> Option<ImportDecl> {
                            let kept: Vec<ImportItem> = d
                                .items
                                .iter()
                                .filter(|ii| {
                                    !is_self_import(d.path.as_slice(), ii.name.as_str())
                                        && !prod_bound.contains(&(
                                            d.path.as_slice(),
                                            ii.name.as_str(),
                                            ii.alias.as_deref(),
                                        ))
                                })
                                .cloned()
                                .collect();
                            if kept.is_empty() && !d.is_wildcard {
                                None
                            } else {
                                // A wildcard is still unexpanded here (the tree is
                                // mid-build), so its empty `items` means "not yet
                                // filled in", not "everything was deduped away".
                                Some(ImportDecl {
                                    items: kept,
                                    ..d.clone()
                                })
                            }
                        };
                        // The companion's spans move past the sibling's, so the
                        // two files' offsets stay apart in the merged module.
                        let mut prod_end = 0;
                        for it in &mut items {
                            crate::span_visitor::visit_item_spans_mut(it, &mut |sp| {
                                prod_end = prod_end.max(sp.offset + sp.length);
                            });
                        }
                        test_span_base = prod_end + 1;
                        let shift = |mut it: Item| {
                            crate::span_visitor::visit_item_spans_mut(&mut it, &mut |sp| {
                                sp.offset += test_span_base;
                            });
                            it
                        };
                        items.extend(t.items.iter().filter_map(|it| match it {
                            Item::Import(d) => dedup_import(d).map(|d| shift(Item::Import(d))),
                            other => Some(shift(other.clone())),
                        }));
                        let mut imports = p.imports.clone();
                        imports.extend(t.imports.iter().filter_map(dedup_import).map(
                            |d| match shift(Item::Import(d)) {
                                Item::Import(d) => d,
                                _ => unreachable!(),
                            },
                        ));
                        let mut marks = p.unsuffixed_u128_literals.clone();
                        marks.extend(
                            t.unsuffixed_u128_literals
                                .iter()
                                .map(|k| crate::resolver::SpanKey(k.0 + test_span_base, k.1)),
                        );
                        (
                            p.file.clone(),
                            items,
                            imports,
                            p.module_doc_comment.clone(),
                            p.role == walker::ModuleRole::Entry,
                            Some(prod_count),
                            Some(t.file.clone()),
                            marks,
                        )
                    }
                    (Some(p), None) => (
                        p.file.clone(),
                        p.items.clone(),
                        p.imports.clone(),
                        p.module_doc_comment.clone(),
                        p.role == walker::ModuleRole::Entry,
                        None,
                        None,
                        p.unsuffixed_u128_literals.clone(),
                    ),
                    (None, Some(t)) => (
                        t.file.clone(),
                        t.items.clone(),
                        t.imports.clone(),
                        t.module_doc_comment.clone(),
                        false,
                        Some(0),
                        Some(t.file.clone()),
                        t.unsuffixed_u128_literals.clone(),
                    ),
                    (None, None) => unreachable!("path emitted with no parsed file"),
                };
            // Drop unused `mut` warnings.
            let _ = (&mut items, &mut imports);

            let module = Module {
                id,
                path: pf.path.clone(),
                file,
                items,
                imports,
                module_doc_comment,
                is_test_file: prod.is_none() && test.is_some(),
                is_synthetic: false,
                test_items_start,
                test_file,
                package: None,
                span_base: 0,
                test_span_base,
                unsuffixed_u128_literals,
            };
            if is_entry && module.path.is_empty() {
                root = Some(id);
            }
            by_path.entry(module.path.clone()).or_insert(id);
            modules.push(module);
        }
    } else {
        // Default path: one Module per parsed file, exactly as before.
        for (id, pf) in parsed_files.iter().enumerate() {
            let is_entry = pf.role == walker::ModuleRole::Entry;
            let module = Module {
                id,
                path: pf.path.clone(),
                file: pf.file.clone(),
                items: pf.items.clone(),
                imports: pf.imports.clone(),
                module_doc_comment: pf.module_doc_comment.clone(),
                is_test_file: pf.role == walker::ModuleRole::Test,
                is_synthetic: false,
                test_items_start: None,
                test_file: None,
                package: None,
                span_base: 0,
                test_span_base: 0,
                unsuffixed_u128_literals: pf.unsuffixed_u128_literals.clone(),
            };
            if is_entry && module.path.is_empty() {
                root = Some(id);
            }
            by_path.entry(module.path.clone()).or_insert(id);
            modules.push(module);
        }
    }

    // Cross-package module loading (phase-5 line 898): merge each resolved
    // dependency package's modules into the tree under package-prefixed
    // paths. Root-package modules were registered in `by_path` first, so a
    // per-path collision resolves in the root's favor via `or_insert`; on
    // top of that, a dependency whose name collides with any root top-level
    // module segment is skipped wholesale (design.md § Resolution order —
    // the local module wins and the external package is shadowed).
    let mut import_renames = std::collections::HashMap::new();
    let mut dependency_scope: HashMap<Option<String>, std::collections::HashSet<String>> =
        HashMap::new();
    let mut dependency_packages: HashMap<String, String> = HashMap::new();
    if !deps.is_empty() && deps.iter().all(|d| d.declares.is_some()) {
        dependency_scope.insert(
            None,
            deps.iter()
                .filter(|d| d.direct)
                .map(|d| d.import_name.clone())
                .collect(),
        );
        for d in deps {
            let mut own: std::collections::HashSet<String> =
                d.declares.iter().flatten().cloned().collect();
            own.insert(d.import_name.clone());
            dependency_scope.insert(Some(d.name.clone()), own);
        }
    }
    if !deps.is_empty() {
        let root_first_segments: std::collections::HashSet<String> = modules
            .iter()
            .filter_map(|m| m.path.first().cloned())
            .collect();
        for dep in deps {
            let prefix = &dep.import_name;
            if root_first_segments.contains(prefix) {
                continue; // shadowed by a local module — spec'd behavior
            }
            dependency_packages.insert(prefix.clone(), dep.name.clone());
            if !dep.renames.is_empty() {
                import_renames.insert(prefix.clone(), dep.renames.clone());
            }
            // First segments of the dep's own module tree, for the
            // intra-package import rewrite below. The entry file's empty
            // path contributes nothing; hoisted-root imports (`import x;`
            // with an empty dotted prefix) are handled explicitly.
            let own_first_segments: std::collections::HashSet<&String> = dep
                .walked
                .modules
                .iter()
                .filter_map(|w| w.path.first())
                .collect();
            for w in &dep.walked.modules {
                // Dependency test companions never participate in a
                // consumer's build. The CLI walks deps with
                // `include_tests: false`, so this is a defensive skip.
                if w.role == walker::ModuleRole::Test {
                    continue;
                }
                let source = fs::read_to_string(&w.file).map_err(|e| BuildTreeError::Io {
                    path: w.file.clone(),
                    error: e.to_string(),
                })?;
                let mut parsed = crate::parse_items_only(&source);
                // A block's `const`, as for the package's own modules above.
                crate::block_consts::hoist_block_consts(&mut parsed.program);
                if !parsed.errors.is_empty() {
                    parse_errors.push(ModuleParseErrors {
                        file: w.file.clone(),
                        errors: parsed.errors.clone(),
                        fix_edits: parsed.fix_edits.clone(),
                        fix_diffs: parsed.fix_diffs.clone(),
                    });
                }
                let module_doc_comment = parsed.program.module_doc_comment.clone();
                let mut items = parsed.program.items;
                // Rewrite the dep's own imports to carry the package
                // prefix: `import util.helper` inside dep `http` becomes
                // `import http.util.helper` so it resolves against this
                // tree's flat namespace. Imports whose first segment is
                // not one of the dep's own modules reference either the
                // stdlib (`std.…`) or one of the dep's own dependencies,
                // which live at their registered import names: one this
                // dep writes differently (its `alias`) is renamed to it.
                for item in &mut items {
                    if let Item::Import(imp) = item {
                        let intra =
                            imp.path.is_empty() || own_first_segments.contains(&imp.path[0]);
                        if intra {
                            let first_span = imp.path_spans.first().cloned().unwrap_or(imp.span);
                            imp.path.insert(0, prefix.clone());
                            imp.path_spans.insert(0, first_span);
                        } else if let Some((_, registered)) = dep
                            .renames
                            .iter()
                            .find(|(written, _)| *written == imp.path[0])
                        {
                            imp.path[0] = registered.clone();
                        }
                    }
                }
                let unsuffixed_u128_literals =
                    std::mem::take(&mut parsed.program.unsuffixed_u128_literals);
                let program = Program {
                    items,
                    ..Program::default()
                };
                let imports = extract_imports(&program);
                let mut path = vec![prefix.clone()];
                path.extend(w.path.iter().cloned());
                let id = modules.len();
                let module = Module {
                    id,
                    path,
                    file: w.file.clone(),
                    items: program.items,
                    imports,
                    module_doc_comment,
                    is_test_file: false,
                    is_synthetic: false,
                    test_items_start: None,
                    test_file: None,
                    package: Some(prefix.clone()),
                    span_base: 0,
                    test_span_base: 0,
                    unsuffixed_u128_literals,
                };
                by_path.entry(module.path.clone()).or_insert(id);
                modules.push(module);
            }
        }
    }

    install_dependency_links(deps);

    // CR-24 slice 8: append the synthetic `std.prelude` placeholder so that
    // `import std.prelude.X;` resolves against a real module entry. The
    // module carries stub items for every prelude name; per-module passes
    // skip it via `Module::is_synthetic`.
    let prelude_id = modules.len();
    let prelude_module = Module {
        id: prelude_id,
        path: prelude::prelude_path(),
        file: PathBuf::from("<synthetic prelude>"),
        items: prelude::synthetic_prelude_items(),
        imports: Vec::new(),
        module_doc_comment: None,
        is_test_file: false,
        is_synthetic: true,
        test_items_start: None,
        test_file: None,
        package: None,
        span_base: 0,
        test_span_base: 0,
        unsuffixed_u128_literals: Default::default(),
    };
    by_path
        .entry(prelude_module.path.clone())
        .or_insert(prelude_id);
    modules.push(prelude_module);

    // Phase-10 (`std.web`): append one synthetic module per gated baked
    // stdlib entry. Unlike `std.prelude`, these names are NOT mirrored
    // into the resolver's scope-0 — `import std.web.{Display, ...};`
    // resolving against these modules is the ONLY way the names reach
    // user code. Per-module passes skip them via `is_synthetic`, same as
    // the prelude module above.
    for (path, items) in prelude::synthetic_gated_modules() {
        let id = modules.len();
        let module = Module {
            id,
            path,
            file: PathBuf::from("<synthetic gated stdlib>"),
            items,
            imports: Vec::new(),
            module_doc_comment: None,
            is_test_file: false,
            is_synthetic: true,
            test_items_start: None,
            test_file: None,
            package: None,
            span_base: 0,
            test_span_base: 0,
            unsuffixed_u128_literals: Default::default(),
        };
        by_path.entry(module.path.clone()).or_insert(id);
        modules.push(module);
    }

    let root = root.unwrap_or(0);

    // Phase-10 `#[target(...)]`: items gated to a target other than the
    // current compilation target are treated as absent at resolution
    // time — strip them from every user module before any pass walks
    // the tree, recording tombstones for resolver diagnostics. Synthetic
    // modules (prelude / gated stdlib) carry no target attributes.
    let mut target_tombstones = std::collections::HashMap::new();
    for m in &mut modules {
        if m.is_synthetic {
            continue;
        }
        target_tombstones.extend(crate::target::filter_inactive_items_in(
            &mut m.items,
            crate::target::active_target(),
        ));
    }

    // B-2026-08-20-17: `import db.connection;` binds a MODULE, not an item.
    // Desugar every such binding into item imports for exactly the names
    // reached through it, so the rest of the compiler — which works in one
    // flat namespace of item names — sees a shape it already handles. See
    // [`crate::module_binding`] for why a desugar rather than a module
    // namespace. Runs AFTER `#[target(...)]` filtering, for the same reason
    // the wildcard expansion below does: a reference that only exists inside
    // an item this target strips must not synthesize an import for a name
    // that is gone. Runs BEFORE the span rebase, so the synthesized
    // declarations travel with their module's offsets.
    {
        let known: std::collections::HashSet<ModulePath> = by_path.keys().cloned().collect();
        for m in &mut modules {
            if m.is_synthetic {
                continue;
            }
            expand_module_binding_imports(m, &known);
        }
    }

    // #46: distinct `.kara` files each restart their byte offsets at 0, so
    // two modules can mint spans with identical `(offset, length)` SpanKeys.
    // The global `method_callee_types` side-table (and every other
    // SpanKey-keyed table) is keyed on those offsets, so a collision lets
    // one module's entry clobber another's — e.g. `lexer.kara`'s
    // `"i8".to_string()` and `parser.kara`'s `self.parse_expr_bp(..)` both
    // landing at local offset 23077 → codegen reads the wrong callee and
    // miscompiles the method call. Rebase each non-synthetic module's span
    // offsets into a disjoint global range so every SpanKey is unique;
    // `line`/`column` stay file-local (diagnostics render those, not the raw
    // offset), and f-string interpolation sub-spans — already rebased to
    // file-local coordinates at parse time — shift uniformly with their
    // module. Synthetic modules (prelude / gated stdlib) are skipped by every
    // span-keyed pass via `is_synthetic`, so they keep base 0. A single-file
    // build has one user module → base 0 → a no-op. Done after target-item
    // stripping so only the live item set is walked.
    let mut span_base: usize = 0;
    let first = overlay
        .as_ref()
        .filter(|_| opts.overlay_first)
        .and_then(|(p, _)| {
            modules.iter().position(|m| {
                !m.is_synthetic && fs::canonicalize(&m.file).as_ref().unwrap_or(&m.file) == p
            })
        });
    let order: Vec<usize> = first
        .into_iter()
        .chain((0..modules.len()).filter(|i| Some(*i) != first))
        .collect();
    for i in order {
        let m = &mut modules[i];
        if m.is_synthetic {
            continue;
        }
        let mut max_end = span_base;
        m.span_base = span_base;
        for item in &mut m.items {
            crate::span_visitor::visit_item_spans_mut(item, &mut |s| {
                s.offset += span_base;
                max_end = max_end.max(s.offset + s.length);
            });
        }
        if span_base != 0 {
            m.unsuffixed_u128_literals = m
                .unsuffixed_u128_literals
                .iter()
                .map(|k| crate::resolver::SpanKey(k.0 + span_base, k.1))
                .collect();
        }
        // Next module starts past this one's highest used offset (+1 so
        // adjacent ranges never touch). The gap is irrelevant — post-parse,
        // offsets are opaque keys; only global uniqueness matters.
        // The overlay's buffer ends past its last span when it ends in a
        // comment; the next module starts past its text, so an offset
        // into the buffer is never another module's.
        if Some(i) == first {
            if let Some((_, text)) = &overlay {
                max_end = max_end.max(text.len());
            }
        }
        span_base = max_end + 1;
    }

    let graph = ModuleGraph {
        edges: Vec::new(),
        by_path,
        test_only_edges: Default::default(),
    };

    let mut tree = ProgramTree {
        modules,
        root,
        graph,
        target_tombstones,
        wildcard_ambiguities: std::collections::HashMap::new(),
        import_renames,
        dependency_scope,
        dependency_packages,
        elsewhere: walked
            .elsewhere
            .iter()
            .map(|(path, on)| (path.clone(), on.iter().map(|p| p.as_suffix()).collect()))
            .collect(),
    };

    // design.md § Module System > Wildcard imports. Rewrite every
    // `import path.*;` into the flat imports it stands for, now that the
    // module set is complete and `#[target(...)]`-filtered items are already
    // gone (so a wildcard cannot import a name that does not exist on this
    // target). Everything downstream — the resolver, the typechecker's
    // cross-module env build, the graph edges below — therefore sees only
    // ordinary imports and needs no wildcard awareness of its own.
    tree.wildcard_ambiguities = expand_wildcard_imports(&mut tree);

    let ProgramTree {
        ref modules,
        ref mut graph,
        ..
    } = tree;
    collect_import_edges(modules, graph);

    Ok(BuildTreeOk { tree, parse_errors })
}

/// Expand every wildcard import in `tree` into the concrete flat imports it
/// stands for, per design.md § Module System > Wildcard imports, and return
/// the per-module wildcard-vs-wildcard ambiguities the expansion deferred to
/// the use site (see [`ProgramTree::wildcard_ambiguities`]).
///
/// The three precedence rules are all decided here, where the whole module is
/// visible at once — which is why this is a tree pass and not something the
/// resolver does as it walks items in source order:
///
/// 1. **An explicit import always wins over a wildcard.** A name the importing
///    module already binds — a local declaration, or an item/alias from a
///    non-wildcard import — is dropped from the expansion, so the wildcard
///    never reaches `SymbolTable::define` to collide with it. This holds no
///    matter which of the two comes first in the file.
/// 2. **Two wildcards exposing one name are not an error here.** Neither is
///    bound; the name is recorded in the returned map and the diagnostic fires
///    at the use site. Every other name from both wildcards is bound normally.
///    A name whose routes all reach the SAME canonical item — through a
///    `pub import` facade and through its defining module, say — is one item,
///    not a collision, and binds like any other.
/// 3. **Prelude items lose to any import.** Nothing to do: prelude names live
///    in the resolver's scope 0 with a synthetic span, and
///    `SymbolTable::define` already lets a real definition shadow those.
///
/// A wildcard naming a module that does not exist is left with an empty
/// `items` vector, which is exactly what the resolver's existing
/// `E0112 UnknownModule` path reports on. Only ITEMS expand — a submodule of
/// the target is not brought into scope, matching
/// `module_top_level_names`'s view of a module's exported surface.
fn expand_wildcard_imports(
    tree: &mut ProgramTree,
) -> std::collections::HashMap<ModuleId, std::collections::HashMap<String, Vec<String>>> {
    // A `pub import a.*;` FACADE re-exports names that only exist once that
    // wildcard has itself expanded, so a module that wildcard-imports the
    // facade needs a second pass to see them. Expansion only ever adds names,
    // so iterating to a fixpoint terminates; the cap is a safety belt matching
    // the re-export chain depth the rest of this module already bounds.
    let mut ambiguities = std::collections::HashMap::new();
    for _ in 0..=REEXPORT_MAX_DEPTH {
        let (round, changed) = expand_wildcard_imports_round(tree);
        ambiguities = round;
        if !changed {
            break;
        }
    }
    ambiguities
}

/// One planning + application pass of [`expand_wildcard_imports`]. Returns the
/// ambiguities found this round and whether any declaration's item list
/// actually changed (the fixpoint signal).
fn expand_wildcard_imports_round(
    tree: &mut ProgramTree,
) -> (
    std::collections::HashMap<ModuleId, std::collections::HashMap<String, Vec<String>>>,
    bool,
) {
    use std::collections::HashMap as Map;

    // Phase 1 — read-only planning against the whole tree. Nothing is mutated
    // while `tree` is borrowed shared, so the plan is computed against a
    // consistent view of every module's exports.
    struct Plan {
        module: ModuleId,
        /// Expansion per wildcard decl, indexed by the decl's position among
        /// this module's wildcard decls in item order.
        per_wildcard: Vec<Vec<String>>,
        ambiguous: Map<String, Vec<String>>,
    }
    let mut plans: Vec<Plan> = Vec::new();

    for m in &tree.modules {
        if m.is_synthetic {
            continue;
        }
        let wildcards: Vec<&ImportDecl> = m
            .items
            .iter()
            .filter_map(|it| match it {
                Item::Import(imp) if imp.is_wildcard => Some(imp),
                _ => None,
            })
            .collect();
        if wildcards.is_empty() {
            continue;
        }

        // Rule 1's left-hand side: everything this module binds without help
        // from a wildcard.
        let mut explicit: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for it in &m.items {
            if let Item::Import(imp) = it {
                if imp.is_wildcard {
                    continue;
                }
                for ii in &imp.items {
                    explicit.insert(ii.alias.as_deref().unwrap_or(&ii.name));
                }
            }
        }

        // Candidate name -> the wildcards offering it, each paired with the
        // canonical item it resolves to. Two wildcards offering one name is
        // rule 2's collision only when they mean DIFFERENT items — a name
        // reached both through a `pub import` facade and through its origin is
        // one item by two routes (design.md: "re-exports preserve canonical
        // identity"), so it binds normally.
        /// `(index of the offering wildcard, canonical item it names)`.
        type Offer = (usize, (ModulePath, String));
        let mut offers: Map<String, Vec<Offer>> = Map::new();
        for (wi, imp) in wildcards.iter().enumerate() {
            if tree.graph.lookup(&imp.path).is_none() {
                continue; // E0112 territory — leave the decl empty
            }
            for name in crate::resolver::module_top_level_names(tree, &imp.path) {
                if explicit.contains(name.as_str()) || module_defines_local_item(m, &name) {
                    continue; // rule 1 — explicit/local wins
                }
                let Some(origin) = wildcard_import_origin(tree, m, &imp.path, &name) else {
                    continue;
                };
                let entry = offers.entry(name).or_default();
                if !entry.iter().any(|(seen, _)| *seen == wi) {
                    entry.push((wi, origin));
                }
            }
        }

        let mut per_wildcard: Vec<Vec<String>> = vec![Vec::new(); wildcards.len()];
        let mut ambiguous: Map<String, Vec<String>> = Map::new();
        let mut names: Vec<&String> = offers.keys().collect();
        names.sort_unstable(); // `offers` is a HashMap — keep expansion order stable
        for name in names {
            let sources = &offers[name];
            let one_item = sources.iter().all(|(_, origin)| *origin == sources[0].1);
            if one_item {
                // Exactly one item, however many routes reach it — bind it
                // through the first wildcard that offered it.
                per_wildcard[sources[0].0].push(name.clone());
            } else {
                // Rule 2 — bind none of them, report at the use site.
                ambiguous.insert(
                    name.clone(),
                    sources
                        .iter()
                        .map(|(wi, _)| format_module_path(&wildcards[*wi].path))
                        .collect(),
                );
            }
        }
        plans.push(Plan {
            module: m.id,
            per_wildcard,
            ambiguous,
        });
    }

    // Phase 2 — apply.
    let mut ambiguities: Map<ModuleId, Map<String, Vec<String>>> = Map::new();
    let mut changed = false;
    for plan in plans {
        let m = &mut tree.modules[plan.module];
        let mut wi = 0usize;
        for it in &mut m.items {
            let Item::Import(imp) = it else { continue };
            if !imp.is_wildcard {
                continue;
            }
            let span = imp.span;
            let expanded: Vec<ImportItem> = plan.per_wildcard[wi]
                .iter()
                .map(|name| ImportItem {
                    span,
                    name: name.clone(),
                    alias: None,
                })
                .collect();
            if imp.items.len() != expanded.len()
                || imp
                    .items
                    .iter()
                    .zip(&expanded)
                    .any(|(a, b)| a.name != b.name)
            {
                changed = true;
                imp.items = expanded;
            }
            wi += 1;
        }
        // `Module::imports` is a side-table copy of the same decls, so it has
        // to be rewritten in lockstep or the graph builder and the CLI's
        // gated-stdlib splice keep reading the pre-expansion shape.
        m.imports = extract_imports_from_items(&m.items);
        if !plan.ambiguous.is_empty() {
            ambiguities.insert(plan.module, plan.ambiguous);
        }
    }
    (ambiguities, changed)
}

/// Would an explicit `import <path>.<name>;` written in `importer` be accepted,
/// and if so, which item does it name? The wildcard expands to exactly the
/// names for which the answer is yes, so `import a.*` binds precisely what
/// writing out every legal single-item import of `a` would have bound — never a
/// name whose use would then be rejected. The canonical `(module, item)` comes
/// back with it so two wildcards reaching ONE item through different re-export
/// routes can be told apart from two wildcards naming two different items.
///
/// design.md says a wildcard "brings all `pub` items from the named module into
/// scope", which is the cross-package phrasing: across a package boundary only
/// `pub` is importable at all. Within a package, default visibility is
/// importable too (§ Three-level visibility — "visible to all files in the
/// project"), and `private` is importable from the same directory, so the two
/// join here into one predicate rather than a literal `pub`-only filter. Taking
/// "all `pub` items" literally would make a wildcard bind *nothing* from a
/// typical same-package module, since design.md calls default visibility "the
/// most common case".
fn wildcard_import_origin(
    tree: &ProgramTree,
    importer: &Module,
    path: &[String],
    name: &str,
) -> Option<(ModulePath, String)> {
    // `None` when the name is a submodule re-export, or nothing at all.
    let (def_path, def_name) = canonical_origin(tree, path, name)?;
    let vis = canonical_item_visibility(tree, path, name)?;
    if !crate::resolver::visibility_allows_access(tree, vis, &def_path, &importer.path) {
        return None;
    }
    if vis != Visibility::Pub {
        let def_pkg = tree
            .graph
            .lookup(&def_path)
            .and_then(|id| tree.module(id).package.as_deref());
        if importer.package.as_deref() != def_pkg {
            return None; // only `pub` crosses a package boundary
        }
    }
    Some((def_path, def_name))
}

/// B-2026-08-20-17: turn each module-binding `import` in `m` into item
/// imports for the names actually reached through it.
///
/// `import db.connection;` binds `connection` as a MODULE reference —
/// design.md § Module System states the rule as uniform with item imports.
/// Nothing downstream of the resolver understands a module as a value, so the
/// binding is lowered here: `connection.open(4)` becomes `open(4)` and a
/// synthesized `import db.connection.{open};` is spliced in beside the
/// original declaration. See [`crate::module_binding`] for the full rationale
/// and the shadow guard.
///
/// The original declaration is kept. It resolves on its own terms (the
/// `binds_submodule` arm of the resolver's `collect_import`) and it is what
/// [`collect_import_edges`] draws the module-graph edge from — so an unused
/// binding still records its dependency.
fn expand_module_binding_imports(m: &mut Module, known: &std::collections::HashSet<ModulePath>) {
    // Every name this module binds to a SUBMODULE, and where it came from.
    let mut binds: HashMap<String, ModulePath> = HashMap::new();
    // Target module path -> (index of the binding declaration, its `pub`,
    // the per-segment spans of the full path). Seeded from the bindings the
    // user actually wrote; each fixpoint run extends its OWN copy with the
    // chain steps it walks.
    let mut origin_seed: BindingOrigins = HashMap::new();
    for (idx, item) in m.items.iter().enumerate() {
        let Item::Import(imp) = item else { continue };
        // A wildcard brings in a module's `pub` ITEMS, never its sub-modules
        // (design.md § Wildcard imports), and it is expanded later anyway —
        // see `expand_wildcard_imports`.
        if imp.is_wildcard {
            continue;
        }
        for it in &imp.items {
            let mut full = imp.path.clone();
            full.push(it.name.clone());
            if !known.contains(&full) {
                continue;
            }
            let bound = it.alias.clone().unwrap_or_else(|| it.name.clone());
            let mut spans = imp.path_spans.clone();
            spans.resize(full.len().saturating_sub(1), imp.span);
            spans.push(it.span);
            origin_seed.insert(full.clone(), (idx, imp.is_pub, spans));
            binds.insert(bound, full);
        }
    }
    if binds.is_empty() {
        return;
    }
    // Full paths already bound by a plain (un-aliased) item import.
    let mut already_imported: std::collections::HashSet<ModulePath> =
        std::collections::HashSet::new();
    for item in &m.items {
        let Item::Import(imp) = item else { continue };
        if imp.is_wildcard {
            continue;
        }
        for it in &imp.items {
            if it.alias.is_some() {
                continue;
            }
            let mut full = imp.path.clone();
            full.push(it.name.clone());
            already_imported.insert(full);
        }
    }
    let shadowed = crate::module_binding::shadowed_names(&mut m.items);
    // An item of the module's own owns the name everywhere. A local of it
    // hides the binding only where it is in scope, which the strip's own
    // scope walk reads (design.md § Imports, B-2026-11-16-6).
    let declared = crate::import_alias::declared_names(&m.items);
    binds.retain(|name, _| !declared.contains(name));
    if binds.is_empty() {
        return;
    }

    // The rewrite is run twice in the uncommon case: once to learn WHICH bare
    // names the bindings claim, and — if any of them is contested — again from
    // a pristine copy with an alias for each contested one. Deciding up front
    // is not possible: the contested set is derived from the references found,
    // and finding them is what the rewrite does.
    let pristine = m.items.clone();
    let no_aliases = crate::module_binding::MemberAliases::new();
    let (mut refs, mut origin) = run_binding_fixpoint(
        m,
        &binds,
        &no_aliases,
        known,
        &shadowed,
        &already_imported,
        origin_seed.clone(),
    );

    let aliases = contested_member_aliases(m, &refs, &shadowed, &already_imported);
    if !aliases.is_empty() {
        // Re-run from scratch — items AND `origin`. A chain step is recorded in
        // `origin` the first time it is walked and then refuses to re-bind a
        // path the table already holds, so handing the second run the first's
        // table would stop `db.conn.open()` after its first segment.
        m.items = pristine;
        (refs, origin) = run_binding_fixpoint(
            m,
            &binds,
            &aliases,
            known,
            &shadowed,
            &already_imported,
            origin_seed,
        );
    }

    // Splice each synthesized declaration in after the one that bound its
    // module, walking insertion points from the back so earlier indices stay
    // valid.
    let mut spliced: Vec<(usize, Item)> = Vec::new();
    for (path, names) in refs {
        let Some((idx, is_pub, path_spans)) = origin.get(&path) else {
            continue;
        };
        let decl_span = *path_spans
            .last()
            .expect("path_spans always ends with the bound segment's span");
        let items: Vec<ImportItem> = names
            .into_iter()
            .map(|(name, span)| {
                let alias = aliases.get(&(path.clone(), name.clone())).cloned();
                ImportItem { span, name, alias }
            })
            .collect();
        spliced.push((
            *idx,
            Item::Import(ImportDecl {
                span: decl_span,
                is_pub: *is_pub,
                is_wildcard: false,
                path,
                path_spans: path_spans.clone(),
                items,
            }),
        ));
    }
    if spliced.is_empty() {
        return;
    }
    spliced.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (idx, item) in spliced {
        m.items.insert(idx + 1, item);
    }
    m.imports = extract_imports_from_items(&m.items);
}

/// Where each bound module path came from: the index of the declaration that
/// bound it, whether that declaration was `pub`, and the per-segment spans of
/// the full path.
type BindingOrigins = HashMap<ModulePath, (usize, bool, Vec<crate::token::Span>)>;

/// Rewrite `m`'s module-binding references to a fixpoint, returning the item
/// references found and the origin table the walk extended. Split out of [`expand_module_binding_imports`] because it
/// runs twice when a bare name turns out to be contested.
///
/// The fixpoint resolves a CHAIN: `import db;` + `db.connection.open(5)` strips
/// to `connection.open(5)` on the first pass, which is itself a module binding —
/// one more pass turns it into `open(5)`. A name that names a submodule is
/// re-bound rather than recorded as an item reference (there is no item to
/// import), and each re-binding lengthens the module path, so it terminates.
#[allow(clippy::too_many_arguments)]
fn run_binding_fixpoint(
    m: &mut Module,
    binds: &HashMap<String, ModulePath>,
    aliases: &crate::module_binding::MemberAliases,
    known: &std::collections::HashSet<ModulePath>,
    shadowed: &std::collections::HashSet<String>,
    already_imported: &std::collections::HashSet<ModulePath>,
    mut origin: BindingOrigins,
) -> (crate::module_binding::ModuleRefs, BindingOrigins) {
    let mut refs = crate::module_binding::ModuleRefs::new();
    let mut round = binds.clone();
    while !round.is_empty() {
        let found = crate::module_binding::strip_module_bindings(&mut m.items, &round, aliases);
        let mut next: HashMap<String, ModulePath> = HashMap::new();
        for (path, names) in found {
            for (name, span) in names {
                let mut full = path.clone();
                full.push(name.clone());
                if known.contains(&full) && !shadowed.contains(&name) && !origin.contains_key(&full)
                {
                    if let Some((idx, is_pub, spans)) = origin.get(&path).cloned() {
                        let mut spans = spans;
                        spans.push(span);
                        origin.insert(full.clone(), (idx, is_pub, spans));
                        next.insert(name, full);
                        continue;
                    }
                }
                // An identical un-aliased item import already in the file
                // binds this name from this very module — synthesizing a
                // second one would be a spurious E0101 duplicate definition.
                if already_imported.contains(&full) {
                    continue;
                }
                refs.entry(path.clone())
                    .or_default()
                    .entry(name)
                    .or_insert(span);
            }
        }
        round = next;
    }
    (refs, origin)
}

/// Which members reached through a module binding must NOT take their bare name
/// in the importing module, and what to call them instead.
///
/// The desugar's whole trick is that `conn.open()` becomes `open()` next to a
/// synthesized `import conn.{open};`. That is only honest while nothing else in
/// the module answers to `open`. When something else does, claiming the bare
/// name is wrong in both directions — the synthesized import collides with the
/// other binding of the name (a false `E0101` on a program `karac check`
/// accepts), or the rewritten reference silently binds to it instead
/// (B-2026-08-20-28 measured both, including `conn.open()` calling a local
/// closure named `open` and printing its result on every surface).
///
/// So a member is contested, and gets an alias, when any of these holds:
///
/// 1. **two module bindings reach the same member name** — neither can have it;
/// 2. **the module declares the name, or binds it as a value anywhere** — a
///    `let open = …` captures the rewritten reference;
/// 3. **an explicit import binds the name from a different module** — the user
///    asked for that one, so the binding cannot take it;
/// 4. **the module has any wildcard import.** The wildcard has not expanded
///    yet, so what it supplies is unknown here; and a synthesized import
///    outranks a wildcard by design.md's first precedence rule, which would let
///    a name the user never wrote win over one they did. Deliberately
///    over-approximate: a module mixing a binding with a wildcard gets an alias
///    it may not have needed, which costs a mangled name in a diagnostic and
///    nothing else.
///
/// Empty for a module where the bare names are free, which is the shape the
/// desugar was written for and stays byte-identical.
fn contested_member_aliases(
    m: &Module,
    refs: &crate::module_binding::ModuleRefs,
    shadowed: &std::collections::HashSet<String>,
    already_imported: &std::collections::HashSet<ModulePath>,
) -> crate::module_binding::MemberAliases {
    let has_wildcard = m
        .items
        .iter()
        .any(|it| matches!(it, Item::Import(imp) if imp.is_wildcard));

    // Bare member name -> the module paths that supply it through a binding.
    let mut providers: HashMap<&String, Vec<&ModulePath>> = HashMap::new();
    for (path, names) in refs {
        for name in names.keys() {
            providers.entry(name).or_default().push(path);
        }
    }

    // Every name the module binds through an ordinary import, and from where.
    let mut explicit: HashMap<String, ModulePath> = HashMap::new();
    for it in &m.items {
        let Item::Import(imp) = it else { continue };
        if imp.is_wildcard {
            continue;
        }
        for ii in &imp.items {
            let mut full = imp.path.clone();
            full.push(ii.name.clone());
            explicit.insert(ii.alias.clone().unwrap_or_else(|| ii.name.clone()), full);
        }
    }

    let mut taken: std::collections::HashSet<String> = shadowed.clone();
    taken.extend(explicit.keys().cloned());
    taken.extend(providers.keys().map(|n| (*n).clone()));

    let mut aliases = crate::module_binding::MemberAliases::new();
    // Sorted so the minting order — and therefore any numeric tail — does not
    // depend on hash iteration order.
    let mut names: Vec<&String> = providers.keys().copied().collect();
    names.sort();
    for name in names {
        let paths = providers[name].clone();
        for path in paths {
            let mut full = path.clone();
            full.push(name.clone());
            // An identical un-aliased import of this very item already binds
            // the name; the reference lands on it and nothing is synthesized.
            if already_imported.contains(&full) {
                continue;
            }
            let contested = providers[name].len() > 1
                || has_wildcard
                || shadowed.contains(name)
                || explicit.get(name).is_some_and(|bound| *bound != full);
            if !contested {
                continue;
            }
            let alias = crate::module_rename::qualified_name(name, path, &mut taken);
            aliases.insert((path.clone(), name.clone()), alias);
        }
    }
    aliases
}

/// Walk top-level items and gather every `import` declaration into a side
/// table. The dependency-graph builder walks only these, while every
/// downstream pass continues to iterate `Module.items` directly.
fn extract_imports(program: &Program) -> Vec<ImportDecl> {
    extract_imports_from_items(&program.items)
}

/// [`extract_imports`] over a bare item slice — used to refresh the side table
/// after [`expand_wildcard_imports`] or [`expand_module_binding_imports`]
/// rewrites a module's import declarations.
fn extract_imports_from_items(items: &[Item]) -> Vec<ImportDecl> {
    items
        .iter()
        .filter_map(|it| match it {
            Item::Import(d) => Some(d.clone()),
            _ => None,
        })
        .collect()
}

/// Resolve each `import` to one or more module-graph edges. An import path
/// can name either a module (`import a.b.c;` where `c` is a sub-module) or
/// an item inside a module (`import a.b.c;` where `c` is a top-level item
/// in `a.b`). The resolver in slice 5 disambiguates formally; here we use
/// the longest-prefix match — the whole dotted path first, then with the
/// tail segment stripped. Paths that match nothing are dropped silently so
/// slice 5 can own `E0112`/`E0113`.
fn collect_import_edges(modules: &[Module], graph: &mut ModuleGraph) {
    let mut production = std::collections::HashSet::new();
    let mut tests = std::collections::HashSet::new();
    for m in modules {
        // A merged companion's imports come after its sibling's, shifted
        // past them (`test_span_base`); a module that is only a test file
        // is all test.
        let from_test = |imp: &ImportDecl| {
            m.is_test_file || (m.test_span_base > 0 && imp.span.offset >= m.test_span_base)
        };
        for imp in &m.imports {
            let before = graph.edges.len();
            import_edges(m, imp, graph);
            let set = if from_test(imp) {
                &mut tests
            } else {
                &mut production
            };
            set.extend(graph.edges[before..].iter().copied());
        }
    }
    graph.test_only_edges = tests.difference(&production).copied().collect();
}

fn import_edges(m: &Module, imp: &ImportDecl, graph: &mut ModuleGraph) {
    // A wildcard whose module exists but exports nothing importable
    // expands to zero items, yet still depends on that module — the
    // edge has to come from the path, or an import cycle closed only
    // by wildcards would slip past `E0223 CircularModuleDependency`.
    if imp.is_wildcard {
        if let Some(&id) = graph.by_path.get(&imp.path) {
            graph.add_edge(m.id, id);
        }
    }
    for item in &imp.items {
        let mut full = imp.path.clone();
        full.push(item.name.clone());
        if let Some(&id) = graph.by_path.get(&full) {
            graph.add_edge(m.id, id);
        } else if let Some(&id) = graph.by_path.get(&imp.path) {
            // `import z;` names an item of the crate root. From the
            // root itself the edge would be a cycle of `main.kara`
            // with itself, so `import utils;` naming no module was
            // reported as E0223 instead of the resolver's unknown
            // module (B-2026-11-05-42): a module importing from
            // itself adds no edge.
            if id != m.id {
                graph.add_edge(m.id, id);
            }
        }
    }
}

// ── Cycle detection ─────────────────────────────────────────────

/// A circular module dependency. `nodes` lists modules on the cycle in
/// traversal order; the final edge closes back to `nodes[0]` implicitly.
#[derive(Debug, Clone)]
pub struct Cycle {
    pub nodes: Vec<ModuleId>,
}

impl Cycle {
    /// The import that closes the cycle: the last module's import of the
    /// first, as a file and the import's span (B-2026-10-30-32). Any edge
    /// of a cycle is one place to break it; this one is where the
    /// rendering's loop closes.
    pub fn closing_import<'t>(&self, tree: &'t ProgramTree) -> Option<(&'t PathBuf, Span)> {
        let first = &tree.modules[*self.nodes.first()?].path;
        let last = &tree.modules[*self.nodes.last()?];
        last.imports
            .iter()
            .find(|imp| {
                &imp.path == first
                    || imp.items.iter().any(|it| {
                        imp.path.len() + 1 == first.len()
                            && first.starts_with(&imp.path)
                            && first.last() == Some(&it.name)
                    })
            })
            .map(|imp| (&last.file, imp.span))
    }

    /// Canonical dotted-path rendering: `a → a.b → a.b.c → a`. The closing
    /// edge is shown explicitly so the cycle reads as a loop, not a path.
    pub fn format(&self, tree: &ProgramTree) -> String {
        let mut parts: Vec<String> = self
            .nodes
            .iter()
            .map(|id| format_module_path(&tree.modules[*id].path))
            .collect();
        if let Some(first) = parts.first().cloned() {
            parts.push(first);
        }
        parts.join(" → ")
    }
}

fn format_module_path(path: &[String]) -> String {
    if path.is_empty() {
        "(package root)".to_string()
    } else {
        path.join(".")
    }
}

/// Run Tarjan's SCC on the module graph. Each SCC of size > 1 — and each
/// size-1 SCC with a self-edge — becomes one [`Cycle`] in the result. The
/// returned slice is deterministic: cycles are sorted by their smallest
/// `ModuleId`, and within a cycle the reported node order starts at the
/// smallest `ModuleId` in the SCC and proceeds along a BFS-shortest cycle
/// from that node back to itself.
/// Topological emission order over [`ProgramTree::graph`] — dependencies
/// (importees) appear before their dependents (importers). Used by the
/// multi-file codegen path to concatenate module items in an order where
/// each module's items see only items from already-emitted modules.
///
/// Iterative DFS reverse-postorder rooted at every module (not just
/// [`ProgramTree::root`]) so disconnected modules — files in `src/`
/// that no other file imports — still appear in the output. Synthetic
/// modules are excluded; the multi-file codegen path doesn't compile
/// them.
///
/// This function assumes the graph is acyclic. Callers should run
/// [`detect_cycles`] first and abort if any cycle is reported; passing
/// a cyclic graph here produces a meaningless ordering. A debug-mode
/// assertion fires if the recursion depth grows beyond
/// `tree.modules.len()`, which can only happen on a cyclic input.
pub fn emission_order(tree: &ProgramTree) -> Vec<ModuleId> {
    let n = tree.modules.len();
    if n == 0 {
        return Vec::new();
    }
    let mut adj: Vec<Vec<ModuleId>> = vec![Vec::new(); n];
    for &(u, v) in &tree.graph.edges {
        if u < n && v < n {
            adj[u].push(v);
        }
    }
    for list in adj.iter_mut() {
        list.sort();
        list.dedup();
    }

    enum State {
        Enter(ModuleId),
        Exit(ModuleId),
    }

    let mut visited = vec![false; n];
    let mut out: Vec<ModuleId> = Vec::with_capacity(n);
    // Roots in stable order: tree.root first, then any other module not yet
    // visited (covers disconnected components and synthetic prelude).
    let mut roots: Vec<ModuleId> = Vec::with_capacity(n);
    if tree.root < n {
        roots.push(tree.root);
    }
    for id in 0..n {
        if id != tree.root {
            roots.push(id);
        }
    }

    for root in roots {
        if visited[root] {
            continue;
        }
        let mut stack: Vec<State> = vec![State::Enter(root)];
        while let Some(frame) = stack.pop() {
            match frame {
                State::Enter(v) => {
                    if visited[v] {
                        continue;
                    }
                    visited[v] = true;
                    stack.push(State::Exit(v));
                    // Push children in reverse so popping gives them in
                    // sorted order — preserves determinism across runs.
                    for &w in adj[v].iter().rev() {
                        if !visited[w] {
                            stack.push(State::Enter(w));
                        }
                    }
                }
                State::Exit(v) => {
                    if !tree.modules[v].is_synthetic {
                        out.push(v);
                    }
                }
            }
        }
    }
    out
}

pub fn detect_cycles(tree: &ProgramTree) -> Vec<Cycle> {
    let n = tree.modules.len();
    if n == 0 {
        return Vec::new();
    }

    // Build an adjacency list keyed by ModuleId (which is a 0..n index).
    let mut adj: Vec<Vec<ModuleId>> = vec![Vec::new(); n];
    for &(u, v) in &tree.graph.edges {
        if u < n && v < n && !tree.graph.test_only_edges.contains(&(u, v)) {
            adj[u].push(v);
        }
    }
    // Deterministic neighbor order.
    for list in adj.iter_mut() {
        list.sort();
    }

    let sccs = tarjan_scc(&adj);

    let mut cycles: Vec<Cycle> = Vec::new();
    for scc in sccs {
        if scc.len() == 1 {
            let v = scc[0];
            if !adj[v].contains(&v) {
                continue;
            }
            cycles.push(Cycle { nodes: vec![v] });
            continue;
        }
        let nodes: std::collections::HashSet<ModuleId> = scc.iter().copied().collect();
        let start = *scc.iter().min().unwrap();
        let path = shortest_cycle_through(start, &nodes, &adj);
        cycles.push(Cycle { nodes: path });
    }

    cycles.sort_by_key(|c| *c.nodes.iter().min().unwrap_or(&0));
    cycles
}

/// Iterative Tarjan's strongly-connected-components algorithm. Returns one
/// vector per SCC; the vectors themselves are in unspecified order within
/// each SCC.
fn tarjan_scc(adj: &[Vec<ModuleId>]) -> Vec<Vec<ModuleId>> {
    let n = adj.len();
    let mut index_of: Vec<Option<usize>> = vec![None; n];
    let mut lowlink: Vec<usize> = vec![0; n];
    let mut on_stack: Vec<bool> = vec![false; n];
    let mut stack: Vec<ModuleId> = Vec::new();
    let mut call_stack: Vec<(ModuleId, usize)> = Vec::new();
    let mut counter: usize = 0;
    let mut sccs: Vec<Vec<ModuleId>> = Vec::new();

    for start in 0..n {
        if index_of[start].is_some() {
            continue;
        }
        index_of[start] = Some(counter);
        lowlink[start] = counter;
        counter += 1;
        stack.push(start);
        on_stack[start] = true;
        call_stack.push((start, 0));

        while let Some(&(v, i)) = call_stack.last() {
            if i < adj[v].len() {
                let w = adj[v][i];
                call_stack.last_mut().unwrap().1 += 1;
                match index_of[w] {
                    None => {
                        index_of[w] = Some(counter);
                        lowlink[w] = counter;
                        counter += 1;
                        stack.push(w);
                        on_stack[w] = true;
                        call_stack.push((w, 0));
                    }
                    Some(w_idx) if on_stack[w] && w_idx < lowlink[v] => {
                        lowlink[v] = w_idx;
                    }
                    _ => {}
                }
            } else {
                let v_idx = index_of[v].unwrap();
                if lowlink[v] == v_idx {
                    let mut scc = Vec::new();
                    while let Some(u) = stack.pop() {
                        on_stack[u] = false;
                        scc.push(u);
                        if u == v {
                            break;
                        }
                    }
                    sccs.push(scc);
                }
                let child_low = lowlink[v];
                call_stack.pop();
                if let Some(&(parent, _)) = call_stack.last() {
                    if child_low < lowlink[parent] {
                        lowlink[parent] = child_low;
                    }
                }
            }
        }
    }

    sccs
}

/// Given a node in an SCC, find the shortest cycle that starts and ends at
/// it using BFS restricted to SCC members. The returned vector lists the
/// cycle nodes in traversal order (not repeating the closing edge back to
/// `start`).
fn shortest_cycle_through(
    start: ModuleId,
    scc: &std::collections::HashSet<ModuleId>,
    adj: &[Vec<ModuleId>],
) -> Vec<ModuleId> {
    use std::collections::VecDeque;
    let mut parent: HashMap<ModuleId, ModuleId> = HashMap::new();
    parent.insert(start, start);
    let mut queue: VecDeque<ModuleId> = VecDeque::new();
    queue.push_back(start);

    while let Some(u) = queue.pop_front() {
        for &w in &adj[u] {
            if !scc.contains(&w) {
                continue;
            }
            if w == start && u != start {
                // Reconstruct u → ... → start via parent chain.
                let mut chain: Vec<ModuleId> = vec![u];
                let mut cur = u;
                while cur != start {
                    cur = parent[&cur];
                    chain.push(cur);
                }
                chain.reverse();
                return chain;
            }
            if let std::collections::hash_map::Entry::Vacant(e) = parent.entry(w) {
                e.insert(u);
                queue.push_back(w);
            }
        }
    }

    // Fallback: SCC with a self-edge only — return the single node. Any
    // other shape is ruled out because `scc` has size > 1 and Tarjan's
    // guarantees every pair is mutually reachable.
    vec![start]
}

// ── Re-export chain resolution (CR-24 slice 7) ──────────────────

/// Safety cap for re-export recursion. Slice-4 cycle detection already
/// rejects circular module imports before any resolver or typechecker pass
/// runs, so a well-formed tree cannot produce a chain anywhere near this
/// depth — the cap is pure defence against malformed trees.
const REEXPORT_MAX_DEPTH: usize = 64;

/// True iff `module` defines a real top-level item named `name` (i.e., not
/// just a re-export binding of the same name). Impl blocks, layouts,
/// non-`pub` imports, `use`/`alias`/`independent` decls do not count.
fn module_defines_local_item(module: &Module, name: &str) -> bool {
    module.items.iter().any(|item| match item {
        Item::Function(f) => f.name == name,
        Item::StructDef(s) => s.name == name,
        Item::UnionDef(u) => u.name == name,
        Item::EnumDef(e) => e.name == name,
        Item::TraitDef(t) => t.name == name,
        Item::TraitAlias(t) => t.name == name,
        Item::MarkerTrait(t) => t.name == name,
        Item::ConstDecl(c) => c.name == name,
        Item::ModuleBinding(b) => b.name == name,
        Item::TypeAlias(t) => t.name == name,
        Item::DistinctType(d) => d.name == name,
        Item::ExternFunction(e) => e.name == name,
        Item::ExternBlock(b) => b.items.iter().any(|it| match it {
            ExternItem::Function(f) => f.name == name,
            ExternItem::OpaqueType(o) => o.name == name,
        }),
        Item::EffectResource(r) => r.name == name,
        Item::EffectGroup(g) => g.name == name,
        Item::EffectVerbDecl(v) => v.verb_name == name,
        Item::ImplBlock(_)
        | Item::LayoutDef(_)
        | Item::Import(_)
        | Item::AliasDecl(_)
        | Item::IndependentDecl(_)
        | Item::TestCase(_) => false,
    })
}

/// True iff `name` resolves at `module_path` either directly or through a
/// `pub import` chain. Submodule re-exports are ignored — they are part of
/// the module-path tree, not the item namespace.
pub fn module_exposes_item(tree: &ProgramTree, module_path: &[String], name: &str) -> bool {
    canonical_origin(tree, module_path, name).is_some()
}

/// Resolve `name` at `module_path` to its canonical `(defining_module_path,
/// item_name)`. Walks `pub import` chains transitively.
///
/// - A real top-level item shadows any re-export with the same name.
/// - Re-exports recurse into `(imp.path, ii.name)` — the *original* name,
///   not the alias — so `pub import a.b.X as Y;` chases `a.b.X`.
/// - Submodule re-exports (`pub import db.connection;` where `db.connection`
///   is itself a module path) are not items; those names yield `None`.
/// - Cycle safety: the module-graph cycle detector rejects circular imports
///   before this runs, so chains are acyclic. Depth cap is a safety belt
///   against malformed trees (e.g., callers that skip cycle detection).
pub fn canonical_origin(
    tree: &ProgramTree,
    module_path: &[String],
    name: &str,
) -> Option<(ModulePath, String)> {
    canonical_origin_with_depth(tree, module_path, name, 0)
}

fn canonical_origin_with_depth(
    tree: &ProgramTree,
    module_path: &[String],
    name: &str,
    depth: usize,
) -> Option<(ModulePath, String)> {
    if depth > REEXPORT_MAX_DEPTH {
        return None;
    }
    let id = tree.graph.lookup(module_path)?;
    let module = tree.module(id);
    if module_defines_local_item(module, name) {
        return Some((module_path.to_vec(), name.to_string()));
    }
    for item in &module.items {
        let Item::Import(imp) = item else { continue };
        if !imp.is_pub {
            continue;
        }
        for ii in &imp.items {
            let bound = ii.alias.as_deref().unwrap_or(&ii.name);
            if bound != name {
                continue;
            }
            // Submodule re-exports are not items — skip.
            let mut full = imp.path.clone();
            full.push(ii.name.clone());
            if tree.graph.lookup(&full).is_some() {
                continue;
            }
            if let Some(found) = canonical_origin_with_depth(tree, &imp.path, &ii.name, depth + 1) {
                return Some(found);
            }
        }
    }
    None
}

/// Resolve `name` at `module_path` to the visibility of its canonical
/// defining item, following `pub import` re-exports. Returns `None` when
/// the name does not exist (or only names a submodule re-export).
pub fn canonical_item_visibility(
    tree: &ProgramTree,
    module_path: &[String],
    name: &str,
) -> Option<Visibility> {
    let (origin_path, origin_name) = canonical_origin(tree, module_path, name)?;
    let id = tree.graph.lookup(&origin_path)?;
    let module = tree.module(id);
    for item in &module.items {
        match item {
            Item::Function(f) if f.name == origin_name => return Some(f.visibility()),
            Item::StructDef(s) if s.name == origin_name => return Some(s.visibility()),
            Item::UnionDef(u) if u.name == origin_name => return Some(u.visibility()),
            Item::EnumDef(e) if e.name == origin_name => return Some(e.visibility()),
            Item::TraitDef(t) if t.name == origin_name => return Some(t.visibility()),
            Item::ConstDecl(c) if c.name == origin_name => return Some(c.visibility()),
            Item::ModuleBinding(b) if b.name == origin_name => return Some(b.visibility()),
            Item::TypeAlias(t) if t.name == origin_name => return Some(t.visibility()),
            Item::DistinctType(d) if d.name == origin_name => return Some(d.visibility()),
            Item::ExternFunction(e) if e.name == origin_name => return Some(e.visibility()),
            Item::ExternBlock(b) => {
                for it in &b.items {
                    match it {
                        ExternItem::Function(f) if f.name == origin_name => {
                            return Some(f.visibility());
                        }
                        ExternItem::OpaqueType(o) if o.name == origin_name => {
                            return Some(o.visibility());
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    None
}

// ── Tests ───────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_module(id: ModuleId, path: &[&str]) -> Module {
        Module {
            id,
            path: path.iter().map(|s| s.to_string()).collect(),
            file: PathBuf::from(format!("/tmp/mod{id}.kara")),
            items: Vec::new(),
            imports: Vec::new(),
            module_doc_comment: None,
            is_test_file: false,
            is_synthetic: false,
            test_items_start: None,
            test_file: None,
            package: None,
            span_base: 0,
            test_span_base: 0,
            unsuffixed_u128_literals: Default::default(),
        }
    }

    fn mk_tree(modules: Vec<Module>, edges: &[(ModuleId, ModuleId)]) -> ProgramTree {
        let mut by_path = HashMap::new();
        for m in &modules {
            by_path.insert(m.path.clone(), m.id);
        }
        ProgramTree {
            root: 0,
            modules,
            graph: ModuleGraph {
                edges: edges.to_vec(),
                by_path,
                test_only_edges: Default::default(),
            },
            target_tombstones: HashMap::new(),
            wildcard_ambiguities: HashMap::new(),
            import_renames: HashMap::new(),
            elsewhere: HashMap::new(),
            dependency_scope: HashMap::new(),
            dependency_packages: HashMap::new(),
        }
    }

    #[test]
    fn detect_cycles_empty_graph() {
        let tree = mk_tree(vec![mk_module(0, &[])], &[]);
        assert!(detect_cycles(&tree).is_empty());
    }

    #[test]
    fn detect_cycles_linear_dag_no_cycles() {
        //  0 → 1 → 2
        let tree = mk_tree(
            vec![
                mk_module(0, &["a"]),
                mk_module(1, &["b"]),
                mk_module(2, &["c"]),
            ],
            &[(0, 1), (1, 2)],
        );
        assert!(detect_cycles(&tree).is_empty());
    }

    #[test]
    fn detect_cycles_diamond_no_cycles() {
        //    0
        //   / \
        //  1   2
        //   \ /
        //    3
        let tree = mk_tree(
            vec![
                mk_module(0, &["a"]),
                mk_module(1, &["b"]),
                mk_module(2, &["c"]),
                mk_module(3, &["d"]),
            ],
            &[(0, 1), (0, 2), (1, 3), (2, 3)],
        );
        assert!(detect_cycles(&tree).is_empty());
    }

    #[test]
    fn detect_cycles_self_loop() {
        // 0 → 0
        let tree = mk_tree(vec![mk_module(0, &["a"])], &[(0, 0)]);
        let cycles = detect_cycles(&tree);
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].nodes, vec![0]);
    }

    #[test]
    fn detect_cycles_two_cycle() {
        // 0 ⇄ 1
        let tree = mk_tree(
            vec![mk_module(0, &["a"]), mk_module(1, &["b"])],
            &[(0, 1), (1, 0)],
        );
        let cycles = detect_cycles(&tree);
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].nodes, vec![0, 1]);
    }

    #[test]
    fn detect_cycles_three_cycle() {
        // 0 → 1 → 2 → 0
        let tree = mk_tree(
            vec![
                mk_module(0, &["a"]),
                mk_module(1, &["b"]),
                mk_module(2, &["c"]),
            ],
            &[(0, 1), (1, 2), (2, 0)],
        );
        let cycles = detect_cycles(&tree);
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].nodes, vec![0, 1, 2]);
    }

    #[test]
    fn detect_cycles_chooses_smallest_starting_id() {
        //  2 → 3 → 4 → 2
        // (plus some unrelated DAG nodes 0, 1)
        let tree = mk_tree(
            vec![
                mk_module(0, &["dag0"]),
                mk_module(1, &["dag1"]),
                mk_module(2, &["a"]),
                mk_module(3, &["b"]),
                mk_module(4, &["c"]),
            ],
            &[(0, 1), (1, 2), (2, 3), (3, 4), (4, 2)],
        );
        let cycles = detect_cycles(&tree);
        assert_eq!(cycles.len(), 1);
        // Starts at 2 (the min in the SCC), traverses to 3, then 4.
        assert_eq!(cycles[0].nodes, vec![2, 3, 4]);
    }

    #[test]
    fn detect_cycles_two_independent_cycles() {
        // {0 ⇄ 1} and {2 ⇄ 3}
        let tree = mk_tree(
            vec![
                mk_module(0, &["a"]),
                mk_module(1, &["b"]),
                mk_module(2, &["c"]),
                mk_module(3, &["d"]),
            ],
            &[(0, 1), (1, 0), (2, 3), (3, 2)],
        );
        let cycles = detect_cycles(&tree);
        assert_eq!(cycles.len(), 2);
        // Sorted by min ModuleId.
        assert_eq!(cycles[0].nodes, vec![0, 1]);
        assert_eq!(cycles[1].nodes, vec![2, 3]);
    }

    #[test]
    fn detect_cycles_mixed_cycle_and_dag() {
        //  0 → 1 ⇄ 2  (1-2 is a cycle; 0 feeds it but is DAG itself)
        let tree = mk_tree(
            vec![
                mk_module(0, &["a"]),
                mk_module(1, &["b"]),
                mk_module(2, &["c"]),
            ],
            &[(0, 1), (1, 2), (2, 1)],
        );
        let cycles = detect_cycles(&tree);
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].nodes, vec![1, 2]);
    }

    #[test]
    fn cycle_format_renders_dotted_paths_with_closing_edge() {
        let tree = mk_tree(
            vec![
                mk_module(0, &["db", "connection"]),
                mk_module(1, &["db", "pool"]),
            ],
            &[(0, 1), (1, 0)],
        );
        let cycles = detect_cycles(&tree);
        let rendered = cycles[0].format(&tree);
        assert_eq!(rendered, "db.connection → db.pool → db.connection");
    }

    #[test]
    fn cycle_format_crate_root_uses_placeholder() {
        let tree = mk_tree(
            vec![mk_module(0, &[]), mk_module(1, &["helper"])],
            &[(0, 1), (1, 0)],
        );
        let cycles = detect_cycles(&tree);
        let rendered = cycles[0].format(&tree);
        assert_eq!(rendered, "(package root) → helper → (package root)");
    }
}
