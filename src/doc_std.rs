//! `karac doc --std`: the standard library's pages, from the library
//! source the compiler bakes in.
//!
//! Each item is filed under the module a program imports it from, and its
//! page says how to bring it in (B-2026-12-02-213): `import std.sync.{Mutex};`
//! for a name of a library module, or that the prelude already has it. The
//! module comes from the compiler's own tables, so a page says what
//! `karac check` accepts:
//! - a gated module's source (`std.time`, `std.web.time`): its path;
//! - a name [`crate::library_imports::IMPORT_REQUIRED_MODULES`] or
//!   [`crate::prelude::LIBRARY_GLOBAL_MODULES`] lists: that module;
//! - any other name of the prelude's sources: the prelude.

use crate::ast::{Item, TypeKind};
use crate::doc::{DocBuildError, DocBuildResult, DocOptions};
use crate::module::{Module, ModuleGraph, ModulePath, ProgramTree};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// The module path the prelude's items are listed under.
pub const PRELUDE: &str = "prelude";

/// The library module a program imports `name` from, when it is not the
/// prelude's.
pub fn module_of(name: &str) -> Option<String> {
    for (module, names) in crate::library_imports::IMPORT_REQUIRED_MODULES {
        if names.contains(&name) {
            return Some(module.to_string());
        }
    }
    for (path, items, _) in crate::prelude::LIBRARY_GLOBAL_MODULES {
        if items.contains(&name) {
            return Some(path.join("."));
        }
    }
    None
}

/// What an item's page says under its signature.
pub fn use_note(module: &ModulePath, name: &str) -> String {
    if module.len() == 1 && (module[0] == PRELUDE || module[0] == "builtins") {
        return format!(
            "In the prelude: a program uses <code>{name}</code> with no <code>import</code>."
        );
    }
    format!(
        "Import: <code>import {}.{{{name}}};</code>",
        module.join(".")
    )
}

fn item_name(item: &Item) -> Option<&str> {
    match item {
        Item::Function(f) => Some(&f.name),
        Item::StructDef(s) => Some(&s.name),
        Item::EnumDef(e) => Some(&e.name),
        Item::TraitDef(t) => Some(&t.name),
        Item::TypeAlias(t) => Some(&t.name),
        Item::ConstDecl(c) => Some(&c.name),
        _ => None,
    }
}

fn item_is_pub(item: &Item) -> bool {
    match item {
        Item::Function(f) => f.is_pub,
        Item::StructDef(s) => s.is_pub,
        Item::EnumDef(e) => e.is_pub,
        Item::TraitDef(t) => t.is_pub,
        Item::TypeAlias(t) => t.is_pub,
        Item::ConstDecl(c) => c.is_pub,
        _ => false,
    }
}

/// A name a program can write: not an implementation hook (`__sleep_ns`)
/// nor one of [`crate::library_imports::INTERNAL_LIBRARY_NAMES`].
fn is_program_name(name: &str) -> bool {
    !name.starts_with('_')
        && !crate::library_imports::INTERNAL_LIBRARY_NAMES
            .iter()
            .any(|(n, _)| *n == name)
}

/// The names docs/library/README.md § The prelude lists: what a program
/// may write with no `import`. A name of the prelude's sources it does not
/// list (`proto_parse_schema`, a derive's helper) is the implementation's
/// and gets no page.
fn readme_prelude_names() -> std::collections::HashSet<&'static str> {
    const README: &str = include_str!("../docs/library/README.md");
    let Some(start) = README.find("\n## The prelude\n") else {
        return Default::default();
    };
    let section = &README[start..];
    let section = &section[..section.find("\nEverything else").unwrap_or(section.len())];
    section
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .collect()
}

const NO_DOC: &str = "This item has no doc comment yet; the library reference \
(`docs/library/`) describes it.";

/// An item with no `///` prose gets [`NO_DOC`], so it still has a page: a
/// reader looking up `Mutex` learns where it comes from.
fn with_doc(mut item: Item) -> Item {
    let doc = match &mut item {
        Item::Function(f) => &mut f.doc_comment,
        Item::StructDef(s) => &mut s.doc_comment,
        Item::EnumDef(e) => &mut e.doc_comment,
        Item::TraitDef(t) => &mut t.doc_comment,
        Item::TypeAlias(t) => &mut t.doc_comment,
        Item::ConstDecl(c) => &mut c.doc_comment,
        _ => return item,
    };
    if doc.as_deref().is_none_or(|d| d.trim().is_empty()) {
        *doc = Some(NO_DOC.to_string());
    }
    item
}

fn impl_target(item: &Item) -> Option<&str> {
    match item {
        Item::ImplBlock(imp) => match &imp.target_type.kind {
            TypeKind::Path(p) if p.segments.len() == 1 => Some(&p.segments[0]),
            _ => None,
        },
        _ => None,
    }
}

fn module_doc(path: &str) -> String {
    if path == PRELUDE {
        "The prelude: every item here is in scope in every module, with no `import`.".to_string()
    } else {
        format!("A program brings an item of `{path}` into scope with `import {path}.{{Name}};`.")
    }
}

/// The standard library as a tree of modules, one per import path.
pub fn std_tree() -> ProgramTree {
    // module path -> items, in source order.
    let mut modules: BTreeMap<String, Vec<Item>> = BTreeMap::new();
    let mut home: HashMap<String, String> = HashMap::new();
    let gated = &*crate::prelude::GATED_STDLIB_PROGRAMS;
    let gated_defines = |name: &str| {
        gated.iter().any(|(_, p)| {
            p.items
                .iter()
                .any(|i| item_is_pub(i) && item_name(i) == Some(name))
        })
    };
    let prelude_names = readme_prelude_names();
    let mut impls: Vec<Item> = Vec::new();
    for (_, program) in crate::prelude::STDLIB_PROGRAMS.iter() {
        for item in &program.items {
            if item_target_or_name(item).is_none() {
                continue;
            }
            if impl_target(item).is_some() {
                impls.push(item.clone());
                continue;
            }
            let Some(name) = item_name(item) else {
                continue;
            };
            // A gated module's own definition is the one a program sees.
            if !is_program_name(name) || gated_defines(name) {
                continue;
            }
            let module = match module_of(name) {
                Some(module) => module,
                None if prelude_names.contains(name) => PRELUDE.to_string(),
                None => continue,
            };
            home.entry(name.to_string()).or_insert(module.clone());
            modules
                .entry(module)
                .or_default()
                .push(with_doc(item.clone()));
        }
    }
    for (path, program) in gated.iter() {
        let module = path.join(".");
        for item in &program.items {
            if impl_target(item).is_some() {
                impls.push(item.clone());
                continue;
            }
            let Some(name) = item_name(item) else {
                continue;
            };
            if !item_is_pub(item) || !is_program_name(name) {
                continue;
            }
            home.entry(name.to_string()).or_insert(module.clone());
            modules
                .entry(module.clone())
                .or_default()
                .push(with_doc(item.clone()));
        }
    }
    // The built-in types no source declares.
    for (i, b) in BUILTIN_TYPES.iter().enumerate() {
        if home.contains_key(b.name) {
            continue;
        }
        if let Some(item) = builtin_item(b, usize::MAX / 16 + i * (1 << 16)) {
            home.insert(b.name.to_string(), PRELUDE.to_string());
            modules.entry(PRELUDE.to_string()).or_default().push(item);
        }
    }
    // Library-source items supersede legacy baked ones of the same name:
    // std.regex's pages come from source/regex.kara, which programs check
    // against, not the legacy regex.kara (B-2026-12-04-73).
    for (_, program) in library_programs() {
        for item in &program.items {
            let Some(name) = item_name(item) else {
                continue;
            };
            if !is_program_name(name) {
                continue;
            }
            let Some(module) = module_of(name) else {
                continue;
            };
            let items = modules.entry(module.clone()).or_default();
            if let Some(slot) = items.iter_mut().find(|i| item_name(i) == Some(name)) {
                *slot = with_doc(item.clone());
            } else {
                home.entry(name.to_string()).or_insert(module);
                items.push(with_doc(item.clone()));
            }
        }
    }
    // Library-source impls (`impl[T] Vec[T]` in source/collections.kara)
    // are where most prelude methods live (B-2026-12-04-72).
    for (_, program) in library_programs() {
        for item in &program.items {
            if impl_target(item).is_some() {
                impls.push(item.clone());
            }
        }
    }
    // An impl goes beside its type, so the type's page lists its methods.
    for imp in impls {
        // Beside every page of the type: `Duration` is defined by both
        // std.time and std.web.time, and both pages list its methods.
        let Some(target) = impl_target(&imp).map(str::to_string) else {
            continue;
        };
        let mut placed = false;
        for items in modules.values_mut() {
            if items.iter().any(|i| item_name(i) == Some(&target)) {
                items.push(imp.clone());
                placed = true;
            }
        }
        if !placed {
            if let Some(module) = home.get(&target) {
                modules.get_mut(module).expect("home module").push(imp);
            }
        }
    }

    // Built-in-only methods (`Vec.push`, `Map.insert`) have no source
    // impl to list; name them on the type's page (B-2026-12-04-72).
    for items in modules.values_mut() {
        for item in items.iter_mut() {
            let (name, doc) = match item {
                Item::StructDef(s) => (s.name.clone(), &mut s.doc_comment),
                Item::EnumDef(e) => (e.name.clone(), &mut e.doc_comment),
                _ => continue,
            };
            if !matches!(
                name.as_str(),
                "Vec" | "Map" | "Set" | "SortedMap" | "SortedSet"
            ) {
                continue;
            }
            let mut table = String::from("\n\n## Built-in methods\n\n");
            for m in builtin_methods(&name) {
                table.push_str(&format!("- `{m}`\n"));
            }
            match doc {
                Some(d) => d.push_str(&table),
                None => *doc = Some(table),
            }
        }
    }

    let mut graph = ModuleGraph::new();
    let mut tree_modules = Vec::new();
    let mut push = |path: ModulePath, items: Vec<Item>, doc: Option<String>| {
        let id = tree_modules.len();
        graph.by_path.insert(path.clone(), id);
        tree_modules.push(Module {
            id,
            path,
            file: PathBuf::new(),
            items,
            imports: Vec::new(),
            module_doc_comment: doc,
            is_test_file: false,
            is_synthetic: false,
            test_items_start: None,
            test_file: None,
            package: None,
            span_base: 0,
            test_span_base: 0,
            unsuffixed_u128_literals: Default::default(),
        });
    };
    push(
        Vec::new(),
        Vec::new(),
        Some("The Kāra standard library.".to_string()),
    );
    for (path, items) in modules {
        let doc = module_doc(&path);
        push(
            path.split('.').map(str::to_string).collect(),
            items,
            Some(doc),
        );
    }
    ProgramTree {
        modules: tree_modules,
        root: 0,
        graph,
        target_tombstones: Default::default(),
        wildcard_ambiguities: Default::default(),
        import_renames: Default::default(),
        elsewhere: Default::default(),
        dependency_scope: Default::default(),
        dependency_packages: Default::default(),
    }
}

/// An `Array[T, N]`'s own methods, before the `Slice[T]` ones it reaches
/// through a view ([`crate::typechecker::ARRAY_SLICE_METHODS`]): its read
/// arm and the view constructors. tests/doc_std_builtin_2026_12_02.rs checks
/// each against the typechecker.
pub const ARRAY_OWN_METHODS: &[&str] = &[
    "len",
    "is_empty",
    "get",
    "first",
    "last",
    "contains",
    "iter",
    "iter_mut",
    "into_iter",
    "as_slice",
    "as_slice_mut",
];

/// A built-in type: declared by no library source, so its page is a
/// declaration stub whose methods come from the typechecker's tables
/// (B-2026-12-02-229).
pub struct BuiltinType {
    pub name: &'static str,
    /// The stub the page's signature renders from.
    pub decl: &'static str,
    /// The type a library source writes `impl X` for (`Str` is `StringSlice`).
    pub source_name: &'static str,
    /// The library page and section whose opening prose the page shows.
    pub doc: (&'static str, &'static str),
}

pub const BUILTIN_TYPES: &[BuiltinType] = &[
    BuiltinType {
        name: "String",
        decl: "struct String {}",
        source_name: "String",
        doc: ("strings.md", "## `Str` and `String`"),
    },
    BuiltinType {
        name: "Str",
        decl: "struct Str {}",
        source_name: "StringSlice",
        doc: ("strings.md", "## `Str` and `String`"),
    },
    BuiltinType {
        name: "Array",
        decl: "struct Array[T, const N: usize] {}",
        source_name: "Slice",
        doc: ("collections.md", "## `Array[T, N]`"),
    },
    BuiltinType {
        name: "Slice",
        decl: "struct Slice[T] {}",
        source_name: "Slice",
        doc: ("collections.md", "## `Slice[T]`"),
    },
];

const STRINGS_MD: &str = include_str!("../docs/library/strings.md");
const COLLECTIONS_MD: &str = include_str!("../docs/library/collections.md");

fn library_page(file: &str) -> &'static str {
    match file {
        "strings.md" => STRINGS_MD,
        _ => COLLECTIONS_MD,
    }
}

/// The text of `heading`'s section, up to the next `## `.
fn section<'a>(page: &'a str, heading: &str) -> &'a str {
    let Some(start) = page.find(&format!("\n{heading}\n")) else {
        return "";
    };
    let body = &page[start + heading.len() + 2..];
    &body[..body.find("\n## ").unwrap_or(body.len())]
}

/// Each `| \`name\` | \`signature\` | notes |` row of a method table in
/// `text`: name -> (signature, notes).
fn method_rows(text: &str) -> HashMap<String, (String, String)> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let cells: Vec<&str> = line.split(" | ").collect();
        if cells.len() < 3 || !line.starts_with("| `") {
            continue;
        }
        let name = cells[0].trim_start_matches("| ").trim_matches('`');
        if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let notes = cells[2..].join(" | ");
        out.entry(name.to_string()).or_insert((
            cells[1].to_string(),
            notes
                .trim_end_matches(" |")
                .trim_end_matches('|')
                .trim()
                .to_string(),
        ));
    }
    out
}

/// Prose copied from `docs/library/` keeps its links working: a relative
/// target (`../design.md#x`, `strings.md`) becomes the repository's URL,
/// since the doc site has no page at that path.
fn absolute_links(text: &str) -> String {
    const BASE: &str = "https://github.com/karalang/kara/blob/main/docs/";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("](") {
        out.push_str(&rest[..at + 2]);
        rest = &rest[at + 2..];
        let target_end = rest.find(')').unwrap_or(rest.len());
        let target = &rest[..target_end];
        if target.starts_with("http") || target.starts_with('#') || target.is_empty() {
            out.push_str(target);
        } else if let Some(up) = target.strip_prefix("../") {
            out.push_str(BASE);
            out.push_str(up);
        } else {
            out.push_str(BASE);
            out.push_str("library/");
            out.push_str(target);
        }
        rest = &rest[target_end..];
    }
    out.push_str(rest);
    out
}

/// The methods the typechecker answers on a built-in type, from its own
/// tables, and the ones a library source's `impl` adds.
pub fn builtin_methods(name: &str) -> Vec<String> {
    use crate::typechecker as tc;
    let mut names: Vec<&str> = match name {
        "String" => tc::STRING_BUILTIN_METHODS
            .iter()
            .chain(tc::STRING_BUILDING_METHODS)
            .copied()
            .collect(),
        "Str" => tc::STRING_BUILTIN_METHODS
            .iter()
            .filter(|m| !tc::STRING_BUILDING_METHODS.contains(m))
            .copied()
            .collect(),
        "Array" => ARRAY_OWN_METHODS
            .iter()
            .chain(tc::ARRAY_SLICE_METHODS)
            .copied()
            .collect(),
        "Slice" => tc::SLICE_BUILTIN_METHODS
            .iter()
            .chain(tc::SLICE_MUTATING_METHODS)
            .copied()
            .collect(),
        "Vec" => tc::VEC_METHOD_NAMES.to_vec(),
        "Map" => tc::MAP_BUILTIN_METHODS.to_vec(),
        "Set" => tc::SET_BUILTIN_METHODS.to_vec(),
        "SortedMap" => tc::SORTED_MAP_BUILTIN_METHODS.to_vec(),
        "SortedSet" => tc::SORTED_SET_BUILTIN_METHODS.to_vec(),
        _ => Vec::new(),
    };
    let source = BUILTIN_TYPES
        .iter()
        .find(|b| b.name == name)
        .map(|b| b.source_name);
    let mut from_source: Vec<String> = Vec::new();
    if let Some(source) = source {
        for (_, program) in library_programs() {
            for item in &program.items {
                if impl_target(item) != Some(source) {
                    continue;
                }
                if let Item::ImplBlock(imp) = item {
                    if imp.trait_name.is_some() {
                        continue;
                    }
                    for m in imp.items.iter().filter_map(|i| match i {
                        crate::ast::ImplItem::Method(m) => Some(m),
                        _ => None,
                    }) {
                        if is_program_name(&m.name) {
                            from_source.push(m.name.clone());
                        }
                    }
                }
            }
        }
    }
    // An Array reaches a source `impl Slice` method through its view only
    // where the typechecker routes it; keep the Array list to its tables.
    if name != "Array" {
        names.extend(from_source.iter().map(String::as_str));
    }
    let mut out: Vec<String> = names.into_iter().map(str::to_string).collect();
    out.sort();
    out.dedup();
    out
}

/// The library's Kāra-bodied methods ([`crate::prelude::LIBRARY_SOURCES`]),
/// parsed once.
fn library_programs() -> &'static [(&'static str, crate::ast::Program)] {
    static PROGRAMS: std::sync::LazyLock<Vec<(&'static str, crate::ast::Program)>> =
        std::sync::LazyLock::new(|| {
            crate::prelude::LIBRARY_SOURCES
                .iter()
                .chain(std::iter::once(&(
                    "source/regex.kara",
                    include_str!("../runtime/stdlib/source/regex.kara"),
                )))
                .enumerate()
                .map(|(i, (name, src))| {
                    (
                        *name,
                        crate::parse_at_offset(src, usize::MAX / 8 + i * (1 << 24)).program,
                    )
                })
                .collect()
        });
    &PROGRAMS
}

/// The signature a source `impl` gives `method` on `source`, if any.
fn source_signature(source: &str, method: &str) -> Option<String> {
    for (_, program) in library_programs() {
        for item in &program.items {
            if impl_target(item) != Some(source) {
                continue;
            }
            if let Item::ImplBlock(imp) = item {
                if let Some(m) = imp.items.iter().find_map(|i| match i {
                    crate::ast::ImplItem::Method(m) if m.name == method => Some(m),
                    _ => None,
                }) {
                    return Some(crate::formatter::render_fn_head(m));
                }
            }
        }
    }
    None
}

/// A built-in type's page: its stub, the opening prose of its library
/// section, and a table of every method the typechecker answers on it.
fn builtin_item(b: &BuiltinType, base: usize) -> Option<Item> {
    let parsed = crate::parse_at_offset(b.decl, base);
    let mut item = parsed.program.items.into_iter().next()?;
    let page = library_page(b.doc.0);
    let text = section(page, b.doc.1);
    let intro: String = text
        .trim_start()
        .split("\n\n")
        .take_while(|p| !p.starts_with('|') && !p.starts_with("**"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let rows = if b.doc.0 == "strings.md" {
        method_rows(STRINGS_MD)
    } else {
        let mut rows = method_rows(section(COLLECTIONS_MD, "## `Slice[T]`"));
        rows.extend(method_rows(text));
        rows
    };
    let mut doc = format!(
        "{intro}\n\nThe library reference is `docs/library/{}` § {}.\n\n## Methods\n\n| Method | Signature | Notes |\n|---|---|---|\n",
        b.doc.0,
        b.doc.1.trim_start_matches("## ")
    );
    for m in builtin_methods(b.name) {
        let (sig, notes) = match rows.get(&m) {
            Some((sig, notes)) => (sig.clone(), notes.clone()),
            None => (
                source_signature(b.source_name, &m)
                    .map(|s| format!("`{s}`"))
                    .unwrap_or_default(),
                String::new(),
            ),
        };
        doc.push_str(&format!("| `{m}` | {sig} | {notes} |\n"));
    }
    if let Item::StructDef(s) = &mut item {
        s.doc_comment = Some(absolute_links(&doc));
    }
    Some(item)
}

fn item_target_or_name(item: &Item) -> Option<&str> {
    impl_target(item).or_else(|| item_name(item))
}

/// The parser's signature side tables of every library source. Their
/// spans are already disjoint (each source parses at its own base).
fn std_tables() -> crate::formatter::SignatureTables {
    let mut all = crate::formatter::SignatureTables::default();
    let programs = crate::prelude::STDLIB_PROGRAMS
        .iter()
        .map(|(_, p)| p)
        .chain(
            crate::prelude::GATED_STDLIB_PROGRAMS
                .iter()
                .map(|(_, p)| *p),
        );
    for program in programs {
        let t = crate::formatter::SignatureTables::from_program(program, 0);
        all.escaping_fn_types.extend(t.escaping_fn_types);
        all.mut_fn_types.extend(t.mut_fn_types);
        all.cross_task_fn_types.extend(t.cross_task_fn_types);
        all.paren_return_types.extend(t.paren_return_types);
        all.container_hashers.extend(t.container_hashers);
    }
    all
}

/// Render the standard library's pages under `output_dir`.
pub fn build_std_docs(output_dir: &Path) -> Result<DocBuildResult, DocBuildError> {
    let tree = std_tree();
    crate::doc::build_docs_with(
        &tree,
        output_dir,
        None,
        &DocOptions {
            public_only: false,
            callable_surface: true,
            use_note: Some(Box::new(use_note)),
            tables: Some(std_tables()),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_two_modules_define_links_to_the_shorter_path() {
        let table = crate::doc::build_link_table(&std_tree(), false);
        assert_eq!(
            table.get("Duration").map(String::as_str),
            Some("std/time/Duration.html")
        );
        assert_eq!(
            table.get("Mutex").map(String::as_str),
            Some("std/sync/Mutex.html")
        );
        assert_eq!(
            table.get("Vec").map(String::as_str),
            Some("prelude/Vec.html")
        );
    }

    /// Every method the typechecker's tables give a built-in type is a row
    /// of that type's page, so a method added to a table cannot go
    /// undocumented (B-2026-12-02-229).
    #[test]
    fn every_builtin_method_the_typechecker_knows_is_on_its_page() {
        use crate::typechecker as tc;
        let tree = std_tree();
        let prelude = tree
            .modules
            .iter()
            .find(|m| m.path == [PRELUDE])
            .expect("prelude module");
        let page = |name: &str| -> String {
            prelude
                .items
                .iter()
                .find_map(|i| match i {
                    Item::StructDef(s) if s.name == name => s.doc_comment.clone(),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no page for {name}"))
        };
        let tables: [(&str, Vec<&str>); 4] = [
            (
                "String",
                tc::STRING_BUILTIN_METHODS
                    .iter()
                    .chain(tc::STRING_BUILDING_METHODS)
                    .copied()
                    .collect(),
            ),
            (
                "Str",
                tc::STRING_BUILTIN_METHODS
                    .iter()
                    .filter(|m| !tc::STRING_BUILDING_METHODS.contains(m))
                    .copied()
                    .collect(),
            ),
            ("Array", tc::ARRAY_SLICE_METHODS.to_vec()),
            (
                "Slice",
                tc::SLICE_BUILTIN_METHODS
                    .iter()
                    .chain(tc::SLICE_MUTATING_METHODS)
                    .copied()
                    .collect(),
            ),
        ];
        for (ty, methods) in tables {
            let doc = page(ty);
            for m in methods {
                assert!(
                    doc.contains(&format!("| `{m}` |")),
                    "`{ty}.{m}` is not on {ty}'s page"
                );
            }
        }
        // A building method is not offered on the read-only view.
        assert!(!page("Str").contains("| `push_str` |"));
    }

    #[test]
    fn std_pages_list_callable_methods_and_only_pub_fields() {
        // B-2026-12-04-72: most std methods are written without `pub`
        // yet callable; private fields are not nameable.
        let dir = std::env::temp_dir().join(format!("kara-doc-std-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        build_std_docs(&dir).expect("std docs");
        let vec = std::fs::read_to_string(dir.join("prelude/Vec.html")).expect("Vec page");
        assert!(vec.contains("Methods") && vec.contains("push"), "Vec page");
        let pool = std::fs::read_to_string(dir.join("std/pool/Pool.html")).expect("Pool page");
        assert!(
            !pool.contains("handle_id"),
            "Pool page lists a private field"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copied_prose_links_to_the_repository() {
        assert_eq!(
            absolute_links("see [§9](../design.md#9-traits) and [s](strings.md), [x](#here)"),
            "see [§9](https://github.com/karalang/kara/blob/main/docs/design.md#9-traits) and \
             [s](https://github.com/karalang/kara/blob/main/docs/library/strings.md), [x](#here)"
        );
    }

    #[test]
    fn the_prelude_list_is_read_from_the_library_readme() {
        let names = readme_prelude_names();
        for n in ["Option", "Vec", "Map", "Display", "Iterator", "drop"] {
            assert!(names.contains(n), "{n} missing from {names:?}");
        }
        assert!(!names.contains("Mutex"));
    }
}
