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
    // An impl goes beside its type, so the type's page lists its methods.
    for imp in impls {
        if let Some(module) = impl_target(&imp).and_then(|t| home.get(t)) {
            modules.get_mut(module).expect("home module").push(imp);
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

    #[test]
    fn the_prelude_list_is_read_from_the_library_readme() {
        let names = readme_prelude_names();
        for n in ["Option", "Vec", "Map", "Display", "Iterator", "drop"] {
            assert!(names.contains(n), "{n} missing from {names:?}");
        }
        assert!(!names.contains("Mutex"));
    }
}
