// src/resolver.rs

//! Name resolution for the Kāra language.
//!
//! Walks the AST produced by the parser, builds a symbol table, resolves all
//! name references to their definitions, and reports errors for undefined
//! names, duplicates, and visibility violations.

use crate::ast::*;
use crate::edit_distance::suggest_similar;
use crate::ids::NodeId;
use crate::module::{self, ModuleId, ProgramTree};
use crate::token::Span;
use rustc_hash::FxHashMap;
use std::collections::{HashMap, HashSet};

mod collect;
mod resolve_block;
mod resolve_items;
mod resolve_refs;

// ── IDs ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SymbolId(pub usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScopeId(pub usize);

/// HashMap key derived from a Span's (offset, length).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SpanKey(pub usize, pub usize);

impl SpanKey {
    pub fn from_span(span: &Span) -> Self {
        SpanKey(span.offset, span.length)
    }
}

// ── Symbols ──────────────────────────────────────────────────────

/// What one expression or pattern names: the symbol its first path segment
/// resolved to, and the path segments after that one (`E.A` resolves `E` and
/// keeps `["A"]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeRef {
    pub symbol: SymbolId,
    pub rest: Vec<String>,
    /// A library body's call of a builtin the program declares a function
    /// of the same name as ([`Resolver::library_builtin`]).
    pub builtin: bool,
}

#[derive(Debug, Clone)]
pub struct Symbol {
    pub id: SymbolId,
    pub name: String,
    pub kind: SymbolKind,
    pub span: Span,
    pub is_pub: bool,
    pub scope: ScopeId,
}

#[derive(Debug, Clone)]
pub enum SymbolKind {
    Variable {
        is_mut: bool,
    },
    Function {
        param_names: Vec<String>,
    },
    Struct {
        field_names: Vec<String>,
    },
    /// `union NAME { ... }` — FFI union type declaration. Holds the
    /// field-name list parallel to [`Struct`] so the resolver can
    /// validate field references against the declared names. Like
    /// structs, unions are a type-namespace entry; unlike structs,
    /// downstream phases enforce per-field `Copy` bounds, require
    /// `#[repr(C)]`, and gate field reads behind `unsafe { ... }`
    /// (use-site rules ship in follow-up slices — see phase 5
    /// tracker line 549).
    Union {
        field_names: Vec<String>,
    },
    Enum {
        variant_names: Vec<String>,
    },
    EnumVariant {
        parent_enum: SymbolId,
        variant_kind: VariantSymbolKind,
    },
    Trait {
        method_names: Vec<String>,
    },
    /// `trait NAME = bound1 + bound2 + ...;` — recognized at parse but
    /// not yet expanded. Use sites in typechecker emit
    /// `E_TRAIT_ALIAS_NOT_IMPLEMENTED_YET`. Bound substitution lands in
    /// P1 (see `docs/deferred.md` § Trait Aliases — Expansion).
    TraitAlias,
    Constant,
    TypeParam,
    /// `const N: Type` const-generic parameter. Distinguished from
    /// `TypeParam` so the typechecker's declaration-site permitted-type
    /// check (spec at `design.md § Type Inference > Const generic
    /// parameters`) can branch on the symbol kind. The associated type
    /// expression is read from the source AST during typechecking.
    ConstParam,
    EffectResource,
    EffectGroup,
    EffectVerb,
    TypeAlias,
    Module,
    Import {
        path: Vec<String>,
    },
    SelfValue,
    ExternFunction,
    Primitive,
    DistinctType,
    /// Opaque foreign type declared inside an `unsafe extern "ABI" { ... }`
    /// block: `type Name;`. The Kāra side knows the name but neither the
    /// size, alignment, nor field layout — values of the type can only
    /// appear behind a pointer (`*const`/`*mut`) or reference
    /// (`ref`/`mut ref`). The typechecker rejects by-value uses with
    /// `E_OPAQUE_TYPE_REQUIRES_INDIRECTION`.
    OpaqueForeignType,
}

#[derive(Debug, Clone)]
pub enum VariantSymbolKind {
    Unit,
    Tuple(usize),
    Struct(Vec<String>),
}

// ── Scopes ──────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Scope {
    pub id: ScopeId,
    pub parent: Option<ScopeId>,
    pub kind: ScopeKind,
    pub names: HashMap<String, SymbolId>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ScopeKind {
    Global,
    Function,
    Block,
    Impl { target_type: String },
    Closure,
    Loop,
    MatchArm,
}

// ── Symbol Table ────────────────────────────────────────────────

pub struct SymbolTable {
    /// Symbol ids of the scope-0 prelude FUNCTIONS (`println`, `spawn`, …).
    /// Builtins are not first-class values, so a reference to one outside call
    /// position is an error — but the check keys on the resolved SYMBOL, not
    /// the name, so a local that shadows a builtin (`let println = 5;
    /// println;`) stays legal. B-2026-08-02-6.
    pub prelude_fn_ids: std::collections::HashSet<SymbolId>,
    /// Symbol ids of the prelude variants a pattern may write bare and an
    /// expression may not, with their enum (B-2026-10-21-32).
    pub pattern_variant_ids: std::collections::HashMap<SymbolId, &'static str>,
    symbols: Vec<Symbol>,
    scopes: Vec<Scope>,
    current_scope: ScopeId,
    pub type_methods: HashMap<String, Vec<SymbolId>>,
    /// Trait bounds recorded for `TypeParam` symbols (generic parameters). The
    /// stored list is the union of inline bounds (`T: Bound`) and where-clause
    /// bounds (`where T: Bound`) — both apply simultaneously per design. Used
    /// by the typechecker to dispatch `T.method(args)` and bare `method(args)`
    /// calls to methods declared on a bound trait.
    pub generic_param_bounds: HashMap<SymbolId, Vec<TraitBound>>,
    /// `#[deprecated]` payload keyed by the deprecated symbol's id. Slice 3b
    /// plumbing for the use-site `deprecated` lint — populated at definition
    /// time by `collect::collect_*` for the seven attribute-bearing item
    /// kinds plus variants / trait methods / module consts / type aliases.
    /// Slice 4 (use-site warning emission) reads via [`Self::deprecation_for`]
    /// once the lint registry / emission infrastructure lands. Sidecar shape
    /// is preferred over a field on `Symbol` because most symbols are not
    /// deprecated; matches the `generic_param_bounds` pattern.
    pub deprecations: HashMap<SymbolId, Deprecation>,
    /// `#[unstable]` payload keyed by the symbol's id (phase-8 line 49).
    /// Populated by `collect::collect_*` at every site that records
    /// deprecation; consulted by the use-site `unstable_api` lint via
    /// [`Self::unstable_for`]. Same sidecar shape as `deprecations` — most
    /// symbols are stable, so out-of-band storage avoids growing every
    /// `Symbol` for a sparse annotation.
    pub unstables: HashMap<SymbolId, Unstable>,
}

impl Default for SymbolTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SymbolTable {
    pub fn new() -> Self {
        let global_scope = Scope {
            id: ScopeId(0),
            parent: None,
            kind: ScopeKind::Global,
            names: HashMap::new(),
        };
        let mut table = SymbolTable {
            prelude_fn_ids: std::collections::HashSet::new(),
            pattern_variant_ids: std::collections::HashMap::new(),
            symbols: Vec::new(),
            scopes: vec![global_scope],
            current_scope: ScopeId(0),
            type_methods: HashMap::new(),
            generic_param_bounds: HashMap::new(),
            deprecations: HashMap::new(),
            unstables: HashMap::new(),
        };
        table.register_primitives();
        table
    }

    /// Seed scope 0 with every prelude name. CR-24 slice 8 routes the lists
    /// through `crate::prelude` so the resolver, the typechecker, and the
    /// synthetic `std.prelude` module entry in [`crate::module::ProgramTree`]
    /// agree on a single source of truth. The actual symbol kinds still
    /// match what the rest of the resolver expects (primitives for type and
    /// trait names; functions for compiler builtins and enum variants), so
    /// there is no behaviour change at this layer.
    fn register_primitives(&mut self) {
        let synthetic_span = Span {
            line: 0,
            column: 0,
            offset: 0,
            length: 0,
        };

        let push = |table: &mut SymbolTable, name: &str, kind: SymbolKind| {
            let id = SymbolId(table.symbols.len());
            table.symbols.push(Symbol {
                id,
                name: name.to_string(),
                kind,
                span: synthetic_span,
                is_pub: true,
                scope: ScopeId(0),
            });
            table.scopes[0].names.insert(name.to_string(), id);
        };

        for name in crate::prelude::PRELUDE_PRIMITIVES {
            push(self, name, SymbolKind::Primitive);
        }
        for name in crate::prelude::PRELUDE_FUNCTIONS {
            push(
                self,
                name,
                SymbolKind::Function {
                    param_names: Vec::new(),
                },
            );
            // B-2026-08-02-6 — remember the id so a non-call reference can be
            // rejected without also rejecting a user binding of the same name.
            if let Some(sym) = self.scopes[0].names.get(*name).copied() {
                self.prelude_fn_ids.insert(sym);
            }
        }
        for name in crate::prelude::PRELUDE_TYPES {
            push(self, name, SymbolKind::Primitive);
        }
        for name in crate::prelude::PRELUDE_TRAITS {
            push(self, name, SymbolKind::Primitive);
        }
        for name in crate::prelude::PRELUDE_VARIANTS {
            push(
                self,
                name,
                SymbolKind::Function {
                    param_names: Vec::new(),
                },
            );
        }
        for &(name, enum_name) in crate::prelude::PATTERN_VARIANTS {
            push(
                self,
                name,
                SymbolKind::Function {
                    param_names: Vec::new(),
                },
            );
            if let Some(sym) = self.scopes[0].names.get(name).copied() {
                self.pattern_variant_ids.insert(sym, enum_name);
            }
        }
        for name in crate::prelude::PRELUDE_EFFECT_RESOURCES {
            push(self, name, SymbolKind::EffectResource);
        }

        // `Type` is the built-in comptime pseudotype (substrate 2) — the type
        // of a first-class type value. It appears in annotation position on
        // `comptime T: Type` parameters and must resolve as a known type name;
        // the typechecker maps it to the `Type` pseudotype and gates its use
        // to comptime contexts. Spec: deferred.md § Comptime — Types as
        // first-class values.
        push(self, "Type", SymbolKind::Primitive);

        // Comptime stdlib surface (substrates 3–4): `compiler` and `ast` are
        // comptime-only magic modules (`compiler.error(msg)`, `ast.expr(s)`,
        // `ast.item(s)`), and `Expr` / `Item` are the AST-node pseudotypes the
        // quasi-quote builders return (`Item` is the derive-desugaring return
        // element — `derive_x(comptime T: Type) -> Vec[Item]`). Registered as
        // always-visible names; the typechecker gates their use to comptime
        // contexts. Spec: deferred.md § Comptime — AST builder API / Comptime
        // stdlib surface / Code generation and derive desugaring.
        push(self, "compiler", SymbolKind::Module);
        push(self, "ast", SymbolKind::Module);
        push(self, "Expr", SymbolKind::Primitive);
        push(self, "Item", SymbolKind::Primitive);

        // `process` is a built-in module (for `process::exit`). Not tracked
        // in `prelude.rs` because it is not part of the prelude per design —
        // it is a permanent magic module the resolver makes visible.
        push(self, "process", SymbolKind::Module);

        // `gpu` is the magic dispatch module (design.md § GPU Subset
        // Constraints): `gpu.dispatch(kernel, buffer)` runs a `#[gpu]` kernel
        // on the GPU. Registered so the lowercase receiver resolves like
        // `process` / `ast`; the typechecker + codegen + interpreter intercept
        // `gpu.dispatch` before it is treated as a value method (spike
        // slice-0c, `docs/spikes/gpu-wgsl-slice0.md`).
        push(self, "gpu", SymbolKind::Module);

        // Lowercase stdlib module aliases per design.md § I/O: users write
        // `env.args()`, `clock.now()`, `stdout.println(s)` — lowercase module,
        // capitalized resource name dispatches at interpreter/codegen layer.
        // The capitalized targets are `Env` / `Clock` / `RandomSource` /
        // `Stdin` / `Stdout` / `Stderr` / `FileSystem` (the alias table lives
        // in the interpreter's `eval_method_call` and codegen's
        // `ambient_resource_for_alias`); the lowercase method signatures are
        // registered as `env.functions` path entries in
        // `register_compiler_intrinsic_env`.
        for alias in ["env", "clock", "rand", "stdin", "stdout", "stderr", "fs"] {
            push(self, alias, SymbolKind::Module);
        }

        // `ptr` is a built-in module hosting the strict-provenance pointer
        // APIs (`ptr.addr`, `ptr.with_addr`, `ptr.expose`, `ptr.from_exposed`,
        // …) per `design.md § Pointer Provenance` (v60 item 20). Like
        // `process` / `env`, the entries are programmatically registered
        // in `env.functions` rather than living in baked `.kara` source —
        // function names cannot syntactically contain a `.`.
        push(self, "ptr", SymbolKind::Module);

        // `critical_section` is a built-in module hosting the RAII
        // interrupt-mask primitive (`critical_section.acquire()`, design.md §
        // Critical sections). Registered as a module symbol like `ptr` / `gpu`
        // so the lowercase receiver resolves (a local binding still shadows it
        // by name); the typechecker + codegen + interpreter intercept
        // `critical_section.acquire` before it is treated as a value method.
        push(self, "critical_section", SymbolKind::Module);

        // `cpu` is a built-in module hosting the runtime CPU-feature probe
        // (`cpu.supports("avx2") -> bool`, design.md § Multiversioning; the
        // `#[multiversion]` dispatch primitive). Registered like `ptr` / `gpu` /
        // `critical_section` so the lowercase receiver resolves (a local binding
        // still shadows it by name); the typechecker + codegen + interpreter
        // intercept `cpu.supports` before it is treated as a value method.
        push(self, "cpu", SymbolKind::Module);
    }

    pub fn push_scope(&mut self, kind: ScopeKind) -> ScopeId {
        let id = ScopeId(self.scopes.len());
        self.scopes.push(Scope {
            id,
            parent: Some(self.current_scope),
            kind,
            names: HashMap::new(),
        });
        self.current_scope = id;
        id
    }

    pub fn pop_scope(&mut self) {
        if let Some(parent) = self.scopes[self.current_scope.0].parent {
            self.current_scope = parent;
        }
    }

    pub fn current_scope_id(&self) -> ScopeId {
        self.current_scope
    }

    /// Whether the innermost function-like scope around the current one is
    /// a closure's rather than a function's.
    pub fn in_closure_body(&self) -> bool {
        let mut at = Some(self.current_scope);
        while let Some(id) = at {
            let scope = &self.scopes[id.0];
            match scope.kind {
                ScopeKind::Closure => return true,
                ScopeKind::Function | ScopeKind::Global => return false,
                _ => at = scope.parent,
            }
        }
        false
    }

    /// Reserved identifiers that cannot be used as user-defined names.
    pub(crate) const RESERVED_IDENTIFIERS: &'static [(&'static str, &'static str)] = &[
        ("Fn", "reserved for closure/function type constructor"),
        ("MutFn", "reserved for closure/function type constructor"),
        ("OnceFn", "reserved for closure/function type constructor"),
        (
            "split_by_variant",
            "reserved as a contextual keyword in layout blocks",
        ),
    ];

    pub fn define(
        &mut self,
        name: String,
        kind: SymbolKind,
        span: Span,
        is_pub: bool,
    ) -> Result<SymbolId, ResolveError> {
        // Check reserved identifiers
        for &(reserved, reason) in Self::RESERVED_IDENTIFIERS {
            if name == reserved {
                return Err(ResolveError {
                    message: format!("'{}' is {}", name, reason),
                    span,
                    kind: ResolveErrorKind::ReservedIdentifier,
                    suggestion: None,
                    replacement: None,
                    stub_hint: None,
                });
            }
        }

        let scope_id = self.current_scope;
        let scope = &self.scopes[scope_id.0];
        if let Some(&existing_id) = scope.names.get(&name) {
            let existing = &self.symbols[existing_id.0];
            // Allow user definitions to shadow prelude/built-in symbols (synthetic span 0:0)
            let is_prelude = existing.span.line == 0 && existing.span.column == 0;
            // An enum variant's bare name is a convenience, not a slot of
            // its own: `collect_enum` registers it only when nothing else
            // holds the name, so an item declared BEFORE the enum keeps it.
            // An item declared AFTER takes it over the same way, which makes
            // `enum Block { Heading(i64) }` beside `struct Heading` legal in
            // either order (B-2026-10-15-29). The variant stays reachable
            // through its enum.
            let variant_yields = matches!(existing.kind, SymbolKind::EnumVariant { .. })
                && !matches!(kind, SymbolKind::EnumVariant { .. });
            if !is_prelude && !variant_yields {
                return Err(ResolveError {
                    message: format!(
                        "'{}' is already defined in this scope (first defined at {}:{})",
                        name, existing.span.line, existing.span.column
                    ),
                    span,
                    kind: ResolveErrorKind::DuplicateDefinition,
                    suggestion: Some(format!(
                        "rename one of the two '{name}' definitions (and the uses meant for it), \
                         or remove the one that is not wanted"
                    )),
                    replacement: None,
                    stub_hint: None,
                });
            }
        }
        let id = SymbolId(self.symbols.len());
        self.symbols.push(Symbol {
            id,
            name: name.clone(),
            kind,
            span,
            is_pub,
            scope: scope_id,
        });
        self.scopes[scope_id.0].names.insert(name, id);
        Ok(id)
    }

    /// Like [`define`](Self::define) but permits *shadowing*: a name already
    /// bound in the current scope is replaced by a fresh symbol (new
    /// `SymbolId`, the old binding's name→id mapping is overwritten) instead
    /// of raising a duplicate-definition error. The old symbol stays in
    /// `symbols` so any use-site already resolved to it keeps pointing there;
    /// later lookups of the name find the new binding. Used only for
    /// `let`/`let mut` binding sites, where shadowing is a committed v1
    /// feature (design.md § Variables > Shadowing). Reserved-identifier
    /// rejection still applies.
    pub fn define_shadowable(
        &mut self,
        name: String,
        kind: SymbolKind,
        span: Span,
        is_pub: bool,
    ) -> Result<SymbolId, ResolveError> {
        for &(reserved, reason) in Self::RESERVED_IDENTIFIERS {
            if name == reserved {
                return Err(ResolveError {
                    message: format!("'{}' is {}", name, reason),
                    span,
                    kind: ResolveErrorKind::ReservedIdentifier,
                    suggestion: None,
                    replacement: None,
                    stub_hint: None,
                });
            }
        }

        let scope_id = self.current_scope;
        let id = SymbolId(self.symbols.len());
        self.symbols.push(Symbol {
            id,
            name: name.clone(),
            kind,
            span,
            is_pub,
            scope: scope_id,
        });
        // Overwrites any existing same-scope binding (shadowing) or inserts.
        self.scopes[scope_id.0].names.insert(name, id);
        Ok(id)
    }

    pub fn lookup(&self, name: &str) -> Option<&Symbol> {
        let mut scope_id = self.current_scope;
        loop {
            let scope = &self.scopes[scope_id.0];
            if let Some(&sym_id) = scope.names.get(name) {
                return Some(&self.symbols[sym_id.0]);
            }
            {
                let parent = scope.parent?;
                scope_id = parent
            }
        }
    }

    pub fn lookup_in_scope(&self, scope_id: ScopeId, name: &str) -> Option<&Symbol> {
        self.scopes[scope_id.0]
            .names
            .get(name)
            .map(|&id| &self.symbols[id.0])
    }

    pub fn get_symbol(&self, id: SymbolId) -> &Symbol {
        &self.symbols[id.0]
    }

    pub fn register_method(&mut self, type_name: &str, method_id: SymbolId) {
        self.type_methods
            .entry(type_name.to_string())
            .or_default()
            .push(method_id);
    }

    /// Append trait bounds to the entry for `param_id`. Idempotent on identical
    /// bounds is not enforced — callers should not record the same bound twice.
    pub fn record_generic_bounds(&mut self, param_id: SymbolId, bounds: &[TraitBound]) {
        if bounds.is_empty() {
            return;
        }
        self.generic_param_bounds
            .entry(param_id)
            .or_default()
            .extend(bounds.iter().cloned());
    }

    /// Record a `#[deprecated]` payload against `id`. Idempotent on identical
    /// payloads is not enforced — the parser already collapses duplicate
    /// `#[deprecated]` attributes on one item to the first (slice 1 E_DEPRECATED_DUPLICATE),
    /// so each symbol reaches us at most once.
    pub fn record_deprecation(&mut self, id: SymbolId, dep: Deprecation) {
        self.deprecations.insert(id, dep);
    }

    /// Look up the recorded `#[deprecated]` payload for `id`, if any.
    /// Used by the use-site lint emission pass in slice 4 (once the
    /// lint emission infrastructure lands at line 419 slice 4).
    pub fn deprecation_for(&self, id: SymbolId) -> Option<&Deprecation> {
        self.deprecations.get(&id)
    }

    /// Record a `#[unstable]` payload against `id` (phase-8 line 49).
    /// Idempotent on identical payloads is not enforced — the parser
    /// already collapses duplicate `#[unstable]` attributes on one item
    /// to the first (`E_UNSTABLE_DUPLICATE`), so each symbol reaches
    /// us at most once.
    pub fn record_unstable(&mut self, id: SymbolId, payload: Unstable) {
        self.unstables.insert(id, payload);
    }

    /// Look up the recorded `#[unstable]` payload for `id`, if any.
    /// Consulted by the use-site `unstable_api` lint emission pass
    /// (`TypeChecker::check_unstable_use_at`).
    pub fn unstable_for(&self, id: SymbolId) -> Option<&Unstable> {
        self.unstables.get(&id)
    }

    /// Trait bounds attached to `param_id`. Empty slice if the symbol is not a
    /// generic parameter or has no bounds.
    pub fn get_generic_bounds(&self, param_id: SymbolId) -> &[TraitBound] {
        self.generic_param_bounds
            .get(&param_id)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Iterate every registered symbol. Used by tests that need to assert
    /// on symbols defined in nested scopes (e.g. generic params inside a
    /// function body) that aren't reachable via `lookup_in_scope` against
    /// the global scope.
    pub fn all_symbols(&self) -> &[Symbol] {
        &self.symbols
    }

    pub fn lookup_method(&self, type_name: &str, method_name: &str) -> Option<&Symbol> {
        self.type_methods.get(type_name).and_then(|methods| {
            methods
                .iter()
                .map(|&id| &self.symbols[id.0])
                .find(|sym| sym.name == method_name)
        })
    }

    /// Collect all visible names from the current scope chain (for typo suggestions).
    ///
    /// Inner scope first — `suggest_similar` keeps the EARLIEST candidate at a
    /// given distance, so the walk order is what makes a nearer binding win a
    /// tie. That part is deliberate and preserved; what is added here is a sort
    /// WITHIN each scope (B-2026-08-14-34 leg A). `Scope::names` is a
    /// `HashMap`, so two same-scope names at equal distance used to be
    /// separated by per-process hash order, and the suggestion — plus the
    /// machine-applicable edit built from it — changed between runs on
    /// identical input. Names in one scope carry no proximity signal to
    /// preserve, so alphabetical is the natural stable order.
    pub fn visible_names(&self) -> Vec<&str> {
        let mut names = Vec::new();
        let mut scope_id = self.current_scope;
        loop {
            let scope = &self.scopes[scope_id.0];
            let mut scope_names: Vec<&str> = scope.names.keys().map(String::as_str).collect();
            scope_names.sort_unstable();
            for name in scope_names {
                names.push(name);
            }
            match scope.parent {
                Some(parent) => scope_id = parent,
                None => break,
            }
        }
        names
    }
}

// ── Errors ──────────────────────────────────────────────────────

/// A precise source-text edit attached to a diagnostic. Consumers like
/// `karac fix` apply each edit by replacing `source[offset..offset+length]`
/// with `replacement`. Distinct from `suggestion` (a free-form
/// human-readable hint): `TextEdit` is *machine-applicable* — only attached
/// where the compiler can name an exact byte range and a verbatim
/// replacement (today: `did you mean` corrections on undefined names /
/// types where the resolver knows the misspelled identifier's span and
/// the visible-name candidate).
#[derive(Debug, Clone)]
pub struct TextEdit {
    pub offset: usize,
    pub length: usize,
    pub replacement: String,
}

impl TextEdit {
    /// Whether this is a `Clone` fix (a `#[derive(Clone)]` or a `Clone`
    /// bound) rather than a `Copy` one; the `Copy` derive names `Clone` too,
    /// as `Copy` needs it (design.md §9 Derive).
    pub fn adds_clone(&self) -> bool {
        self.replacement.contains("Clone") && !self.replacement.contains("Copy")
    }
}

#[derive(Debug, Clone)]
pub struct ResolveError {
    pub message: String,
    pub span: Span,
    pub kind: ResolveErrorKind,
    pub suggestion: Option<String>,
    /// Machine-applicable edit, when one can be derived. `karac fix` walks
    /// the diagnostics produced by the resolver looking for `Some(...)`
    /// here and applies each edit to the source file. `None` means the
    /// suggestion (if any) is descriptive only — humans can act on it but
    /// no precise byte-range rewrite was synthesized. Boxed so the sparse
    /// case (most errors carry no edit) doesn't bloat the enum's payload
    /// in fallible-resolver paths that return `Result<_, ResolveError>`.
    pub replacement: Option<Box<TextEdit>>,
    /// Signature-from-call-site stub proposal for unresolved-call sites
    /// inside `_test.kara` files (phase-5-diagnostics line 633). Carries
    /// the inferred function signature so the CLI JSON envelope can emit
    /// a `hints[].diff` entry pointing at the sibling production file.
    /// `None` for every other resolver diagnostic. Slice 1 ships with
    /// all-`_` argument types; slice 2 fills literal-derived types where
    /// the resolver can infer them locally.
    pub stub_hint: Option<Box<StubHint>>,
}

/// A signature proposal emitted alongside an unresolved-call diagnostic
/// inside a `_test.kara` file — the classic TDD red opener where the test
/// references a function the user is about to write. The CLI lifts this
/// into a `hints[].diff` entry whose `new` field is the rendered stub
/// source. See deferred.md § P1 § Signature-from-Call-Site Stub
/// Diagnostic.
#[derive(Debug, Clone)]
pub struct StubHint {
    /// The unresolved callee name — becomes the function name in the
    /// proposed stub.
    pub callee_name: String,
    /// One entry per call argument. Slice 1 always emits
    /// `inferred_type: None` (rendered as `_`); slice 2 fills literal-
    /// derived types (`add(2, 3)` → `i32, i32`).
    pub args: Vec<StubArg>,
    /// Return type when the resolver can infer it locally (e.g. from a
    /// surrounding `assert_eq(call, literal)` context). `None` →
    /// rendered as `_`. Slice 1 always emits `None`.
    pub return_type: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StubArg {
    /// `None` → `_` placeholder. Some(type) → concrete type from
    /// best-effort literal-argument inference (slice 2).
    pub inferred_type: Option<String>,
}

impl StubHint {
    /// Render the proposed stub as a self-contained Kāra item — a
    /// `fn name(arg0: T0, arg1: T1) -> R { todo() }` block, trailing
    /// newline included. Slot all unknown types as `_` per the deferred-
    /// design contract.
    pub fn render_source(&self) -> String {
        let params: Vec<String> = self
            .args
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let ty = a.inferred_type.as_deref().unwrap_or("_");
                format!("arg{}: {}", i, ty)
            })
            .collect();
        let ret = self.return_type.as_deref().unwrap_or("_");
        format!(
            "fn {}({}) -> {} {{\n    todo()\n}}\n",
            self.callee_name,
            params.join(", "),
            ret
        )
    }
}

/// B-2026-10-14-30 — the operator traits a user type may implement on the
/// v2 pipelines, by the method each operator calls: the binary arithmetic
/// and bitwise traits, and the unary `Neg` and `Not` (B-2026-10-14-33).
pub const USER_OPERATOR_TRAITS: &[&str] = &[
    "Add", "Sub", "Mul", "Div", "Rem", "BitAnd", "BitOr", "BitXor", "Shl", "Shr", "Neg", "Not",
    "Index", "IndexMut", "IndexSet",
];

#[derive(Debug, Clone, PartialEq)]
pub enum ResolveErrorKind {
    /// `W_OPAQUE_TYPE_REDECLARED` — a second `type Foo;` in an `unsafe
    /// extern { }` block, where `Foo` is already an opaque foreign type in
    /// the same scope. design.md §15 makes it a warning, not the duplicate
    /// definition error, because the C side has the final word on whether
    /// both mean the same C type (B-2026-11-16-239). NOTE severity: the
    /// program still compiles, and the first declaration is the one used.
    OpaqueTypeRedeclared,
    /// `float_in_serialized_type` (B-2026-08-21-2) — an `f32`/`f64` field in a
    /// `#[derive(Serialize)]` / `#[derive(Deserialize)]` struct. design.md
    /// § Floating point > Serialization: "JSON has no NaN encoding,
    /// MessagePack/Protobuf carry IEEE bits but consumers may diverge. The
    /// lint is a warning, suppressible PER-FIELD with
    /// `#[allow(float_in_serialized_type)]`."
    ///
    /// Per-FIELD, not per-struct: a type may legitimately carry one float that
    /// the author has reasoned about beside others that they have not, so the
    /// suppression has to land where the reasoning is. NOTE severity — a float
    /// in a serialized type is legal, just worth knowing about.
    ///
    /// The derive machinery itself is deferred post-v1, but the ATTRIBUTE
    /// parses and typechecks today, so the trigger is decidable now and the
    /// lint is not vacuous.
    FloatInSerializedType,
    UndefinedName,
    DuplicateDefinition,
    ReservedIdentifier,
    /// A fresh binding a pattern introduces (`let`, `for`, a `match` arm,
    /// `if let`) whose name is not Value-class (design.md §3 CN-2;
    /// B-2026-11-06-18). Parameters get the parser's check; a pattern's bare
    /// name is a binding only once the resolver knows it names no variant.
    BindingNameClass,
    PrivateAccess,
    UndefinedType,
    UndefinedVariant,
    UndefinedField,
    UndefinedLabel,
    /// User-defined `impl Add for MyType` (and peers) — operator-trait
    /// implementations are restricted to stdlib types in v1.
    OperatorTraitImplRestricted,
    /// User-defined `impl Into[T] for S` / `impl TryInto[T] for S` —
    /// rejected because these are derived from `From` / `TryFrom` via blanket
    /// impl. The user must implement `From` / `TryFrom` instead.
    IntoTraitImplNotAllowed,
    /// `trait Sink[with E]` — a trait takes no effect variable in v1; its
    /// methods may use their impl's or their own (design.md § Effect
    /// variables). An `impl[with E]` is allowed.
    TraitEffectVarNotAllowed,
    /// An effect variable written where a type goes (`x: E`), or a type
    /// parameter written in a `with` clause (`with T`): the two kinds never
    /// stand in for each other (design.md § Effect variables).
    EffectVarKindMismatch,
    /// A public signature writes a type that declares `[with E]` without its
    /// effect argument (design.md § Effect variables).
    EffectArgsMissingInPublicSignature,
    /// `import a.b.c;` — the prefix `a.b` does not match any module in the
    /// project graph (CR-24 slice 5, `E0112`).
    UnknownModule,
    /// `import a.b.Item;` — `a.b` exists but has no top-level `Item`, and
    /// `a.b.Item` is not itself a module (CR-24 slice 5, `E0113`).
    UnknownItemInModule,
    /// Cross-module visibility violation: the imported or referenced item is
    /// declared `private` (same-directory-only) and the importer lives in a
    /// different directory (CR-24 slice 6, `E0111`).
    PrivateItemAccess,
    /// A name exposed by two `import path.*;` wildcards is USED. design.md
    /// § Module System makes the collision itself legal — every other name
    /// from both wildcards still works — and defers the error to the use
    /// site, which is what this kind reports.
    ///
    /// `E0124`, allocated from the resolver's own band. design.md § Module
    /// System wrote `E0226` for it, which is the TYPECHECKER's band (pinned by
    /// `explain::tests::resolver_numeric_codes_live_in_the_resolve_band`) and
    /// was, at that time, also spelled for a second, unrelated diagnostic in
    /// the same document — `E0226 ConflictingPlatformModule`,
    /// § Platform-specific modules. The spec text was corrected to E0124 when
    /// this landed; the other E0226 was struck from the spec rather than
    /// renumbered, its condition being unreachable (B-2026-08-20-25).
    AmbiguousWildcardImport,
    /// `effect resource CompileTimeEnv;` or `effect resource CompileTimeHeap;`
    /// — these names are reserved for the deferred comptime feature (`E0114`).
    ReservedEffectResource,
    /// `#[compiler_builtin]` on an item in user code. The attribute is
    /// reserved for stdlib source baked into the compiler binary
    /// (CR-202 slice 1). `E0115`.
    CompilerBuiltinReserved,
    /// `#[non_exhaustive]` placed on an item that does not support it.
    /// The attribute is valid only on `pub struct` and `pub enum`
    /// declarations — placing it on a private type, a trait, a
    /// function, an impl block, a type alias, or an individual
    /// enum variant is rejected with `E_NON_EXHAUSTIVE_INVALID_TARGET`.
    /// See design.md § `#[non_exhaustive]` for Evolvable Public Types.
    NonExhaustiveInvalidTarget,
    /// `#[track_caller]` placed on an item that is not a `fn`
    /// declaration. The attribute redirects the panic-site source
    /// location and only makes sense on functions (trait method
    /// declarations also accept it once attribute support on trait
    /// methods lands — that's a separate enabling change). See
    /// design.md § Error Handling > "Stdlib panic-emitters report the
    /// caller's source location". `E0118`.
    TrackCallerInvalidTarget,
    /// `#[gpu]` placed on an item that is not a `fn` declaration. The
    /// attribute is the GPU-subset *constraint* marker — it asserts a
    /// function uses only GPU-compatible features and makes it
    /// GPU-callable, so it only makes sense on functions (free `fn`,
    /// inherent / trait-impl method, trait method declaration). Placing
    /// it on a struct / enum / union / trait / impl block / const / type
    /// alias, or a field / variant, is rejected with
    /// `E_GPU_INVALID_TARGET`. See design.md § GPU Subset Constraints.
    /// `E0800`.
    GpuInvalidTarget,
    /// A codegen-hint attribute (`#[inline]`, `#[inline(always)]`,
    /// `#[inline(never)]`, `#[cold]`) placed on an item that is not an
    /// inlinable function body — a struct/enum/union/trait/impl-block/
    /// const/type-alias, an enum variant, a field, or an entire `impl`
    /// block. The hints attach per named function (free `fn`, inherent
    /// / trait-impl method, trait method declaration, `extern "C" fn`
    /// definition, `Drop` destructor). See design.md § Codegen Hint
    /// Attributes > "Where they may appear". `E_CODEGEN_HINT_INVALID_POSITION`.
    CodegenHintInvalidTarget,
    /// A codegen-hint attribute placed on a foreign-function
    /// *declaration* inside `unsafe extern { ... }`. There is no
    /// Kāra-side body to inline; the compiler cannot reach inside a
    /// foreign symbol. `E_CODEGEN_HINT_ON_EXTERN_DECL`.
    CodegenHintOnExternDecl,
    /// `#[profile(...)]` placed on a non-`fn` item. The attribute
    /// asserts per-function profile compatibility and is fn-only at
    /// v1. Module-level placement is part of the spec but blocked on
    /// the module-attribute AST surface.
    ProfileInvalidTarget,
    /// A name inside `#[profile(...)]` doesn't match the closed v1
    /// set (`default` / `embedded` / `kernel`). The diagnostic lists
    /// the valid names.
    UnknownProfile,
    /// `#[deprecated]` placed on an `impl` block. The spec rejects
    /// this with `E_DEPRECATED_ON_IMPL` — impl-level deprecation
    /// would be ambiguous (which methods?); the user should
    /// deprecate the underlying methods individually. See design.md §
    /// `#[deprecated]` for Item Deprecation. `E0119`.
    DeprecatedOnImpl,
    /// `#[deprecated]` placed on a struct *field*. The spec defers
    /// field-level deprecation to post-v1 — use-site detection for
    /// field reads/writes is non-trivial and is bundled with the
    /// post-v1 lint expansion. `E_DEPRECATED_ON_FIELD`. `E0120`.
    DeprecatedOnField,
    /// `continue label` where `label` refers to a labeled block (rather
    /// than a loop). `continue` is only valid for loop labels — reject
    /// the use site with `error[E_CONTINUE_LABEL_BLOCK]`. The diagnostic
    /// carries a secondary span pointing at the labeled-block declaration
    /// so users can rename the label or restructure the block.
    /// See design.md § Loops > "Labeled blocks".
    ContinueOnBlockLabel,
    /// `#[no_such_thing]` — a bare-name attribute path whose name is not
    /// in the v1 recognised set. Emitted by
    /// [`crate::attribute_validator::validate_program_attributes`] (slice
    /// 2 of the `#[diagnostic::*]` attribute namespace entry; see
    /// design.md § Diagnostic Namespace Attributes and design.md §
    /// Tool-Namespaced Attributes for the bare-vs-namespaced
    /// discriminator). Mapped to `E_UNKNOWN_ATTRIBUTE` / `E0121`.
    UnknownAttribute,
    /// Phase-8 stdlib-floor § Compiler queries channel sub-item 5.
    /// Two attributes on the same item resolve the same query in
    /// conflicting ways — e.g. `#[inline]` + `#[cold]` (inlining
    /// query) or `#[no_rc]` + `#[prefer_rc]` (RC-fallback query).
    /// Conflict pairs are registered in
    /// [`crate::attribute_validator::QUERY_RESOLUTION_CONFLICT_PAIRS`].
    /// Mapped to `E_QUERY_RESOLUTION_CONFLICT`.
    QueryResolutionConflict,
    /// Phase-5 FFI unions slice 3b — `#[non_exhaustive]` placed on a
    /// `union` declaration. Distinct from the generic
    /// [`NonExhaustiveInvalidTarget`] because unions are an FFI
    /// boundary shape: their field list is determined by the C side
    /// and cannot be extended in a backwards-compatible way the way
    /// `pub struct` / `pub enum` can. The focused diagnostic body
    /// (`E_UNION_NON_EXHAUSTIVE_FORBIDDEN`) calls that reasoning out
    /// directly instead of routing through the generic "attribute is
    /// not valid on {kind}" template. Field-level `#[non_exhaustive]`
    /// inside a union still routes through the generic helper —
    /// the focused code is type-level only.
    UnionNonExhaustiveForbidden,
    /// `#[default]` placed anywhere other than on a unit enum variant
    /// under `#[derive(Default)]` — on a struct, struct field, function,
    /// type alias, distinct type, trait, impl block, const, or extern
    /// declaration. The position checker runs before the per-derive
    /// validators so the diagnostic is location-focused rather than
    /// coming out of the derive machinery. Mapped to
    /// `E_DEFAULT_ATTRIBUTE_INVALID_POSITION`. Phase-8 stdlib-floor
    /// item `#[derive(Default)]` / `#[default]` on enum variants.
    DefaultAttributeInvalidPosition,
    /// A derive helper on an item its derive does not read: `#[serde(...)]`
    /// anywhere but a struct, an enum, a field or a variant, and the protobuf
    /// derive's `#[karac::proto(...)]` / `#[karac::field(...)]` anywhere but a
    /// field. Mapped to `E_HELPER_ATTRIBUTE_INVALID_POSITION`
    /// (B-2026-11-05-17 follow-up).
    HelperAttributeInvalidPosition,
    /// `#[default]` on an enum variant whose enclosing enum does not
    /// carry `#[derive(Default)]` — the marker is inert without the
    /// derive, so the dead annotation is rejected rather than silently
    /// ignored. Mapped to `E_DEFAULT_ATTRIBUTE_WITHOUT_DERIVE`.
    DefaultAttributeWithoutDerive,
    /// A misplaced or ill-formed `#[panic_handler]`, or a second one
    /// (design.md § Panic handler). Mapped to `E_PANIC_HANDLER`.
    PanicHandlerInvalid,
    /// A `test "..." { }` block in a package file that is not a
    /// `_test.kara` file (design.md §14 Testing): `karac test` collects
    /// cases only from those, so the block would never run
    /// (B-2026-11-13-76). Mapped to `E_TEST_OUTSIDE_TEST_FILE`.
    TestOutsideTestFile,
    /// `#[default(...)]` or `#[default = ...]` — the `#[default]`
    /// attribute accepts no arguments. Mapped to
    /// `E_MALFORMED_ATTRIBUTE_ARGS`.
    MalformedAttributeArgs,
    /// `#[test(...)]` on a `fn` rather than a `test` block (design.md §14
    /// Testing; B-2026-11-17-15). Mapped to `E_TEST_ATTR_INVALID_TARGET`.
    TestAttributeInvalidTarget,
    /// An `R` of `#[test(requires: [R, ..])]` that is not a program-rooted
    /// resource: provider-rooted, or not a resource at all (core-semantics
    /// §14.13; B-2026-11-16-284). Mapped to `E_TEST_REQUIRES`.
    TestRequiresInvalid,
}

/// True for NOTE-severity resolve diagnostics — rendered `warning[resolve]`,
/// never counted toward an exit code, never fatal to a build.
///
/// The resolver had no such notion: every `ResolveError` was fatal, so a
/// diagnostic the spec calls a warning could only be spelled as an error.
/// Same one-predicate discipline as `effectchecker::kind_is_note`
/// (B-2026-08-21-2) — every gate consults this rather than open-coding the
/// list, which is how the effect side accumulated seventeen copies.
pub fn resolve_kind_is_note(kind: &ResolveErrorKind) -> bool {
    matches!(
        kind,
        ResolveErrorKind::FloatInSerializedType | ResolveErrorKind::OpaqueTypeRedeclared
    )
}

/// The LINT that governs a resolve diagnostic, when one does — the name a
/// reader must pass to `#[allow(...)]` / `-A`.
///
/// B-2026-08-25-24. Every kind here is lint-backed and suppressible, but both
/// renderers labelled them by PHASE (`warning[resolve]`), and the message text
/// does not repeat the lint name, so the warning carried no way back to the
/// attribute that silences it. The typecheck renderers had
/// already settled the rule: "the bracket is the actionable label", because
/// that is what `-A <name>` takes.
///
/// Kept beside [`resolve_kind_is_note`] and consulted by every renderer for
/// the same reason that predicate is: one list, so the text and JSON emitters
/// cannot drift apart. `None` for an ordinary hard error, which keeps its
/// phase label.
pub fn resolve_kind_lint_name(kind: &ResolveErrorKind) -> Option<&'static str> {
    match kind {
        ResolveErrorKind::FloatInSerializedType => Some("float_in_serialized_type"),
        _ => None,
    }
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{}: {}",
            self.span.line, self.span.column, self.message
        )
    }
}

// ── Result ──────────────────────────────────────────────────────

pub struct ResolveResult {
    pub resolutions: FxHashMap<SpanKey, SymbolId>,
    /// Every expression and pattern that names something, by [`NodeId`]: the
    /// symbol its first path segment resolved to, and the segments after it.
    /// [`crate::node_res`] turns these into DefIds.
    pub node_refs: FxHashMap<NodeId, NodeRef>,
    /// The binding pattern that defines each local variable, where the binding
    /// is a pattern node of its own.
    pub binding_nodes: FxHashMap<SymbolId, NodeId>,
    pub symbol_table: SymbolTable,
    pub errors: Vec<ResolveError>,
    /// Phase-8 stdlib-floor § Compiler queries channel sub-item 1.
    /// Stable item identity index: top-level item name → its `DefPath`.
    /// Built during item collection at single-file resolve time;
    /// project-mode multi-module assembly prepends module segments
    /// at the cli.rs pipeline level. Surface lock — future query
    /// catalogue entries consume this to mint stable `QueryId`s
    /// that survive unrelated source edits.
    pub def_paths: HashMap<String, crate::def_path::DefPath>,
    /// Phase-8 stdlib-floor § Compiler queries channel sub-item 2.
    /// Empty in v1; future catalogue entries push `CompilerQuery`
    /// values from the resolver here.
    pub queries: Vec<crate::queries::CompilerQuery>,
    /// Multi-edit fix envelopes keyed by the owning diagnostic's primary
    /// span — the resolver-side twin of `OwnershipCheckResult`'s field of
    /// the same name. A diagnostic whose fix spans more than one byte
    /// range cannot express itself through the single
    /// [`ResolveError::replacement`] slot, so it parks the whole edit list
    /// here instead; consumers apply every entry or none.
    ///
    /// B-2026-07-31-33: the first user is `E_MODULE_BINDING_NAMING`'s
    /// rename, which must rewrite the binding's *use sites* alongside its
    /// declaration. `replacement` and `error_fix_diffs` are mutually
    /// exclusive per diagnostic: a rename with use sites publishes only the
    /// envelope, precisely so a consumer that reads `replacement` alone
    /// applies nothing rather than the declaration half that breaks the
    /// program.
    pub error_fix_diffs: FxHashMap<SpanKey, Vec<TextEdit>>,
    /// B-2026-11-17-125: where a module-level `let` is refused
    /// (`E_MODULE_LET`, see [`Resolver::with_module_let_refused`]), the
    /// Const-class rename its `const` fix needs, keyed by the offset of the
    /// binding's name: the new name and an edit for each use site. Absent
    /// when the name is already Const-class, when no case change reaches
    /// Const-class, when a `pub` binding may be read from another module,
    /// or when a use site cannot be placed exactly.
    pub module_let_renames: FxHashMap<usize, ModuleLetRename>,
}

/// The rename an `E_MODULE_LET` fix applies with `let` → `const`
/// (B-2026-11-17-125).
#[derive(Debug, Clone)]
pub struct ModuleLetRename {
    /// The Const-class name.
    pub new_name: String,
    /// One edit per use site, in source order; the declaration is not one.
    pub uses: Vec<TextEdit>,
}

// ── Cross-module lookup helpers (CR-24 slice 5) ─────────────────

/// True iff the module at `path` exposes a top-level item called `name` —
/// either as a real item or via a `pub import` re-export (slice 7).
/// Visibility is **not** enforced here — `E0221` / `E0111` layer on top.
pub(crate) fn module_exposes_name(tree: &ProgramTree, path: &[String], name: &str) -> bool {
    module::module_exposes_item(tree, path, name)
}

pub(crate) fn module_top_level_names(tree: &ProgramTree, path: &[String]) -> Vec<String> {
    match tree.graph.by_path.get(path) {
        Some(&id) => module_top_level_names_for_id(tree, id),
        None => Vec::new(),
    }
}

/// List the names a module exposes to other modules — real top-level items
/// plus `pub import` re-exports (slice 7). Submodule re-exports are excluded
/// because they are not items.
fn module_top_level_names_for_id(tree: &ProgramTree, id: ModuleId) -> Vec<String> {
    let module = tree.module(id);
    let mut names = Vec::new();
    for item in &module.items {
        match item {
            Item::Function(f) => names.push(f.name.clone()),
            Item::StructDef(s) => names.push(s.name.clone()),
            Item::UnionDef(u) => names.push(u.name.clone()),
            Item::EnumDef(e) => names.push(e.name.clone()),
            Item::TraitDef(t) => names.push(t.name.clone()),
            Item::TraitAlias(t) => names.push(t.name.clone()),
            Item::MarkerTrait(t) => names.push(t.name.clone()),
            Item::ConstDecl(c) => names.push(c.name.clone()),
            Item::ModuleBinding(b) => names.push(b.name.clone()),
            Item::TypeAlias(t) => names.push(t.name.clone()),
            Item::DistinctType(d) => names.push(d.name.clone()),
            Item::ExternFunction(e) => names.push(e.name.clone()),
            Item::ExternBlock(b) => {
                for it in &b.items {
                    match it {
                        ExternItem::Function(f) => names.push(f.name.clone()),
                        ExternItem::OpaqueType(o) => names.push(o.name.clone()),
                    }
                }
            }
            Item::EffectResource(r) => names.push(r.name.clone()),
            Item::EffectGroup(g) => names.push(g.name.clone()),
            Item::EffectVerbDecl(v) => names.push(v.verb_name.clone()),
            Item::Import(imp) if imp.is_pub => {
                // `pub import` re-exports expose each bound item name at
                // the re-exporter's public surface. Submodule re-exports
                // are filtered out — they are module paths, not items.
                for ii in &imp.items {
                    let mut full = imp.path.clone();
                    full.push(ii.name.clone());
                    if tree.graph.lookup(&full).is_none() {
                        names.push(ii.alias.clone().unwrap_or_else(|| ii.name.clone()));
                    }
                }
            }
            // Enum variants surface through their parent enum; impl blocks
            // aren't top-level named items; non-`pub` imports stay internal;
            // use / alias / independent / layout have no importable name;
            // test cases are not callables and expose no cross-module name.
            Item::ImplBlock(_)
            | Item::LayoutDef(_)
            | Item::Import(_)
            | Item::AliasDecl(_)
            | Item::IndependentDecl(_)
            | Item::TestCase(_) => {}
        }
    }
    names
}

/// Find the `Visibility` that `name` has when looked up at `path` from an
/// outside module — following `pub import` re-export chains to the canonical
/// defining item. Returns `None` when the module or the item does not exist
/// (the slice-5 `E0112`/`E0113` diagnostics already cover those cases).
pub(crate) fn module_item_visibility(
    tree: &ProgramTree,
    path: &[String],
    name: &str,
) -> Option<Visibility> {
    module::canonical_item_visibility(tree, path, name)
}

/// The directory in the crate tree that holds this module's source file.
/// Entry files (`main.kara` / `lib.kara`) and top-level modules all live in
/// `src/` — represented as an empty path. A nested module like
/// `db.connection` lives in `db/` — its directory is `["db"]`. Test files
/// (`foo_test.kara`) share the directory of their sibling per design.md.
///
/// Implementation: the walker already hoists entry files to the empty path,
/// so we just drop the last segment of the module path to recover the
/// directory. The "test file shares directory" rule falls out of the walker's
/// `is_test_file` classification: test files share the same `ModulePath` as
/// their subject, so this function returns the same directory for them.
fn module_directory(path: &[String]) -> Vec<String> {
    if path.is_empty() {
        Vec::new()
    } else {
        path[..path.len() - 1].to_vec()
    }
}

/// True iff an item declared in module `def_path` with visibility `vis` is
/// accessible from module `use_path`, per design.md § Three-level
/// visibility. `Default` is project-internal (always OK in v1's
/// single-package mode); `Private` requires same parent directory; `Pub` is
/// always OK.
pub(crate) fn visibility_allows_access(
    tree: &ProgramTree,
    vis: Visibility,
    def_path: &[String],
    use_path: &[String],
) -> bool {
    match vis {
        Visibility::Pub | Visibility::Default => true,
        Visibility::Private => {
            module_directory_in(tree, def_path) == module_directory_in(tree, use_path)
        }
    }
}

/// The directory of the module at `path`, as [`module_directory`] reads it,
/// except that a dependency's entry file is in its own `src/`: a dependency's
/// paths carry the package segment, so its entry is `["lib"]` while
/// `src/algo.kara` is `["lib", "algo"]`, and dropping the last segment would
/// put the entry one directory above its siblings (design.md § Visibility:
/// entry files count as in `src/`; B-2026-12-04-1). The root package's entry
/// is `[]`, whose directory is `[]` either way.
fn module_directory_in(tree: &ProgramTree, path: &[String]) -> Vec<String> {
    if let [only] = path {
        let is_dependency_entry = tree
            .graph
            .lookup(path)
            .is_some_and(|id| tree.module(id).package.as_deref() == Some(only.as_str()));
        if is_dependency_entry {
            return path.to_vec();
        }
    }
    module_directory(path)
}

// ── Resolver ────────────────────────────────────────────────────

pub struct Resolver<'a> {
    pub(crate) program: &'a Program,
    /// Optional multi-module context. When set, `import` declarations are
    /// validated against the project-wide `ProgramTree`; when unset (single-
    /// file mode), imports are silently registered without cross-module
    /// lookup. CR-24 slice 5.
    pub(crate) tree: Option<&'a ProgramTree>,
    /// The id of the module being resolved, used to exclude self from
    /// sibling-lookup diagnostics. Set iff `tree` is set.
    pub(crate) current_module: Option<ModuleId>,
    pub(crate) table: SymbolTable,
    pub(crate) resolutions: FxHashMap<SpanKey, SymbolId>,
    /// See [`ResolveResult::node_refs`].
    pub(crate) node_refs: FxHashMap<NodeId, NodeRef>,
    /// See [`ResolveResult::binding_nodes`].
    pub(crate) binding_nodes: FxHashMap<SymbolId, NodeId>,
    pub(crate) errors: Vec<ResolveError>,
    /// Names of the CURRENT signature's channel-endpoint parameters, so a
    /// `with sends(tx)` clause can resolve `tx` against the `tx: Sender[T]`
    /// parameter beside it (B-2026-08-21-32).
    ///
    /// Set around each effect-list resolution that has a parameter list in
    /// hand and cleared after, exactly like the statement-scoped lint frames:
    /// a resource name is only value-rooted for the signature that declares
    /// it, and leaking the set across signatures would let one function's
    /// `tx` satisfy another's verb clause.
    pub(crate) channel_resource_params: Vec<String>,
    /// Every parameter of the signature whose effect list is being resolved,
    /// set and cleared with `channel_resource_params`: any parameter roots a
    /// resource (`writes(f)`, B-2026-10-31-9), a channel one or not.
    pub(crate) value_resource_params: Vec<String>,
    /// The effect variables in scope: the enclosing impl's and the item's own
    /// `[with E]` (design.md § Effect variables). Read only to say that a
    /// name used as a type is an effect variable.
    pub(crate) effect_vars_in_scope: Vec<String>,
    /// The program's structs and enums that declare no effect variable, by
    /// name, so `Pair[with E]` on one of them is refused. A name declared
    /// both with and without one (in two modules) is left out.
    pub(crate) effectless_types: std::collections::HashSet<String>,
    /// The target type name when inside an impl block.
    pub(crate) current_impl_type: Option<String>,
    /// Stack of label-stack entries for validating `break` / `continue`
    /// targets. Each entry is `(name, kind)` where `name: Option<String>`
    /// is `None` for an unlabeled loop and `Some(label)` for a labeled
    /// loop / labeled block; `kind: LabelKind` distinguishes loops from
    /// labeled blocks. `continue label` referring to a `Block` entry is
    /// rejected with `error[E_CONTINUE_LABEL_BLOCK]`. The stack is
    /// reset to empty at each closure boundary (LB4 — labels are lexical
    /// to the function-body control flow; closure bodies cannot target
    /// outer labels).
    pub(crate) loop_labels: Vec<(Option<String>, LabelKind)>,
    /// Set while a `fn`'s parameters are defined: the parser already checks
    /// their names (`check_ident_class(.., "parameter", ..)`), so the
    /// resolver's binding-class check stays quiet there (B-2026-11-06-18).
    pub(crate) defining_fn_params: bool,
    pub(crate) defining_let_else: bool,
    /// B-2026-07-02-5: while resolving a statement-branch of an explicit
    /// `par { }` block, the binding names introduced by SIBLING branches
    /// (name → the sibling binding's span). Each top-level statement of a
    /// `par { }` is a concurrent branch with its own scope, so sibling
    /// bindings are not in scope — but a bare "undefined name" diagnostic
    /// hides the actual rule. `error_undefined_name` consults this map to
    /// emit the tailored cross-branch diagnostic instead. Empty outside
    /// `par` branch resolution; saved/merged/restored around nested `par`s.
    pub(crate) par_sibling_bindings: FxHashMap<String, Span>,
    /// True iff the program being resolved is the synthetic stdlib package
    /// (baked into the compiler binary by CR-202 slice 3). When false,
    /// `#[compiler_builtin]` on any item is rejected with `E0115`. The flag
    /// has no other effect — name resolution semantics are otherwise
    /// identical between user code and stdlib source.
    pub(crate) is_stdlib_source: bool,
    /// True iff the program being resolved originates from a `_test.kara`
    /// file (or a merged test-companion module). Gates the signature-from-
    /// call-site stub diagnostic (phase-5-diagnostics line 633): an
    /// unresolved-identifier *call* in a test file becomes the augmented
    /// `UndefinedName` carrying a `StubHint`; in production files the
    /// plain diagnostic is emitted. The CLI sets this via
    /// `Resolver::with_test_file(module.is_test_file)`.
    pub(crate) is_test_file: bool,
    /// The file name of a package source file whose `test` blocks are
    /// misplaced (it is not a `_test.kara` file); `None` outside a
    /// package, where no runner collects tests at all (B-2026-11-13-76).
    package_file: Option<String>,
    /// B-2026-10-14-30 — the v2 pipelines (`karac check`, the MIR
    /// backends) admit a user impl of an arithmetic or bitwise operator
    /// trait (design.md § Operator traits); the frozen legacy pipeline
    /// keeps refusing it.
    pub(crate) user_operator_impls: bool,
    /// B-2026-10-22-30 — a v2 pipeline resolving one file that belongs to
    /// no package: the file is the whole program beside the library, so an
    /// import of a module outside `std` names nothing and is refused rather
    /// than trusted.
    pub(crate) lone_file: bool,
    /// `(offset, length)` of the identifier currently in CALL position — the
    /// one place a builtin function name is legal. Keyed on the exact span
    /// rather than a bool because a callee can be an `Index` wrapper carrying
    /// generic args (`with_provider[Clock](…)` parses as
    /// `Call{callee: Index{object: Identifier, index: …}}`): a bool would
    /// exempt the whole callee subtree, so `f[println](…)` would wrongly admit
    /// `println` as the index. Only the root identifier is exempt.
    /// B-2026-08-02-6.
    pub(crate) call_callee_span: Option<(usize, usize)>,
    /// Phase-10 `#[target(...)]` tombstones: item name → rendered target
    /// spec, for every item `target::filter_inactive_items` removed before
    /// this resolve session. Consulted by `error_undefined_name` so a
    /// reference to a filtered item reports "not available on target X"
    /// instead of a bare undefined-name. Single-file mode threads the map
    /// via [`Resolver::with_target_tombstones`]; project mode adopts it
    /// off the `ProgramTree` in [`Resolver::with_tree`].
    pub(crate) target_tombstones: FxHashMap<String, String>,
    /// B-2026-10-30-27: an import of an unknown item whose E0113 offers a
    /// replacement, by the module it is in and the name the replacement
    /// binds, mapped to the name the import binds as written. A use of the
    /// replacement's name is the same mistake, which the import's fix
    /// mends, and the misspelled name is never offered as a correction.
    pub(crate) failed_import_fixes: FxHashMap<(Option<ModuleId>, String), String>,
    /// Names this module cannot bind because two wildcard imports both offer
    /// them, mapped to the offering module paths — adopted from
    /// [`ProgramTree::wildcard_ambiguities`] by [`Resolver::with_tree`]. A
    /// reference to one of these names reports `E0124` instead of "undefined
    /// name", which is design.md's use-site half of the wildcard collision
    /// rule. Empty in single-file mode and for every module without a
    /// collision.
    pub(crate) wildcard_ambiguities: FxHashMap<String, Vec<String>>,
    /// Set by `collect_import` when a `import path.*;` reaches the resolver
    /// still unexpanded — i.e. single-file mode, where there is no program
    /// tree to enumerate the target module's items against. See
    /// [`Resolver::wildcard_hides_unresolved_names`].
    pub(crate) unexpanded_wildcard_import: bool,
    /// See [`ResolveResult::error_fix_diffs`].
    pub(crate) error_fix_diffs: FxHashMap<SpanKey, Vec<TextEdit>>,
    /// Renames proposed by `E_MODULE_BINDING_NAMING` that still need their
    /// use sites counted (B-2026-07-31-33). Collection runs before any body
    /// is resolved, so at diagnostic time the reference spans do not exist
    /// yet; [`Resolver::attach_module_binding_renames`] revisits each entry
    /// after pass 2 and decides then whether a complete edit can be offered.
    pub(crate) pending_binding_renames: Vec<PendingBindingRename>,
    /// Byte offset → symbol, for reference sites where the offset is known
    /// to be the first byte of a bare identifier token (B-2026-07-31-33).
    ///
    /// This exists because `resolutions` cannot be used to *rewrite* a
    /// name. Its keys are whatever span the recording site had in hand, and
    /// for a method call that is the entire call expression: `MyMap.len()`
    /// resolves to `MyMap`'s symbol under a span covering all eleven bytes.
    /// Keying on the identifier's start offset instead — with the length
    /// taken from the name itself — yields a range that is exactly the
    /// identifier in both shapes.
    ///
    /// Populated only while a rename is pending, which is to say almost
    /// never; the map is otherwise pure overhead on the hottest path in the
    /// resolver.
    pub(crate) ident_ref_offsets: FxHashMap<usize, SymbolId>,
    /// True when a `pub` item declared here may be referenced by source
    /// this resolve session cannot see — i.e. the module is part of a
    /// multi-module package. Set for project-mode resolves (each module
    /// gets its own `Resolver`, so an importer's references live in a
    /// different session entirely) and by the CLI when a single file is
    /// checked from inside a package's `src/`.
    ///
    /// Only the `E_MODULE_BINDING_NAMING` rename consults it: renaming a
    /// `pub` binding under these conditions fixes this file and breaks the
    /// importer, so the fix is withheld and the diagnostic stays advisory
    /// (B-2026-07-31-33). Left false for a standalone file, where the
    /// module's whole world is the source in hand.
    pub(crate) pub_refs_may_be_external: bool,
    /// See [`Resolver::with_module_let_refused`].
    pub(crate) module_let_refused: bool,
    /// See [`ResolveResult::module_let_renames`].
    pub(crate) module_let_renames: FxHashMap<usize, ModuleLetRename>,
}

/// A proposed module-binding rename, parked between collection (pass 1,
/// where the naming diagnostic is raised) and the post-resolution sweep
/// (after pass 2, where the binding's use sites are known).
pub(crate) struct PendingBindingRename {
    /// Index into `Resolver::errors` of the diagnostic this rename belongs
    /// to. The sweep writes the edit back onto that error in place, so the
    /// diagnostic keeps its collection-time position in the error list.
    ///
    /// `None` when module-level `let` is refused: no naming diagnostic is
    /// raised, and the rename goes to [`ResolveResult::module_let_renames`]
    /// for `E_MODULE_LET`'s fix (B-2026-11-17-125).
    pub(crate) error_index: Option<usize>,
    /// The binding's symbol. Use sites are the `resolutions` entries
    /// pointing at it — a shadowing local resolves to a *different* symbol
    /// and is correctly left alone.
    pub(crate) symbol: SymbolId,
    /// The Const-class name to rename to. Already validated by
    /// `suggest_name_for_class`, so it is guaranteed to differ from the
    /// current name and to classify as Const.
    pub(crate) new_name: String,
    /// Span of the declaration's name identifier.
    pub(crate) name_span: Span,
    /// The diagnostic's primary span — the key `error_fix_diffs` is
    /// keyed by, matching how consumers look the envelope up.
    pub(crate) diag_span: Span,
    /// Byte length of the current name, used to confirm a recorded
    /// reference span covers the bare identifier and nothing else.
    pub(crate) name_len: usize,
    /// A local binding's rename (E0127, B-2026-11-21-74), withheld when
    /// any symbol already has the new name: the new name could then capture
    /// a use site, or a use of the other symbol.
    pub(crate) local: bool,
}

impl<'a> Resolver<'a> {
    pub fn new(program: &'a Program) -> Self {
        Resolver {
            program,
            tree: None,
            current_module: None,
            table: SymbolTable::new(),
            resolutions: FxHashMap::default(),
            node_refs: FxHashMap::default(),
            binding_nodes: FxHashMap::default(),
            errors: Vec::new(),
            channel_resource_params: Vec::new(),
            value_resource_params: Vec::new(),
            effect_vars_in_scope: Vec::new(),
            effectless_types: std::collections::HashSet::new(),
            current_impl_type: None,
            loop_labels: Vec::new(),
            defining_fn_params: false,
            defining_let_else: false,
            par_sibling_bindings: FxHashMap::default(),
            is_stdlib_source: false,
            is_test_file: false,
            package_file: None,
            user_operator_impls: false,
            lone_file: false,
            call_callee_span: None,
            target_tombstones: FxHashMap::default(),
            failed_import_fixes: FxHashMap::default(),
            wildcard_ambiguities: FxHashMap::default(),
            unexpanded_wildcard_import: false,
            error_fix_diffs: FxHashMap::default(),
            pending_binding_renames: Vec::new(),
            ident_ref_offsets: FxHashMap::default(),
            pub_refs_may_be_external: false,
            module_let_refused: false,
            module_let_renames: FxHashMap::default(),
        }
    }

    /// Attach a project-wide `ProgramTree` so `import` declarations can be
    /// validated across modules. Use [`Resolver::new`] followed by
    /// `.with_tree(tree, module_id)` when resolving a specific module in the
    /// project. Also adopts the tree's `#[target(...)]` tombstones so
    /// references to target-filtered items get the targeted diagnostic.
    pub fn with_tree(mut self, tree: &'a ProgramTree, module_id: ModuleId) -> Self {
        self.tree = Some(tree);
        self.current_module = Some(module_id);
        if let Some(m) = tree.modules.get(module_id) {
            if !m.is_synthetic && m.package.is_none() {
                self.package_file = m
                    .file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_string);
            }
        }
        // Sibling modules resolve in their own sessions, so this one sees
        // none of their references to our `pub` items.
        self.pub_refs_may_be_external = true;
        if self.target_tombstones.is_empty() {
            self.target_tombstones = tree
                .target_tombstones
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
        }
        if let Some(amb) = tree.wildcard_ambiguities.get(&module_id) {
            self.wildcard_ambiguities = amb.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        }
        self
    }

    /// Declare that this module's `pub` items may be referenced from source
    /// outside the program being resolved — the single-file counterpart to
    /// what [`Resolver::with_tree`] implies. The CLI sets it when checking
    /// one file that lives inside a package's `src/`, so a rename fix-it is
    /// not offered for a name other modules can be reading
    /// (B-2026-07-31-33). See [`Resolver::pub_refs_may_be_external`].
    pub fn with_external_pub_refs(mut self, external: bool) -> Self {
        self.pub_refs_may_be_external = external;
        self
    }

    /// The program is checked under the core rules, which refuse every
    /// module-level `let` with `E_MODULE_LET` (design.md § Constants). Its
    /// name is then not reported as `E_MODULE_BINDING_NAMING`: the rename to
    /// a Const-class name is part of the `const` fix, and goes to
    /// [`ResolveResult::module_let_renames`] (B-2026-11-17-125).
    pub fn with_module_let_refused(mut self, refused: bool) -> Self {
        self.module_let_refused = refused;
        self
    }

    /// Phase-10: provide name → rendered-target-spec tombstones for items
    /// removed by `target::filter_inactive_items` (single-file pipeline).
    pub fn with_target_tombstones(mut self, tombstones: HashMap<String, String>) -> Self {
        self.target_tombstones = tombstones.into_iter().collect();
        self
    }

    /// Mark the program as stdlib source (the synthetic package baked into
    /// the compiler binary by CR-202 slice 3). When set, `#[compiler_builtin]`
    /// is permitted; when unset (the default), it is rejected with `E0115`.
    pub fn with_stdlib_source(mut self, is_stdlib: bool) -> Self {
        self.is_stdlib_source = is_stdlib;
        self
    }

    /// Mark the module being resolved as a `_test.kara` file (or merged
    /// test companion). Enables the signature-from-call-site stub
    /// diagnostic (phase-5-diagnostics line 633) on unresolved-identifier
    /// calls. Defaults to `false` — production files keep the plain
    /// diagnostic.
    pub fn with_test_file(mut self, is_test: bool) -> Self {
        self.is_test_file = is_test;
        self
    }

    /// Marks the program as the package source file `name` (`main.kara`),
    /// checked on its own; [`Self::with_tree`] does this for a module.
    pub fn with_package_file(mut self, name: &str) -> Self {
        self.package_file = Some(name.to_string());
        self
    }

    /// `E_TEST_OUTSIDE_TEST_FILE` at each `test` block of a package file
    /// that is not a `_test.kara` file (design.md §14 Testing:
    /// `karac test` collects the blocks in `_test.kara` files, so this one
    /// would never run). A module's merged test companion sits past
    /// `Module::test_span_base`, and its blocks are in place.
    fn report_misplaced_tests(&mut self) {
        let Some(file) = self.package_file.clone() else {
            return;
        };
        if self.is_test_file || file.ends_with("_test.kara") {
            return;
        }
        let companion = self
            .tree
            .zip(self.current_module)
            .and_then(|(t, id)| t.modules.get(id))
            .filter(|m| m.test_file.is_some())
            .map(|m| m.span_base + m.test_span_base);
        let stem = file.strip_suffix(".kara").unwrap_or(&file);
        let target = format!("{stem}_test.kara");
        let program = self.program;
        for item in &program.items {
            let Item::TestCase(tc) = item else { continue };
            if companion.is_some_and(|at| tc.span.offset >= at) {
                continue;
            }
            self.errors.push(ResolveError {
                message: format!(
                    "test \"{}\" is in `{file}`, and \
                     `karac test` runs only the `test` blocks in `_test.kara` files, so it \
                     would never run (design.md §14 Testing)",
                    tc.name
                ),
                span: tc.span,
                kind: ResolveErrorKind::TestOutsideTestFile,
                suggestion: Some(format!(
                    "move it to `{target}` beside `{file}`, which is in the same module and \
                     sees its private items"
                )),
                replacement: None,
                stub_hint: None,
            });
        }
    }

    /// `#[test(...)]` belongs on a `test` block (design.md §14 Testing),
    /// and each `R` of its `requires: [..]` must be program-rooted
    /// (core-semantics §14.13, "an error otherwise, naming R"). Both are
    /// reported at the user's attribute: before this, a provider-rooted `R`
    /// surfaced as `E0419` inside the generated test harness, an undeclared
    /// one skipped the case as `unsatisfied_requires`, and the attribute on a
    /// plain `fn` passed silently (B-2026-11-16-284, B-2026-11-17-15). A
    /// package's test blocks reach here lowered to `__test_*` functions that
    /// keep their attributes.
    fn check_test_attributes(&mut self) {
        let program = self.program;
        for item in &program.items {
            let (attrs, is_test) = match item {
                Item::TestCase(tc) => (&tc.attributes, true),
                Item::Function(f) => (&f.attributes, f.name.starts_with("__test_")),
                _ => continue,
            };
            // `#[with_provider(R, e)]` substitutes a provider for one test
            // block, so on a plain `fn` it is refused as `#[test]` is
            // (B-2026-11-25-61).
            if !is_test {
                for attr in attrs.iter().filter(|a| a.is_bare("with_provider")) {
                    self.errors.push(ResolveError {
                        message: "`#[with_provider]` is not valid on a `fn`: it substitutes a \
                                  provider for one `test \"name\" { .. }` block (design.md §14 \
                                  Testing)"
                            .to_string(),
                        span: attr.span,
                        kind: ResolveErrorKind::TestAttributeInvalidTarget,
                        suggestion: Some(
                            "put the attribute on a `test \"name\" { .. }` block, or use \
                             `with_provider[R](value, || body)` in the function"
                                .to_string(),
                        ),
                        replacement: None,
                        stub_hint: None,
                    });
                }
            }
            for attr in attrs.iter().filter(|a| a.is_bare("test")) {
                if !is_test {
                    self.errors.push(ResolveError {
                        message: "`#[test]` is not valid on a `fn`: it marks and configures a \
                                  `test \"name\" { .. }` block, the only form `karac test` runs \
                                  (design.md §14 Testing)"
                            .to_string(),
                        span: attr.span,
                        kind: ResolveErrorKind::TestAttributeInvalidTarget,
                        suggestion: Some(
                            "write the test as a `test \"name\" { .. }` block in a `_test.kara` \
                             file, with the attribute on it"
                                .to_string(),
                        ),
                        replacement: None,
                        stub_hint: None,
                    });
                    continue;
                }
                for arg in &attr.args {
                    if arg.name.as_deref() != Some("requires") {
                        continue;
                    }
                    let Some(ExprKind::ArrayLiteral(elems)) = arg.value.as_ref().map(|v| &v.kind)
                    else {
                        continue;
                    };
                    for elem in elems {
                        let Some(path) = attribute_dotted_path(elem) else {
                            continue;
                        };
                        self.check_test_requirement(&path, elem.span);
                    }
                }
            }
        }
    }

    /// One `R` of `#[test(requires: [..])]`: `db.UserDB` names the resource
    /// `UserDB` of the module `db`; a bare `UserDB` is looked up in this
    /// module, then in the package's other modules, then in the library.
    fn check_test_requirement(&mut self, path: &[String], span: Span) {
        let (name, prefix) = path.split_last().expect("a path has a segment");
        let shown = path.join(".");
        let find = |items: &[Item]| {
            items.iter().find_map(|i| match i {
                Item::EffectResource(r) if r.name == *name => Some(r.default.is_some()),
                _ => None,
            })
        };
        let mut rooted = None;
        if prefix.is_empty() {
            rooted = find(&self.program.items);
            if rooted.is_none() {
                if let Some(tree) = self.tree {
                    rooted = tree
                        .modules
                        .iter()
                        .filter(|m| !m.is_synthetic)
                        .find_map(|m| find(&m.items));
                }
            }
            if rooted.is_none() && crate::typechecker::library_provider_trait(name).is_some() {
                rooted = Some(true);
            }
        } else if let Some(tree) = self.tree {
            rooted = tree
                .modules
                .iter()
                .filter(|m| !m.is_synthetic && m.path.as_slice() == prefix)
                .find_map(|m| find(&m.items));
        }
        let (message, suggestion) = match rooted {
            Some(true) => return,
            Some(false) => (
                format!(
                    "`#[test(requires: [{shown}])]` names `{shown}`, \
                     which is provider-rooted: it has no default provider, so a test that ran \
                     would have nothing to use for it (core-semantics §14.13 requires a \
                     program-rooted resource)"
                ),
                format!(
                    "bind a fake with `#[with_provider({shown}, ..)]` instead, or give \
                     `{name}` a default provider (`effect resource {name}: .. = ..;`) if the \
                     test should use the real one"
                ),
            ),
            None => (
                format!(
                    "`#[test(requires: [{shown}])]` names `{shown}`, \
                     which is not a resource: no `effect resource {name}` is declared{}",
                    if prefix.is_empty() {
                        String::new()
                    } else {
                        format!(" in the module `{}`", prefix.join("."))
                    }
                ),
                "name a program-rooted resource: one declared with a default provider, \
                 or one of the library's (`Env`, `Clock`, `RandomSource`, `FileSystem`, \
                 `Network`, `Stdout`, `Stderr`, `Stdin`)"
                    .to_string(),
            ),
        };
        self.errors.push(ResolveError {
            message,
            span,
            kind: ResolveErrorKind::TestRequiresInvalid,
            suggestion: Some(suggestion),
            replacement: None,
            stub_hint: None,
        });
    }

    /// See [`Self::user_operator_impls`].
    pub fn with_user_operator_impls(mut self, on: bool) -> Self {
        self.user_operator_impls = on;
        self
    }

    /// See [`Self::lone_file`].
    pub fn with_lone_file(mut self, on: bool) -> Self {
        self.lone_file = on;
        self
    }

    pub fn resolve(mut self) -> ResolveResult {
        // Pass 1: collect all top-level declarations
        self.collect_top_level_items();
        // Pass 1.6: attribute-name validation. Unknown bare-name
        // attributes (`#[no_such_thing]`) emit `E_UNKNOWN_ATTRIBUTE`;
        // multi-segment paths (`#[diagnostic::*]`, tool namespaces)
        // are silently accepted at this layer — see
        // `attribute_validator` for the per-namespace policy. Slice 2
        // of the `#[diagnostic::*]` entry.
        self.errors
            .extend(crate::attribute_validator::validate_program_attributes(
                self.program,
            ));
        // Pass 1.7: `#[default]` placement + arg-shape. `#[default]` is
        // legal only on a unit enum variant under `#[derive(Default)]`;
        // this emits the position / without-derive / malformed-args
        // diagnostics before the per-derive validators run.
        self.errors
            .extend(crate::attribute_validator::validate_default_attribute(
                self.program,
            ));
        // Pass 1.8: `#[panic_handler]` placement, signature and count.
        self.errors
            .extend(crate::attribute_validator::validate_panic_handler(
                self.program,
            ));
        // Pass 1.9: `test` blocks outside a `_test.kara` file.
        self.report_misplaced_tests();
        // Pass 1.10: `#[test(...)]` on a non-test item, and every `R` of a
        // `#[test(requires: [R, ..])]` naming a program-rooted resource.
        self.check_test_attributes();
        // Pass 2: resolve all bodies
        self.resolve_items();
        // Pass 3: now that every reference has resolved, decide which of
        // the module-binding renames proposed in pass 1 can be offered as
        // a *complete* edit (B-2026-07-31-33).
        self.attach_module_binding_renames();
        // Pass 4: a primitive type name is never a binding's name (design.md
        // § Primitive type names, B-2026-10-24-22).
        self.reject_primitive_bindings();
        // A refusal of a name deferred.md schedules says where it is.
        for e in &mut self.errors {
            if crate::deferred_surface::annotate(&mut e.message) {
                e.suggestion = None;
                e.replacement = None;
            }
        }

        ResolveResult {
            resolutions: self.resolutions,
            node_refs: self.node_refs,
            binding_nodes: self.binding_nodes,
            symbol_table: self.table,
            errors: self.errors,
            def_paths: crate::def_path::collect_item_def_paths(self.program),
            queries: Vec::new(),
            error_fix_diffs: self.error_fix_diffs,
            module_let_renames: self.module_let_renames,
        }
    }

    /// `let i64 = 3;`, a parameter `u8: i64`, `for char in ..`, a match or
    /// closure binding: a primitive type name is reserved and cannot be bound
    /// (design.md § Primitive type names). The bindings are still defined, so
    /// the error is the binding's alone; a later `u8.len()`, which names the
    /// type, would otherwise be the only report, far from its cause.
    fn reject_primitive_bindings(&mut self) {
        let mut seen = std::collections::HashSet::new();
        for sym in self.table.all_symbols() {
            if matches!(sym.kind, SymbolKind::Variable { .. })
                && sym.span.line != 0
                && crate::parser::is_primitive_type_name(&sym.name)
                && seen.insert((sym.span.line, sym.span.column))
            {
                self.errors.push(ResolveError {
                    message: format!(
                        "`{}` is a primitive type name and cannot be bound as a value \
                         (design.md § Primitive type names); as a path's first \
                         segment it always names the type",
                        sym.name
                    ),
                    span: sym.span,
                    kind: ResolveErrorKind::ReservedIdentifier,
                    suggestion: Some(format!(
                        "rename the binding, for example `{}_value`",
                        sym.name
                    )),
                    replacement: None,
                    stub_hint: None,
                });
            }
        }
    }

    /// Turn each pending `E_MODULE_BINDING_NAMING` rename into a
    /// machine-applicable edit — but only when every use site can be
    /// rewritten too (B-2026-07-31-33).
    ///
    /// Renaming a binding's declaration alone is not a partial fix, it is a
    /// *regression*: `let mut MyMap` with two reads becomes a program with
    /// two `undefined name 'MyMap'` errors, so `karac fix` converges on
    /// source that no longer resolves. The three outcomes here, in the
    /// order they are decided:
    ///
    /// 1. **No use sites** — the declaration edit stands alone in
    ///    `replacement`, exactly as before this fix.
    /// 2. **Use sites, all rewritable** — the declaration and every
    ///    reference go into an `error_fix_diffs` envelope and `replacement`
    ///    is left empty, so a consumer that understands only the single-edit
    ///    slot applies nothing instead of half a rename.
    /// 3. **A use site that cannot be rewritten** — the whole edit is
    ///    withheld. The diagnostic still reports; only the automated fix
    ///    steps aside.
    ///
    /// Case 3 is decided by cross-checking two independent records of where
    /// the symbol was referenced: `resolutions`, which is authoritative
    /// about *how many* references exist, and `ident_ref_offsets`, which is
    /// authoritative about *where each identifier starts*. Every reference
    /// the resolver saw must appear in both, or the rename is withheld. The
    /// point is to fail closed on any reference shape this code does not
    /// model — a pattern position, a qualified path, some future syntax —
    /// rather than emit a rename that silently skips it.
    fn attach_module_binding_renames(&mut self) {
        let pending = std::mem::take(&mut self.pending_binding_renames);
        for p in pending {
            // The library appended to the program has its own locals and
            // parameters, which no use site here can reach; a library item
            // or builtin of that name could be shadowed, so it counts.
            let library_start = self.program.library_start;
            if p.local
                && (self.library_declares(&p.new_name)
                    || self.table.symbols.iter().any(|s| {
                        s.name == p.new_name && library_start.is_none_or(|st| s.span.offset < st)
                    }))
            {
                continue;
            }
            // The declaration's name is edited unconditionally, so drop it
            // from both sides — emitting it twice would leave `cmd_fix`'s
            // overlap dedup to silently discard one copy.
            let resolved: HashSet<usize> = self
                .resolutions
                .iter()
                .filter(|(k, &id)| id == p.symbol && k.0 != p.name_span.offset)
                .map(|(k, _)| k.0)
                .collect();
            let idents: HashSet<usize> = self
                .ident_ref_offsets
                .iter()
                .filter(|(&off, &id)| id == p.symbol && off != p.name_span.offset)
                .map(|(&off, _)| off)
                .collect();
            if resolved != idents {
                // Case 3 — a reference this code cannot place precisely.
                // Withhold rather than ship a rename that breaks the file.
                continue;
            }
            let decl = TextEdit {
                offset: p.name_span.offset,
                length: p.name_span.length,
                replacement: p.new_name.clone(),
            };
            let Some(error_index) = p.error_index else {
                // Module `let` is refused: `E_MODULE_LET` writes the
                // declaration, and takes the use sites from here.
                let mut offsets: Vec<usize> = idents.into_iter().collect();
                offsets.sort_unstable();
                let uses = offsets
                    .into_iter()
                    .map(|offset| TextEdit {
                        offset,
                        length: p.name_len,
                        replacement: p.new_name.clone(),
                    })
                    .collect();
                self.module_let_renames.insert(
                    p.name_span.offset,
                    ModuleLetRename {
                        new_name: p.new_name,
                        uses,
                    },
                );
                continue;
            };
            if idents.is_empty() {
                // Case 1 — the single-edit slot is complete on its own.
                self.errors[error_index].replacement = Some(Box::new(decl));
                continue;
            }
            // Case 2 — publish the whole rename, declaration first, then
            // use sites in source order so a rendered diff reads top-down.
            let mut offsets: Vec<usize> = idents.into_iter().collect();
            offsets.sort_unstable();
            let mut edits = Vec::with_capacity(offsets.len() + 1);
            edits.push(decl);
            edits.extend(offsets.into_iter().map(|offset| TextEdit {
                offset,
                length: p.name_len,
                replacement: p.new_name.clone(),
            }));
            self.error_fix_diffs
                .insert(SpanKey::from_span(&p.diag_span), edits);
        }
    }

    /// Whether the appended Kāra library declares a top-level `name`.
    pub(crate) fn library_declares(&self, name: &str) -> bool {
        use crate::ast::Item;
        let Some(start) = self.program.library_start else {
            return false;
        };
        self.program.items.iter().any(|item| match item {
            Item::Function(f) => f.span.offset >= start && f.name == name,
            Item::StructDef(s) => s.span.offset >= start && s.name == name,
            Item::EnumDef(e) => e.span.offset >= start && e.name == name,
            Item::TraitDef(t) => t.span.offset >= start && t.name == name,
            _ => false,
        })
    }

    /// The builtin a library body's `name` means when the program declares a
    /// function of that name: `Option.expect`'s `panic(msg)` panics whatever
    /// `fn panic` the program has (B-2026-10-27-29). The library is appended
    /// to the program's text, so the program's items are in its scope.
    /// A name the library declares itself (`sleep_ms`) is left to it.
    pub(crate) fn library_builtin(&self, sym: &Symbol, at: Span) -> Option<SymbolId> {
        let library = self.program.library_start?;
        if at.offset < library
            || sym.span.offset >= library
            || sym.span.line == 0
            || !matches!(sym.kind, SymbolKind::Function { .. })
            || self.library_declares(&sym.name)
        {
            return None;
        }
        self.table
            .prelude_fn_ids
            .iter()
            .copied()
            .find(|&id| self.table.get_symbol(id).name == sym.name)
    }

    /// B-2026-08-02-6 — a builtin function referenced outside call position.
    ///
    /// The message names the correct call form rather than saying only what is
    /// wrong, because the mistake has a specific likely cause: Kāra has real
    /// block-form constructs (`par { }`, `seq { }`, `unsafe { }`), so someone
    /// who has just written `par { }` and wants one background task writes
    /// `spawn { }` by analogy. `spawn` gets its closure form spelled out; the
    /// rest get the generic call form.
    /// The prelude enum whose variant `id` names, when an expression must
    /// write it qualified: the prelude's own symbol, or the library enum's
    /// variant registered bare in its place (B-2026-10-21-32).
    pub(crate) fn bare_prelude_variant(&self, id: SymbolId) -> Option<&'static str> {
        if let Some(enum_name) = self.table.pattern_variant_ids.get(&id) {
            return Some(enum_name);
        }
        let sym = self.table.get_symbol(id);
        let SymbolKind::EnumVariant { parent_enum, .. } = &sym.kind else {
            return None;
        };
        let library = self.program.library_start.unwrap_or(usize::MAX);
        let parent = self.table.get_symbol(*parent_enum);
        if parent.span.offset < library && parent.span.line != 0 {
            return None;
        }
        crate::prelude::PATTERN_VARIANTS
            .iter()
            .find(|(v, e)| *v == sym.name && *e == parent.name)
            .map(|(_, e)| *e)
    }

    /// B-2026-10-21-32: `Less`, `Release`, `Nfc` and the other variants of
    /// prelude enums other than `Option` and `Result` are written qualified in
    /// an expression (design.md § Prelude); the fix writes the qualified form.
    pub(crate) fn error_bare_prelude_variant(&mut self, name: &str, enum_name: &str, span: Span) {
        let qualified = format!("{enum_name}.{name}");
        self.errors.push(ResolveError {
            message: format!(
                "`{name}` is a variant of `{enum_name}`: write `{qualified}` (only `Some`, \
                 `None`, `Ok` and `Err` are written bare in an expression)"
            ),
            span,
            kind: ResolveErrorKind::UndefinedName,
            suggestion: Some(format!("write `{qualified}`")),
            replacement: Some(Box::new(TextEdit {
                offset: span.offset,
                length: name.len(),
                replacement: qualified,
            })),
            stub_hint: None,
        });
    }

    fn error_builtin_not_a_value(&mut self, name: &str, span: Span) {
        let how = if name == "spawn" {
            " — `spawn` takes a closure: `spawn(|| …)`".to_string()
        } else {
            format!(" — call it: `{name}(…)`")
        };
        self.errors.push(ResolveError {
            message: format!(
                "`{name}` is a built-in function and cannot be used as a value{how}. \
                 Built-in functions may only appear in call position; user-defined \
                 functions can be used as values."
            ),
            span,
            kind: ResolveErrorKind::UndefinedName,
            suggestion: None,
            replacement: None,
            stub_hint: None,
        });
    }

    /// Call-position sibling of [`Self::error_undefined_name`], carrying the
    /// argument count so a `did you mean` rename can be gated on FIT before it
    /// becomes a machine-applicable edit. B-2026-08-18-47 — see
    /// [`Self::call_arity_allows_rename`] for why the edit-distance threshold
    /// itself is deliberately left alone.
    pub(crate) fn error_undefined_name_in_call(
        &mut self,
        name: &str,
        span: Span,
        args: &[CallArg],
    ) {
        let argc = args.len();
        if self.python_go_builtin(name, span, args) {
            return;
        }
        // B-2026-10-12-18: `abs(a)` written as another language spells it.
        // `abs` is a method of the argument, so say so instead of offering
        // whatever name happens to be close (`a`, the argument itself).
        if let Some(first) = args.first() {
            if METHOD_SPELLED_AS_FUNCTION.contains(&name)
                && !self.report_ambiguous_wildcard(name, span)
                && !self.wildcard_hides_unresolved_names()
            {
                let recv = match &first.value.kind {
                    ExprKind::Identifier(n) => n.clone(),
                    _ => "x".to_string(),
                };
                let rest = if argc > 1 { "..." } else { "" };
                self.errors.push(ResolveError {
                    message: format!(
                        "undefined name '{name}': `{name}` is a method, called on its \
                         first argument, as `{recv}.{name}({rest})`"
                    ),
                    span,
                    kind: ResolveErrorKind::UndefinedName,
                    suggestion: None,
                    replacement: None,
                    stub_hint: None,
                });
                // B-2026-12-31-2: the pure numeric spellings are a
                // one-to-one rewrite (`abs(x)` -> `x.abs()`,
                // `pow(x, n)` -> `x.pow(n)`), so the diagnostic carries
                // the machine edit, as `len(v)` already does. Mutating
                // or receiver-ambiguous names (`sort`, `reverse`,
                // `contains`, ...) stay help-only: rewriting those
                // could silently change what the call was for.
                let numeric_arity = match name {
                    "abs" | "signum" | "sqrt" | "cbrt" | "floor" | "ceil" | "round" | "trunc"
                    | "exp" | "ln" | "log2" | "log10" | "sin" | "cos" | "tan" => Some(1),
                    "pow" | "powi" | "powf" => Some(2),
                    _ => None,
                };
                // Name+arity is not proof the receiver is numeric: the
                // resolver has no types, so the machine edit is offered
                // only when the receiver (and, for the binary spellings,
                // the exponent) is a numeric literal the method exists
                // on, suffix included. `abs(x)` / `abs("s")` /
                // `abs(7u64)` (no unsigned `abs`) / `pow(3, "bad")` stay
                // help-only rather than rewriting to a still-invalid
                // call. Comment-bearing spans are refused where the
                // source is in hand (`complete_resolved_at`), since the
                // edits below replace the text between the arguments.
                #[derive(Clone, Copy, PartialEq)]
                enum Lit {
                    // Signed integer (unsuffixed, or an `i*`/`isize`
                    // suffix); the value is signed, so a negated literal
                    // carries its sign.
                    Signed(i128, Option<crate::token::IntSuffix>),
                    // Unsigned integer with an explicit `u*`/`usize`
                    // suffix (an unsuffixed literal is signed above).
                    Unsigned(i128, crate::token::IntSuffix),
                    // `f32`/`f64`/unsuffixed float; `f16`/`bf16` are
                    // not proven to carry this surface, so they are
                    // not literals here. The value rides along so an
                    // unsuffixed exponent can be range-checked at the
                    // receiver's width (`pow(2.0f32, 1e100)`).
                    Float(f64, Option<crate::token::FloatSuffix>),
                }
                fn literal(
                    e: &Expr,
                    unsuffixed_u128: &rustc_hash::FxHashSet<SpanKey>,
                ) -> Option<Lit> {
                    use crate::token::{FloatSuffix, IntSuffix};
                    // The literal must also be a value of its type:
                    // `abs(128i8)` rewrote to `(128i8).abs()`, which
                    // still fails E0200 out of range, so an out-of-range
                    // literal is not proof either. An unsuffixed integer
                    // takes the `i64` default in this position; `isize`
                    // is 64-bit. Unsigned payloads past `i64::MAX` ride
                    // as the wrapped bit pattern (see
                    // `literal_as_i128` in the typechecker), so decode
                    // before comparing; `u128`'s whole range is valid
                    // by construction (the lexer parsed the magnitude).
                    fn in_range(n: i128, suffix: Option<IntSuffix>) -> bool {
                        let (min, max) = match suffix {
                            None | Some(IntSuffix::I64 | IntSuffix::Isize) => {
                                (i64::MIN as i128, i64::MAX as i128)
                            }
                            Some(IntSuffix::I8) => (i8::MIN as i128, i8::MAX as i128),
                            Some(IntSuffix::I16) => (i16::MIN as i128, i16::MAX as i128),
                            Some(IntSuffix::I32) => (i32::MIN as i128, i32::MAX as i128),
                            Some(IntSuffix::I128) => (i128::MIN, i128::MAX),
                            Some(IntSuffix::U8) => (0, u8::MAX as i128),
                            Some(IntSuffix::U16) => (0, u16::MAX as i128),
                            Some(IntSuffix::U32) => (0, u32::MAX as i128),
                            Some(IntSuffix::U64 | IntSuffix::Usize) => {
                                return (0..=u64::MAX as i128)
                                    .contains(&(((n as i64) as u64) as i128));
                            }
                            Some(IntSuffix::U128) => return true,
                        };
                        (min..=max).contains(&n)
                    }
                    // Range is judged on the signed value, not the
                    // magnitude: `-128i8` is a value of `i8` even
                    // though `128i8` is not, so the negation is folded
                    // before `in_range` sees it.
                    fn raw(
                        e: &Expr,
                        unsuffixed_u128: &rustc_hash::FxHashSet<SpanKey>,
                    ) -> Option<Lit> {
                        match &e.kind {
                            // Past `i128::MAX` an unsuffixed magnitude
                            // carries an artificial `u128` suffix (the
                            // parser marks it in
                            // `Program::unsuffixed_u128_literals`); its
                            // type still comes from context, so in this
                            // position it is not a proven `u128` and
                            // `(huge).pow(0)` would still fail E0200.
                            // An explicitly suffixed `...u128` is.
                            ExprKind::Integer(_, Some(IntSuffix::U128))
                                if unsuffixed_u128.contains(&SpanKey::from_span(&e.span)) =>
                            {
                                None
                            }
                            ExprKind::Integer(n, suffix) => match suffix {
                                None
                                | Some(
                                    IntSuffix::I8
                                    | IntSuffix::I16
                                    | IntSuffix::I32
                                    | IntSuffix::I64
                                    | IntSuffix::I128
                                    | IntSuffix::Isize,
                                ) => Some(Lit::Signed(*n, *suffix)),
                                Some(s) => Some(Lit::Unsigned(*n, *s)),
                            },
                            ExprKind::Float(v, suffix) => match suffix {
                                None | Some(FloatSuffix::F32 | FloatSuffix::F64)
                                    if !crate::lexer::float_literal_overflows(*v, *suffix) =>
                                {
                                    Some(Lit::Float(*v, *suffix))
                                }
                                _ => None,
                            },
                            ExprKind::Unary {
                                op: UnaryOp::Neg,
                                operand,
                            } => match raw(operand, unsuffixed_u128)? {
                                // A negated unsigned literal is not a
                                // value of its suffix type.
                                Lit::Unsigned(..) => None,
                                Lit::Signed(n, s) => n.checked_neg().map(|n| Lit::Signed(n, s)),
                                Lit::Float(v, s) => Some(Lit::Float(-v, s)),
                            },
                            _ => None,
                        }
                    }
                    match raw(e, unsuffixed_u128)? {
                        Lit::Signed(n, s) => in_range(n, s).then_some(Lit::Signed(n, s)),
                        Lit::Unsigned(n, s) => in_range(n, Some(s)).then_some(Lit::Unsigned(n, s)),
                        f @ Lit::Float(..) => Some(f),
                    }
                }
                let recv = literal(&first.value, &self.program.unsuffixed_u128_literals);
                let exponent = args
                    .get(1)
                    .and_then(|a| literal(&a.value, &self.program.unsuffixed_u128_literals));
                // Integer `pow` takes a `u32` exponent, float `pow` a
                // same-width float, `powi` an `i32`.
                let exponent_proven = match (name, recv, exponent) {
                    ("pow", Some(Lit::Signed(..) | Lit::Unsigned(..)), Some(e)) => match e {
                        Lit::Signed(n, None) => u32::try_from(n).is_ok(),
                        Lit::Unsigned(n, crate::token::IntSuffix::U32) => u32::try_from(n).is_ok(),
                        _ => false,
                    },
                    ("pow" | "powf", Some(Lit::Float(_, r)), Some(Lit::Float(v, e))) => {
                        // An unsuffixed exponent takes the receiver's
                        // width, so it must fit there, not just in
                        // `f64`: `pow(2.0f32, 1e100)` rewrote to a
                        // call the contextual `f32` then rejected.
                        // A suffixed exponent must name that width
                        // (an unsuffixed receiver is `f64`).
                        let width = r.unwrap_or(crate::token::FloatSuffix::F64);
                        match e {
                            None => !crate::lexer::float_literal_overflows(v, Some(width)),
                            Some(s) => s == width,
                        }
                    }
                    ("powi", Some(Lit::Float(..)), Some(e)) => match e {
                        Lit::Signed(n, None | Some(crate::token::IntSuffix::I32)) => {
                            i32::try_from(n).is_ok()
                        }
                        _ => false,
                    },
                    _ => argc == 1,
                };
                let receiver_proven = matches!(
                    (name, recv),
                    ("abs" | "signum", Some(Lit::Signed(..) | Lit::Float(..)))
                        | (
                            "pow",
                            Some(Lit::Signed(..) | Lit::Unsigned(..) | Lit::Float(..))
                        )
                        | (
                            "sqrt"
                                | "cbrt"
                                | "floor"
                                | "ceil"
                                | "round"
                                | "trunc"
                                | "exp"
                                | "ln"
                                | "log2"
                                | "log10"
                                | "sin"
                                | "cos"
                                | "tan"
                                | "powi"
                                | "powf",
                            Some(Lit::Float(..)),
                        )
                );
                if numeric_arity == Some(argc)
                    && receiver_proven
                    && exponent_proven
                    && args.iter().all(|a| a.label.is_none() && !a.mut_marker)
                {
                    let first = &first.value;
                    let first_end = first.span.offset + first.span.length;
                    let simple = matches!(
                        first.kind,
                        ExprKind::Identifier(_) | ExprKind::FieldAccess { .. }
                    );
                    let mut edits = vec![TextEdit {
                        offset: span.offset,
                        length: first.span.offset - span.offset,
                        replacement: if simple {
                            String::new()
                        } else {
                            "(".to_string()
                        },
                    }];
                    // Kāra's float power method is `pow`, not Rust's
                    // `powf`, so that spelling renames as it moves.
                    let method = if name == "powf" { "pow" } else { name };
                    let chain = if simple {
                        format!(".{method}(")
                    } else {
                        format!(").{method}(")
                    };
                    if argc > 1 {
                        edits.push(TextEdit {
                            offset: first_end,
                            length: args[1].value.span.offset - first_end,
                            replacement: chain,
                        });
                    } else {
                        edits.push(TextEdit {
                            offset: first_end,
                            length: 0,
                            replacement: chain,
                        });
                    }
                    self.error_fix_diffs
                        .insert(SpanKey::from_span(&span), edits);
                }
                return;
            }
        }
        let before = self.errors.len();
        // Call position: a built-in function is a fair suggestion here.
        let saved = self.call_callee_span.replace((span.offset, span.length));
        self.error_undefined_name(name, span);
        self.call_callee_span = saved;
        // B-2026-12-25-5: only enrich the existing unresolved Python
        // format diagnostic. A bounded literal `.Nf` has a direct Kāra
        // f-string precision spelling, but the argument's type/intent is
        // not proven here, so give help rather than a source edit.
        if name == "format"
            && args.len() == 2
            && args
                .iter()
                .all(|arg| arg.label.is_none() && !arg.mut_marker)
        {
            if let ExprKind::StringLit(spec) = &args[1].value.kind {
                if let Some(digits) = spec.strip_prefix('.').and_then(|s| s.strip_suffix('f')) {
                    if !digits.is_empty()
                        && digits.len() <= 2
                        && digits.bytes().all(|b| b.is_ascii_digit())
                    {
                        if let Some(err) = self.errors.get_mut(before).filter(|err| {
                            err.message.starts_with(
                                "undefined name 'format': Kāra has no `format` function",
                            )
                        }) {
                            let value = match &args[0].value.kind {
                                ExprKind::Identifier(n)
                                    if args[0].value.span.length == n.len() + 2 =>
                                {
                                    format!("r#{n}")
                                }
                                ExprKind::Identifier(n) => n.clone(),
                                _ => "x".to_string(),
                            };
                            err.message.push_str(&format!("; for a numeric value Python's `.{digits}f` is written as `f\"{{{value}:.{digits}}}\"` in Kāra (omit the trailing `f`)"));
                        }
                    }
                }
            }
        }
        // Re-gate whatever the shared emitter produced. Done here rather than
        // by threading `argc` through `error_undefined_name` because that fn
        // has several early-return arms (par-sibling reads, builtin misuse)
        // that must keep behaving exactly as they do for a non-call read.
        if let Some(err) = self.errors.get(before) {
            if err.replacement.is_some() {
                if let Some(sug) = err.suggestion.clone() {
                    if !self.call_arity_allows_rename(&sug, argc) {
                        self.errors[before].replacement = None;
                    }
                }
            }
        }
    }

    /// Python's and Go's free-function builtins, which Kāra spells as a
    /// method of the first argument (B-2026-11-20-76, -79). Each one names
    /// its Kāra form; where that form is a one-to-one rewrite of the call
    /// (`sum(v)` -> `v.iter().sum()`), the edit goes with it. A builtin whose
    /// Kāra form returns something else (`max(v)` is an `Option`) or needs a
    /// statement of its own (`sorted`) is told without an edit.
    fn python_go_builtin(&mut self, name: &str, span: Span, args: &[CallArg]) -> bool {
        if self.wildcard_hides_unresolved_names() {
            return false;
        }
        // (name, arity, method chain before the call's own `(`, or None for no edit, note)
        let (arity, chain, note): (usize, Option<&str>, &str) = match name {
            "len" if args.len() == 1 => (1, Some(".len("), "`len` is a method: `v.len()`"),
            "sum" => (
                1,
                Some(".iter().sum("),
                "`sum` is an iterator's: `v.iter().sum()`",
            ),
            "enumerate" => (
                1,
                Some(".iter().enumerate("),
                "`enumerate` is an iterator's: `v.iter().enumerate()`",
            ),
            "reversed" => (
                1,
                Some(".iter().rev("),
                "`reversed` is Python's: `v.iter().rev()`",
            ),
            "str" => (
                1,
                Some(".to_string("),
                "`str(x)` is Python's: `x.to_string()`",
            ),
            "zip" => (2, None, "`zip` is an iterator's: `a.iter().zip(b.iter())`"),
            "sorted" => (
                1,
                None,
                "`sorted` is Python's: sort a copy, `let mut w = v.clone(); w.sort();`",
            ),
            "int" => (
                1,
                None,
                "a number is read from text with `s.parse()`, which returns a `Result` \
                 (`s.parse().unwrap()` stops the program on bad text, as Python's raises)",
            ),
            "float" => (
                1,
                None,
                "a number is read from text with `s.parse()`, which returns a `Result` \
                 (`s.parse().unwrap()` stops the program on bad text, as Python's raises); \
                 infinity is `f64.INFINITY`",
            ),
            "append" => (
                2,
                None,
                "`append` is Go's: Kāra adds an element in place, `v.push(x)`, with no \
                 `v = ` (and a list's elements with `v.extend(w)`)",
            ),
            _ => return false,
        };
        if args.len() != arity || args.iter().any(|a| a.label.is_some() || a.mut_marker) {
            return false;
        }
        let simple = |e: &Expr| {
            matches!(
                e.kind,
                ExprKind::Identifier(_) | ExprKind::FieldAccess { .. } | ExprKind::StringLit(_)
            )
        };
        let mut edits = Vec::new();
        let first = &args[0].value;
        let first_end = first.span.offset + first.span.length;
        if let Some(chain) = chain {
            let wrap = !simple(first);
            edits.push(TextEdit {
                offset: span.offset,
                length: first.span.offset - span.offset,
                replacement: if wrap { "(".to_string() } else { String::new() },
            });
            edits.push(TextEdit {
                offset: first_end,
                length: 0,
                replacement: if wrap {
                    format!("){chain}")
                } else {
                    chain.to_string()
                },
            });
        } else if name == "zip" && simple(first) && simple(&args[1].value) {
            let second = &args[1].value;
            let second_end = second.span.offset + second.span.length;
            edits.push(TextEdit {
                offset: span.offset,
                length: first.span.offset - span.offset,
                replacement: String::new(),
            });
            edits.push(TextEdit {
                offset: first_end,
                length: second.span.offset - first_end,
                replacement: ".iter().zip(".to_string(),
            });
            edits.push(TextEdit {
                offset: second_end,
                length: 0,
                replacement: ".iter()".to_string(),
            });
        }
        self.errors.push(ResolveError {
            message: format!("undefined name '{name}': {note}"),
            span,
            kind: ResolveErrorKind::UndefinedName,
            suggestion: None,
            replacement: None,
            stub_hint: None,
        });
        if !edits.is_empty() {
            self.error_fix_diffs
                .insert(SpanKey::from_span(&span), edits);
        }
        true
    }

    /// design.md § Module System, wildcard precedence rule 2: a name offered
    /// by two wildcards "produces a compile error **at the use site**". The
    /// expansion pass bound neither candidate, so the name genuinely is not in
    /// scope by the time a reference reaches here — this turns what would be a
    /// misleading "undefined name" (with an edit-distance suggestion for some
    /// unrelated name) into the diagnostic the spec asks for, naming both
    /// modules and the fix. Returns `true` when it reported, so the caller
    /// stops.
    /// True when this file carries a wildcard import the single-file resolver
    /// could not expand, AND the file is a member of a package — so an
    /// unresolved module-scope name is more likely to be one of the names the
    /// wildcard would have supplied than a typo.
    ///
    /// Single-file mode already trusts cross-module imports blindly: it binds
    /// `import db.conn.open;`'s `open` without checking, precisely because the
    /// file may be one translation unit of a build it cannot see. A wildcard
    /// is the same situation with the names withheld — there is nothing to
    /// bind, so every name it would have supplied looks undefined. Claiming
    /// `E0100 undefined name 'label', did you mean 'Map'?` for a program that
    /// compiles is worse than staying quiet, so the whole undefined-name /
    /// undefined-type channel goes silent for such a file. Project mode (which
    /// expands the wildcard for real) still reports genuine typos.
    ///
    /// Gated on `pub_refs_may_be_external` because in single-file mode the CLI
    /// sets that flag to exactly "this file lives inside a package's `src/`".
    /// Since B-2026-08-20-16, `karac check <file>` / `karac run <file>` analyse
    /// the whole package when one can be assembled, so this covers the residual
    /// single-file path — a package with no entry file, or any other caller
    /// that resolves one member on its own.
    fn wildcard_hides_unresolved_names(&self) -> bool {
        self.tree.is_none() && self.unexpanded_wildcard_import && self.pub_refs_may_be_external
    }

    fn report_ambiguous_wildcard(&mut self, name: &str, span: Span) -> bool {
        let Some(modules) = self.wildcard_ambiguities.get(name) else {
            return false;
        };
        let sources = modules.join("` and `");
        let first = modules.first().cloned().unwrap_or_default();
        self.errors.push(ResolveError {
            message: format!(
                "`{name}` is ambiguous — it is exposed by the wildcard imports of `{sources}`; \
                 add an explicit import (e.g. `import {first}.{name};`) to choose one"
            ),
            span,
            kind: ResolveErrorKind::AmbiguousWildcardImport,
            // No `suggestion`: the CLI renders that field as "did you mean
            // `X`?", which wants a bare replacement token, and WHICH module to
            // take the name from is the user's call — there is no single edit
            // to propose.
            suggestion: None,
            replacement: None,
            stub_hint: None,
        });
        true
    }

    /// B-2026-10-30-27: `name` is what a failed import's fix binds in this
    /// module, so the import's E0113 already reports this use's mistake.
    fn named_by_failed_import_fix(&self, name: &str) -> bool {
        self.failed_import_fixes
            .contains_key(&(self.current_module, name.to_string()))
    }

    /// The names in scope a correction may offer: not a name bound only by
    /// an import that failed to resolve.
    fn suggestable_names(&self) -> Vec<&str> {
        let failed: Vec<&str> = self
            .failed_import_fixes
            .iter()
            .filter(|((m, _), _)| *m == self.current_module)
            .map(|(_, bound)| bound.as_str())
            .collect();
        let mut names = self.table.visible_names();
        names.retain(|n| !failed.contains(n));
        names
    }

    fn error_undefined_name(&mut self, name: &str, span: Span) {
        if self.report_ambiguous_wildcard(name, span) {
            return;
        }
        if self.named_by_failed_import_fix(name) {
            return;
        }
        if self.wildcard_hides_unresolved_names() {
            return;
        }
        // B-2026-07-02-5: the name exists — as a binding of a SIBLING branch
        // of the enclosing `par { }` block. Each top-level statement of a
        // `par { }` is a concurrent branch with its own scope, so the read
        // is illegal; say so instead of "undefined name" (pre-fix this shape
        // slipped resolution entirely and panicked the interpreter /
        // errored ungracefully in codegen).
        if let Some(sibling_span) = self.par_sibling_bindings.get(name) {
            self.errors.push(ResolveError {
                message: format!(
                    "cannot read '{}' from a sibling `par` branch: each top-level statement in a `par {{ }}` block is a concurrent branch with its own scope (bound at {}:{}); the branch bindings are only combinable after the join — in the block's tail expression or after the `par {{ }}` block",
                    name, sibling_span.line, sibling_span.column,
                ),
                span,
                kind: ResolveErrorKind::UndefinedName,
                suggestion: None,
                replacement: None,
                stub_hint: None,
            });
            return;
        }
        // Phase-10 `#[target(...)]`: a name that exists in source but was
        // filtered for the current compilation target gets the targeted
        // diagnostic instead of a bare undefined-name + fuzzy suggestion.
        if let Some(spec) = self.target_tombstones.get(name) {
            self.errors.push(ResolveError {
                message: format!(
                    "'{}' is not available on target `{}` — it is gated to \
                     `#[target({})]`",
                    name,
                    crate::target::active_target(),
                    spec,
                ),
                span,
                kind: ResolveErrorKind::UndefinedName,
                suggestion: None,
                replacement: None,
                stub_hint: None,
            });
            return;
        }
        // Rust's heap box: Kāra has none, so no near name is the answer
        // (`Box` -> `Hex` is one edit away). `Box.new(e)` is `e`
        // (B-2026-11-04-43).
        if name == "Box" {
            let replacement = self
                .program
                .rust_box_new
                .get(&span.offset)
                .cloned()
                .map(Box::new);
            self.errors.push(ResolveError {
                message: "`Box` is Rust's heap box: Kāra has none (design.md § dyn Trait). A \
                          value is owned where it is, and a `dyn Trait` or function value is \
                          already a handle, so `Box.new(e)` is `e`"
                    .to_string(),
                span,
                kind: ResolveErrorKind::UndefinedName,
                suggestion: None,
                replacement,
                stub_hint: None,
            });
            return;
        }
        if self.report_rust_binary_heap(name, span) {
            return;
        }
        if self.report_rust_reverse(name, span) {
            return;
        }
        if self.report_foreign_name(name, span) {
            return;
        }
        if self.report_unimported_library_type(name, span, ResolveErrorKind::UndefinedName) {
            return;
        }
        // A value name is suggested a value name: `range` is not `Range`,
        // nor `null` `Mul` (B-2026-11-07-40).
        let upper = |s: &str| s.starts_with(|c: char| c.is_ascii_uppercase());
        // Outside call position a built-in function is no answer: it cannot
        // be used as a value, so `let q = prnt;` rewritten to `print` fails
        // again with "is a built-in function" (B-2026-11-16-290).
        let in_call = self.call_callee_span == Some((span.offset, span.length));
        let call_only = |c: &str| {
            !in_call
                && self
                    .table
                    .lookup(c)
                    .is_some_and(|sym| self.table.prelude_fn_ids.contains(&sym.id))
        };
        let visible: Vec<&str> = self
            .suggestable_names()
            .into_iter()
            .filter(|c| upper(c) == upper(name) && !call_only(c))
            .collect();
        // Same known-rename preference as `error_undefined_type` — the
        // constructor half (`TreeMap.new()`) resolves as a NAME.
        // `str.from_utf8(b)`, Rust's `str::from_utf8` with its `::` made a
        // `.`, is `String.from_utf8`; the nearest name, `ptr`, is no answer
        // (kata 2096).
        let suggestion = if name == "str" {
            Some("String".to_string())
        } else {
            Self::renamed_stdlib_type(name)
                .map(str::to_string)
                .or_else(|| suggest_similar(name, &visible))
        };
        let mut message = format!("undefined name '{}'", name);
        // B-2026-12-25-5: bare Python names name the Kara spelling.
        let py_hint = match name {
            "Counter" => Some(
                "count with a `Map`: `let mut m = Map.new(); for x in xs { *m.entry(x).or_insert(0) += 1; }`",
            ),
            "hex" => Some("format with an f-string hex spec, `f\"{n:x}\"`"),
            "reduce" => Some("fold the iterator: `xs.iter().fold(init, f)`"),
            "itertools" => Some("use the iterator/collection methods directly, e.g. `v.combinations_eager(k)`"),
            "math" => Some("use the numeric methods directly, e.g. `x.hypot(y)` or `xs.iter().product()`"),
            "statistics" => Some("sort, then take the middle element for odd length or average the middle two for even length (handle empty input)"),
            "chain" => Some("join iterators with `a.iter().chain(b.iter())`; flatten nested with `.flat_map(|v| v.iter())`"),
            "os" => Some("use `import std.path; path.join(a, b)` for paths and `std.fs` for filesystem access; `commonprefix` is a text prefix scan"),
            "OrderedDict" => Some("`SortedMap` orders by key and `Map` iteration is unspecified; keep insertion order separately in a `Vec` of keys/pairs if you need it"),
            "namedtuple" => Some("use a `struct` with named fields"),
            "defaultdict" => Some("use a `Map` with `m.entry(k).or_insert(default)` when an eagerly evaluated default is fine; initialize conditionally where a lazy factory matters"),
            _ => None,
        };
        if let Some(hint) = py_hint {
            message.push_str(&format!(": `{name}` is Python's; in Kara, {hint}"));
        } else if let Some(ref s) = suggestion {
            message.push_str(&format!(", did you mean '{}'?", s));
        }
        let replacement = if py_hint.is_some() {
            None
        } else {
            suggestion
                .as_ref()
                .map(|s| Self::name_only_replacement(name, &span, s))
        };
        self.errors.push(ResolveError {
            message,
            span,
            kind: ResolveErrorKind::UndefinedName,
            suggestion: if py_hint.is_some() { None } else { suggestion },
            replacement,
            stub_hint: None,
        });
    }

    /// Variant of `error_undefined_name` used at call positions inside a
    /// `_test.kara` file. Attaches a `StubHint` that the CLI lifts into a
    /// `hints[].diff` entry proposing a stub for the missing function in
    /// the sibling production file. Slice 1: argument types ship as `_`
    /// placeholders unless [`infer_stub_arg_type`] can read a literal
    /// expression (slice 2 extends inference to explicit-typed bindings
    /// and to comparison-context return types). Reuses the existing
    /// `did you mean` suggestion logic so the diagnostic remains useful
    /// when the unresolved name is in fact a typo.
    /// Is a `did you mean` rename onto `candidate` safe to APPLY MACHINE-ALLY
    /// at a call site passing `argc` arguments?
    ///
    /// B-2026-08-18-47. `suggest_similar` accepts any candidate within edit
    /// distance 2, and the winner used to be written straight into a
    /// machine-applicable `TextEdit` that `karac fix` applies unreviewed — so
    /// an undefined `format("{}", 1)`, a name from another language rather than
    /// a typo of anything, was rewritten to `forget("{}", 1)`, the memory
    /// intrinsic.
    ///
    /// THE THRESHOLD IS NOT THE PROBLEM, which is worth stating because
    /// tightening it is the obvious move and it is measurably wrong. Over the
    /// 893 distinct function names in examples/ and kara-katas, perturbed with
    /// transpositions, single edits and genuine two-edit typos: distance-2
    /// suggestions recover the intended name 98.8% of the time (141,879 of
    /// 143,602). Restricting APPLY to distance 1 would discard those to block
    /// 1,642 wrong ones. A rule keyed on the candidate being a rearrangement of
    /// the typed name scores perfectly on transpositions alone and collapses
    /// once real two-edit typos are in the population — 133,692 good fixes lost
    /// against 1,628 bad ones blocked. Neither trade is worth making.
    ///
    /// What separates the bad renames is not spelling but FIT: `format` is not
    /// a typo of `forget`, and the call proves it — two arguments against a
    /// one-parameter intrinsic. A genuine typo of a function you are calling
    /// has the right argument count by construction, so this costs essentially
    /// nothing on the population the threshold exists to serve.
    ///
    /// SUGGESTING IS UNAFFECTED — only the machine-applicable edit is gated.
    /// A suggestion a human reads and rejects is cheap; an edit nobody reviewed
    /// is not, and that asymmetry is the whole point of the row.
    ///
    /// Returns `true` when arity is unknown (a non-function candidate, or one
    /// whose parameters the table does not carry): this must never become a
    /// silent way to drop good fixes.
    fn call_arity_allows_rename(&self, candidate: &str, argc: usize) -> bool {
        let Some(sym) = self.table.lookup(candidate) else {
            return true;
        };
        // B-2026-10-12-18: a local or parameter is a value, and renaming a
        // callee onto one (`abs(a)` to `a(a)`) calls an `i64`. A local that
        // holds a closure can be called, but the resolver cannot tell which
        // locals do, so it suggests the name and leaves the edit to a person.
        if matches!(sym.kind, SymbolKind::Variable { .. }) {
            return false;
        }
        let SymbolKind::Function { param_names } = &sym.kind else {
            return true;
        };
        // A PRELUDE function's `param_names` is empty by construction — the
        // resolver registers all 35 with `Vec::new()` — so the symbol table
        // cannot distinguish `forget` from a zero-parameter user function.
        // `PRELUDE_FN_ARITY` supplies the count for the ones that have a fixed
        // one, and returning `None` for the variadic rest means "do not gate".
        let declared = if self.table.prelude_fn_ids.contains(&sym.id) {
            match crate::prelude::prelude_fn_arity(candidate) {
                Some(n) => n,
                None => return true,
            }
        } else {
            param_names.len()
        };
        // `<=`, not `==`: a parameter with a default makes the accepted count a
        // RANGE, and this must never reject a call that would have compiled.
        // Over-supply is the signal that matters and the one the row's repro
        // trips — `format("{}", 1)` hands two arguments to a one-parameter
        // intrinsic.
        argc <= declared
    }

    pub(crate) fn error_undefined_call_with_stub(
        &mut self,
        name: &str,
        span: Span,
        args: &[CallArg],
    ) {
        if self.named_by_failed_import_fix(name) {
            return;
        }
        if self.report_rust_binary_heap(name, span) {
            return;
        }
        if self.report_rust_reverse(name, span) {
            return;
        }
        if self.report_foreign_name(name, span) {
            return;
        }
        if self.report_unimported_library_type(name, span, ResolveErrorKind::UndefinedName) {
            return;
        }
        // A value name is suggested a value name: `range` is not `Range`,
        // nor `null` `Mul` (B-2026-11-07-40).
        let upper = |s: &str| s.starts_with(|c: char| c.is_ascii_uppercase());
        let visible: Vec<&str> = self
            .suggestable_names()
            .into_iter()
            .filter(|c| upper(c) == upper(name))
            .collect();
        // Same known-rename preference as `error_undefined_type` — the
        // constructor half (`TreeMap.new()`) resolves as a NAME.
        // `str.from_utf8(b)`, Rust's `str::from_utf8` with its `::` made a
        // `.`, is `String.from_utf8`; the nearest name, `ptr`, is no answer
        // (kata 2096).
        let suggestion = if name == "str" {
            Some("String".to_string())
        } else {
            Self::renamed_stdlib_type(name)
                .map(str::to_string)
                .or_else(|| suggest_similar(name, &visible))
        };
        let mut message = format!("undefined name '{}'", name);
        if let Some(ref s) = suggestion {
            message.push_str(&format!(", did you mean '{}'?", s));
        }
        // B-2026-08-18-47 — SUGGEST freely, APPLY only when the call fits.
        let replacement = suggestion
            .as_ref()
            .filter(|s| self.call_arity_allows_rename(s, args.len()))
            .map(|s| Self::name_only_replacement(name, &span, s));
        let stub_args: Vec<StubArg> = args
            .iter()
            .map(|a| StubArg {
                inferred_type: infer_stub_arg_type(&a.value),
            })
            .collect();
        let stub = Box::new(StubHint {
            callee_name: name.to_string(),
            args: stub_args,
            return_type: None,
        });
        self.errors.push(ResolveError {
            message,
            span,
            kind: ResolveErrorKind::UndefinedName,
            suggestion,
            replacement,
            stub_hint: Some(stub),
        });
    }

    /// A machine-applicable rename of just the IDENTIFIER at the start of
    /// `span`.
    ///
    /// The diagnostic spans these suggestions ride are not all identifier-sized.
    /// A typo'd call (`helpr(41)`) spans exactly `helpr`, so replacing the whole
    /// span is right; a type position spans `TreeMap[i64, i64]` and an
    /// associated call spans `TreeMap.new()`, so replacing the whole span
    /// swallows the generic args and the constructor — measured, `karac fix`
    /// turned `let mut m: TreeMap[i64, i64] = TreeMap.new();` into `let mut m:
    /// SortedMap = SortedMap;`, which does not compile. Every one of these
    /// spans STARTS at the name, so clamping the edit to the name's length is
    /// correct in all three cases and strictly safer than the alternative.
    /// B-2026-08-17-38.
    /// A value word from another language a newcomer writes on the first day
    /// (`null`, `nil`, `True`, Python's `range(n)`, Go's `fmt.Println(x)`),
    /// undeclared here: name Kāra's spelling instead of an edit-distance
    /// guess, with a fix where the rewrite is certain (B-2026-11-07-40).
    fn report_foreign_name(&mut self, name: &str, span: Span) -> bool {
        // `std.mem.take(..)`: Rust's path written with dots (kata 2076).
        if let Some((message, edit, import)) =
            self.program.rust_std_paths.get(&span.offset).cloned()
        {
            // A module of Kāra's library not yet imported: the import and the
            // shortened call are one fix (B-2026-11-15-19).
            let replacement = match import {
                Some(line) => {
                    self.error_fix_diffs.insert(
                        SpanKey::from_span(&span),
                        vec![
                            TextEdit {
                                offset: 0,
                                length: 0,
                                replacement: line,
                            },
                            edit,
                        ],
                    );
                    None
                }
                None => Some(Box::new(edit)),
            };
            self.errors.push(ResolveError {
                message,
                span,
                kind: ResolveErrorKind::UndefinedName,
                suggestion: None,
                replacement,
                stub_hint: None,
            });
            return true;
        }
        let call = self
            .program
            .foreign_calls
            .get(&span.offset)
            .cloned()
            .map(Box::new);
        let (message, replacement): (&str, Option<Box<TextEdit>>) = match name {
            "null" | "NULL" | "nullptr" | "undefined" => (
                "Kāra has no null: an absent value is `None`, of type `Option[T]`",
                Some(Self::name_only_replacement(name, &span, "None")),
            ),
            "nil" => (
                "Kāra has no `nil`: an absent value is `None`, and a failure is a `Result`: \
                 `match` on `Ok` / `Err`, or use `?`",
                None,
            ),
            "True" => (
                "`True` is Python: Kāra's booleans are `true` and `false`",
                Some(Self::name_only_replacement(name, &span, "true")),
            ),
            "False" => (
                "`False` is Python: Kāra's booleans are `true` and `false`",
                Some(Self::name_only_replacement(name, &span, "false")),
            ),
            "range" => (
                "`range(n)` is Python: Kāra writes the range `0..n` (`a..b` for \
                 `range(a, b)`), and `(a..b).step_by(s)` for a step",
                call,
            ),
            "fmt" => (
                "`fmt` is Go's: Kāra prints with `println(x)` and `print(x)`, and formats \
                 with an f-string `f\"{x}\"`",
                call,
            ),
            // Rust's `format!` and Python's `format`: the nearest name is
            // `forget`, the memory intrinsic (B-2026-11-16-290).
            "format" => (
                "undefined name 'format': Kāra has no `format` function, and an f-string formats, `f\"{x} and {y}\"`, \
                 and `x.to_string()` renders one value",
                None,
            ),
            "Rc" | "RefCell" => (RC_REFCELL_HELP, None),
            // JavaScript's and Java's library names (B-2026-11-24-8): the
            // nearest names by spelling are `Match` and `Interner`, which a
            // fix would write in (the forms with an edit are mended at
            // parse, so what arrives here is the rest).
            "Math" => (
                "undefined name 'Math': `Math` is JavaScript's and Java's: a Kāra number \
                 has `max`, `min`, `abs`, `floor`, `ceil`, `sqrt` and `pow` as methods, \
                 `a.max(b)`, `x.sqrt()`",
                None,
            ),
            "Integer" | "Long" | "Double" | "Float" | "Boolean" | "Short" | "Byte" => (
                "undefined name: Java's boxed number types are not Kāra's: a number is parsed \
                 with `i64.parse(s)` (`i32`, `f64`, ..), a `Result` that is `Err` where \
                 Java throws, and its limits are `i64.MAX` / `i64.MIN`",
                None,
            ),
            "parseInt" | "parseFloat" | "Number" => (
                "undefined name: JavaScript's `parseInt(s)` reads digits until the first \
                 that is not one; Kāra's `i64.parse(s)` reads the whole text, a `Result` \
                 that is `Err` for anything else (`f64.parse(s)` for a float)",
                None,
            ),
            "console" | "System" | "Console" => (
                "undefined name: JavaScript's `console`, Java's `System` and C#'s `Console` \
                 are not Kāra's: a line is printed with `println(x)`, without one with \
                 `print(x)`, to standard error with `eprintln(x)`",
                None,
            ),
            "this" if self.table.lookup("self").is_some() => (
                "`this` is Java's and JavaScript's: a Kāra method names its receiver `self`",
                Some(Self::name_only_replacement(name, &span, "self")),
            ),
            "this" => (
                "`this` is Java's and JavaScript's: a Kāra method names its receiver `self`, \
                 its first parameter (`fn get(self) -> T`)",
                None,
            ),
            _ => return false,
        };
        self.errors.push(ResolveError {
            message: message.to_string(),
            span,
            kind: ResolveErrorKind::UndefinedName,
            suggestion: None,
            replacement,
            stub_hint: None,
        });
        true
    }

    fn name_only_replacement(name: &str, span: &Span, to: &str) -> Box<TextEdit> {
        Box::new(TextEdit {
            offset: span.offset,
            length: span.length.min(name.len()),
            replacement: to.to_string(),
        })
    }

    /// The stdlib name a SPEC-ONLY spelling should resolve to.
    ///
    /// `docs/design.md` writes the sorted map as `TreeMap` in twelve places —
    /// its collection table, its own method table, and twice as the prescribed
    /// remedy for `Map`'s unspecified iteration order — while the language ships
    /// it as `SortedMap`. The spec is incoherent with itself there rather than
    /// merely ahead of the implementation: it pairs `TreeMap` with `SortedSet`
    /// inside single sentences ("uses `TreeMap[K, V]` / `SortedSet[T]`"), and
    /// `SortedSet` is what both the spec and the code call the set. So
    /// B-2026-08-17-38 settles the pair on `Sorted*` and corrects the spec.
    ///
    /// The mapping stays because correcting the document does not correct
    /// what has already been read from it. Anyone — or any model — working
    /// from the old text writes `TreeMap` and used to get a bare "undefined
    /// type" with no route to the real name; edit distance cannot bridge
    /// `TreeMap` → `SortedMap`. Routed through the same `suggestion` /
    /// `replacement` channel as a typo, so the diagnostic names the type AND
    /// `karac fix` repairs it.
    ///
    /// `TreeSet` is here for symmetry: the spec never uses it, but anyone
    /// reaching for `TreeMap`'s sibling by analogy lands on the same wall.
    ///
    /// Rust's collections rename the same way (`HashMap` -> `Map`,
    /// `BTreeSet` -> `SortedSet`, [`crate::parser::rust_collection_rename`]):
    /// `HashSet` was otherwise "did you mean 'Hasher'?" (B-2026-11-04-5).
    /// `BinaryHeap` -> `PriorityQueue` is right for a TYPE only; a name
    /// position goes through [`Self::report_rust_binary_heap`] first.
    ///
    /// Python's `Dict` (the `typing` name) is a `Map` too: it was otherwise
    /// "did you mean 'Div'?" (B-2026-11-07-53).
    ///
    /// Other languages' double-ended queues are `VecDeque`: Java's and
    /// Kotlin's `Deque` / `ArrayDeque`, Python's `deque`, Java's `Queue`
    /// and Rust's `LinkedList` when it is used as one. Edit distance does
    /// not reach `VecDeque` from them (B-2026-11-08-59, kata 1522).
    fn renamed_stdlib_type(name: &str) -> Option<&'static str> {
        match name {
            "TreeMap" => Some("SortedMap"),
            "Dict" => Some("Map"),
            "TreeSet" => Some("SortedSet"),
            "Deque" | "ArrayDeque" | "deque" | "Queue" | "LinkedList" => Some("VecDeque"),
            // Python's and Go's type names (B-2026-11-20-74, -77).
            "int" => Some("i64"),
            "float" | "float64" => Some("f64"),
            "list" => Some("Vec"),
            "dict" => Some("Map"),
            "set" => Some("Set"),
            // Java's, C#'s and TypeScript's (B-2026-11-24-8).
            "boolean" => Some("bool"),
            "List" | "ArrayList" | "IList" => Some("Vec"),
            "Dictionary" => Some("Map"),
            // Kotlin's and Swift's. Swift's `Int` is 64 bits, Kotlin's 32:
            // `i64` is Kāra's own integer, the type a literal takes.
            "Int" | "Long" => Some("i64"),
            "Double" => Some("f64"),
            "Float" => Some("f32"),
            "Boolean" | "Bool" => Some("bool"),
            "Char" | "Character" => Some("char"),
            _ => crate::parser::rust_collection_rename(name),
        }
    }

    /// `BinaryHeap` in a name position (`BinaryHeap.from(v)`, what
    /// `BinaryHeap::from(v)` reads as). Rust's heap pops the largest first and
    /// Kāra's `PriorityQueue` the smallest, so the rename the type takes would
    /// reverse the program: the diagnostic says so, and its fix is the
    /// largest-first constructor the parser recorded, `max_first` /
    /// `max_first_from` (none for another method). B-2026-11-04-5.
    fn report_rust_binary_heap(&mut self, name: &str, span: Span) -> bool {
        if name != "BinaryHeap" {
            return false;
        }
        // Which way this heap pops is told from the heap it builds, not the
        // program: a plain heap can sit beside a `Reverse` one (kata 2034).
        let sides = &self.program.rust_heap_ctor_sides;
        let smallest = sides.smallest.contains(&span.offset);
        if sides.unsure.contains(&span.offset) {
            self.errors.push(ResolveError {
                message: "`BinaryHeap` is Rust's heap, which pops the largest first; this \
                          program wraps the items of some heap in `Reverse` to pop the smallest, \
                          and which kind this one is cannot be told: Kāra's `PriorityQueue` \
                          pops the smallest first, so a heap whose items are wrapped is \
                          `PriorityQueue.new()` (and the `Reverse` goes) and a heap of bare items \
                          is `PriorityQueue.max_first()`"
                    .to_string(),
                span,
                kind: ResolveErrorKind::UndefinedName,
                suggestion: Some("PriorityQueue".to_string()),
                replacement: None,
                stub_hint: None,
            });
            return true;
        }
        // One unsure heap holds back every heap's fix and every `Reverse`'s:
        // a later round would read the program without the evidence those
        // fixes remove, and guess.
        let replacement = self
            .program
            .rust_heap_ctor
            .get(&span.offset)
            .filter(|_| sides.unsure.is_empty())
            .cloned()
            .map(|mut e| {
                if smallest {
                    e.replacement = e
                        .replacement
                        .replace("max_first_from", "from")
                        .replace("max_first", "new");
                }
                Box::new(e)
            });
        if smallest {
            self.errors.push(ResolveError {
                message: "`BinaryHeap` is Rust's heap, which pops the largest first, and this \
                          heap's items are wrapped in `Reverse` to pop the smallest; Kāra's \
                          `PriorityQueue` pops the smallest first, so `BinaryHeap.new()` is \
                          `PriorityQueue.new()` and the `Reverse` goes"
                    .to_string(),
                span,
                kind: ResolveErrorKind::UndefinedName,
                suggestion: Some("PriorityQueue".to_string()),
                replacement,
                stub_hint: None,
            });
            return true;
        }
        self.errors.push(ResolveError {
            message: "`BinaryHeap` is Rust's heap, which pops the largest first; Kāra's is \
                      `PriorityQueue`, which pops the smallest first unless it is built with \
                      `PriorityQueue.max_first()` or `PriorityQueue.max_first_from(v)`, so \
                      `BinaryHeap.new()` is `PriorityQueue.max_first()` and \
                      `BinaryHeap.from(v)` is `PriorityQueue.max_first_from(v)`"
                .to_string(),
            span,
            kind: ResolveErrorKind::UndefinedName,
            suggestion: Some("PriorityQueue".to_string()),
            replacement,
            stub_hint: None,
        });
        true
    }

    /// `Reverse` unimported, Rust's `std::cmp::Reverse`, which makes a
    /// `BinaryHeap` pop the smallest first. Kāra's `PriorityQueue` does that
    /// already, so around a heap's item (`heap.push(Reverse(x))`,
    /// `Some(Reverse(p))`) in a program that builds a Rust heap the fix drops
    /// the name, and the heap's constructor fix becomes the smallest-first
    /// `PriorityQueue.new()` ([`Self::rust_heaps_pop_smallest`]). As the
    /// whole body of a sort key, the fix writes the descending `sort_by`
    /// (kata 1058, [`crate::ast::Program::rust_reverse_sort_keys`]).
    /// Anywhere else it is `std.cmp.Reverse` (B-2026-11-10-41), and the fix
    /// imports it ([`crate::ast::Program::std_cmp_reverse_import`]); the
    /// typechecker's then writes Rust's `Reverse(x)` as its literal. Never
    /// the did-you-mean `Release` (kata 1057).
    fn report_rust_reverse(&mut self, name: &str, span: Span) -> bool {
        if name != "Reverse" {
            return false;
        }
        let replacement = self
            .program
            .rust_reverse_wraps
            .get(&span.offset)
            .filter(|_| self.rust_heaps_pop_smallest())
            .cloned()
            .map(Box::new);
        if replacement.is_none() {
            if let Some(edit) = self.program.rust_reverse_sort_keys.get(&span.offset) {
                self.errors.push(ResolveError {
                    message: "`Reverse` is Rust's `std::cmp::Reverse`; Kāra has no such \
                              wrapper, and a descending sort compares the keys the other way \
                              round: `sort_by(|a, b| b.cmp(a))`"
                        .to_string(),
                    span,
                    kind: ResolveErrorKind::UndefinedName,
                    suggestion: None,
                    replacement: Some(Box::new(edit.clone())),
                    stub_hint: None,
                });
                return true;
            }
        }
        let message = if replacement.is_some() {
            "`Reverse` is Rust's `std::cmp::Reverse`, which makes a `BinaryHeap` pop the \
             smallest first; Kāra's `PriorityQueue` pops the smallest first already, so \
             drop `Reverse` and build the queue with `PriorityQueue.new()`"
        } else {
            "`Reverse` is `std.cmp.Reverse`, which a program imports before it uses it: \
             `import std.cmp.Reverse;` (a struct: Rust's `Reverse(x)` is `Reverse { value: \
             x }`, and `r.0` is `r.value`)"
        };
        // Every other use: the import, the same edit at each, applied once
        // (B-2026-11-10-41).
        let replacement =
            replacement.or_else(|| self.program.std_cmp_reverse_import.clone().map(Box::new));
        self.errors.push(ResolveError {
            message: message.to_string(),
            span,
            kind: ResolveErrorKind::UndefinedName,
            suggestion: None,
            replacement,
            stub_hint: None,
        });
        true
    }

    /// A type a gated library module defines (`Pool`, `PoolError` in
    /// `std.pool`), named without its import: the error says which module,
    /// and its fix adds `import <module>.{Name};` after the program's last
    /// import (B-2026-11-16-187). Each name is its own import line, so two
    /// names of one module take a second `karac fix` pass; the uses of one
    /// name share the edit, which applies once.
    fn report_unimported_library_type(
        &mut self,
        name: &str,
        span: Span,
        kind: ResolveErrorKind,
    ) -> bool {
        if !name.starts_with(|c: char| c.is_ascii_uppercase()) {
            return false;
        }
        let Some(module) = crate::prelude::gated_module_defining_type(name) else {
            return false;
        };
        let import = format!("import {module}.{{{name}}};");
        let replacement = self.program.import_insert.map(|(offset, after)| {
            Box::new(TextEdit {
                offset,
                length: 0,
                replacement: format!("{import}\n{after}"),
            })
        });
        self.errors.push(ResolveError {
            message: format!(
                "`{name}` is in the library module `{module}`, which a program imports \
                 before it uses it: `{import}`"
            ),
            span,
            kind,
            suggestion: None,
            replacement,
            stub_hint: None,
        });
        true
    }

    /// Whether the program builds a Rust heap and wraps a heap's items in
    /// `Reverse` where [`Self::report_rust_reverse`] drops it: the heap then
    /// pops the smallest first, and its constructor is `PriorityQueue.new()`.
    fn rust_heaps_pop_smallest(&self) -> bool {
        !self.program.rust_reverse_wraps.is_empty()
            && !self.program.rust_heap_ctor.is_empty()
            && self.program.rust_heap_ctor_sides.unsure.is_empty()
    }

    fn error_undefined_type(&mut self, name: &str, span: Span) {
        if self.report_ambiguous_wildcard(name, span) {
            return;
        }
        // `BinaryHeap[Reverse[T]]`: Rust's wrapper in the heap's item type,
        // never the did-you-mean `Release` (kata 2008).
        if self.report_rust_reverse(name, span) {
            return;
        }
        if self.named_by_failed_import_fix(name) {
            return;
        }
        if self.effect_vars_in_scope.iter().any(|v| v == name) {
            self.errors.push(ResolveError {
                message: format!(
                    "`{name}` is an effect variable, not a type; it goes in a `with` clause \
                     (`Fn(T) with {name}`) or a type's effect argument (`S[with {name}]`)"
                ),
                span,
                kind: ResolveErrorKind::EffectVarKindMismatch,
                suggestion: None,
                replacement: None,
                stub_hint: None,
            });
            return;
        }
        if self.wildcard_hides_unresolved_names() {
            return;
        }
        // TypeScript's `number` is a 64-bit float: whether `f64` or an
        // integer type was meant, the program says, not the name.
        if name == "number" {
            self.errors.push(ResolveError {
                message: "undefined type 'number': TypeScript's `number` is a 64-bit float, \
                          Kāra's `f64`; a count or an index is an integer, `i64`"
                    .to_string(),
                span,
                kind: ResolveErrorKind::UndefinedType,
                suggestion: None,
                replacement: None,
                stub_hint: None,
            });
            return;
        }
        // Rust's `Box<T>` written as `Box[T]` (kata 2046): Kāra has no heap
        // box, the owned form of a value is the value, so the type is `T`.
        if name == "Box" {
            let replacement = self
                .program
                .rust_box_new
                .get(&span.offset)
                .cloned()
                .map(Box::new);
            self.errors.push(ResolveError {
                message: "`Box` is Rust's heap box: Kāra has none (design.md § dyn Trait). A \
                          value is owned where it is, and a `dyn Trait` or function value is \
                          already a handle, so `Box[T]` is `T`"
                    .to_string(),
                span,
                kind: ResolveErrorKind::UndefinedType,
                suggestion: None,
                replacement,
                stub_hint: None,
            });
            return;
        }
        if matches!(name, "Rc" | "RefCell") {
            self.errors.push(ResolveError {
                message: RC_REFCELL_HELP.to_string(),
                span,
                kind: ResolveErrorKind::UndefinedType,
                suggestion: None,
                replacement: None,
                stub_hint: None,
            });
            return;
        }
        if self.report_unimported_library_type(name, span, ResolveErrorKind::UndefinedType) {
            return;
        }
        // A type's correction is a type: a binding, function or constant
        // in scope is no candidate (`Pool[Conn]` once became `pool[Conn]`,
        // the local `pool`). A capitalised name is a primitive's misspelling
        // only when it is that primitive in another case (`Bool`, `I64`),
        // so `Pool[Conn]` does not become `bool[Conn]` (B-2026-11-16-191).
        let mut visible = self.suggestable_names();
        visible.retain(|n| {
            let Some(sym) = self.table.lookup(n) else {
                return true;
            };
            match sym.kind {
                SymbolKind::Variable { .. }
                | SymbolKind::Function { .. }
                | SymbolKind::Constant
                | SymbolKind::EnumVariant { .. }
                | SymbolKind::SelfValue
                | SymbolKind::ExternFunction
                | SymbolKind::ConstParam
                | SymbolKind::EffectVerb => false,
                // Prelude types/traits share the Primitive kind but are
                // capitalised type names, so a typo of one (`Stirng`,
                // `Vek`) is a candidate; only the lowercase primitives
                // keep the case guard above.
                SymbolKind::Primitive => {
                    n.starts_with(char::is_uppercase)
                        || !name.starts_with(char::is_uppercase)
                        || n.eq_ignore_ascii_case(name)
                }
                _ => true,
            }
        });
        // A known rename wins over edit distance — `TreeMap` is nowhere near
        // `SortedMap` by distance, so the generic suggester cannot find it.
        let suggestion = Self::renamed_stdlib_type(name)
            .map(str::to_string)
            .or_else(|| suggest_similar(name, &visible));
        let mut message = format!("undefined type '{}'", name);
        if let Some(ref s) = suggestion {
            message.push_str(&format!(", did you mean '{}'?", s));
        }
        let replacement = suggestion
            .as_ref()
            .map(|s| Self::name_only_replacement(name, &span, s));
        // A heap filled by `collect` keeps Rust's largest-first order only
        // when the collected items go to `PriorityQueue.max_first_from`
        // (B-2026-11-15-80, kata 2208). A heap of `Reverse` items too, as
        // its `Reverse` stays: the largest `Reverse` is the smallest item
        // Rust's heap pops (B-2026-11-15-86). Where the program drops `Reverse`
        // from its heaps, the plain queue already pops the smallest.
        // A field's heap has one per struct literal that fills it
        // (B-2026-11-27-3).
        let collected: Vec<TextEdit> = if name == "BinaryHeap" {
            let pop_smallest = self.rust_heaps_pop_smallest();
            self.program
                .rust_heap_collect
                .get(&span.offset)
                .into_iter()
                .flatten()
                .filter(|(_, reversed)| !(*reversed && pop_smallest))
                .map(|(edit, _)| edit.clone())
                .collect()
        } else {
            Vec::new()
        };
        self.errors.push(ResolveError {
            message,
            span,
            kind: ResolveErrorKind::UndefinedType,
            suggestion,
            replacement,
            stub_hint: None,
        });
        // Rust's `or_default()` on a map of these heaps: Kāra's `Entry`
        // puts in the heap it is given, and Rust's was largest-first,
        // unless the program drops its items' `Reverse` (B-2026-11-18-46).
        if name == "BinaryHeap" && self.program.rust_heap_ctor_sides.unsure.is_empty() {
            let calls: Vec<_> = self
                .program
                .rust_heap_or_defaults
                .iter()
                .filter(|c| c.heap == span.offset)
                .cloned()
                .collect();
            for call in calls {
                let heap = if call.reversed && self.rust_heaps_pop_smallest() {
                    "PriorityQueue.new()"
                } else {
                    "PriorityQueue.max_first()"
                };
                self.errors.push(ResolveError {
                    message: format!(
                        "no method 'or_default' on Kāra's `Entry`, which puts in the value it is \
                         given: Rust's `BinaryHeap` pops the largest first and Kāra's \
                         `PriorityQueue.new()` the smallest, so the heap is `or_insert({heap})`"
                    ),
                    span: call.span,
                    kind: ResolveErrorKind::UndefinedName,
                    suggestion: None,
                    replacement: Some(Box::new(TextEdit {
                        offset: call.span.offset,
                        length: call.span.length,
                        replacement: format!("or_insert({heap})"),
                    })),
                    stub_hint: None,
                });
            }
        }
        for edit in collected {
            self.errors.push(ResolveError {
                message: "this `BinaryHeap` is filled by `collect`, and Rust's heap pops the \
                          largest first while Kāra's `PriorityQueue` pops the smallest: \
                          `PriorityQueue.max_first_from(..collect())` keeps the order"
                    .to_string(),
                span,
                kind: ResolveErrorKind::UndefinedType,
                suggestion: None,
                replacement: Some(Box::new(edit)),
                stub_hint: None,
            });
        }
    }

    fn record_resolution(&mut self, span: &Span, id: SymbolId) {
        self.resolutions.insert(SpanKey::from_span(span), id);
    }

    /// Record that node `node` names symbol `id`, followed by `rest` (the
    /// path segments after the one that resolved).
    pub(crate) fn record_node_ref(&mut self, node: NodeId, id: SymbolId, rest: &[String]) {
        self.node_refs.insert(
            node,
            NodeRef {
                symbol: id,
                rest: rest.to_vec(),
                builtin: false,
            },
        );
    }

    /// Record that the binding `defined` (the result of defining a local) is
    /// introduced by pattern node `node`.
    pub(crate) fn record_binding_node(
        &mut self,
        defined: &Result<SymbolId, ResolveError>,
        node: NodeId,
    ) {
        if let Ok(id) = defined {
            self.binding_nodes.insert(*id, node);
        }
    }

    /// Note that `span` *starts* at a bare identifier naming `id`, even if
    /// it runs past its end. See [`Resolver::ident_ref_offsets`]; called
    /// alongside `record_resolution` from the two sites that resolve a name
    /// written as a plain identifier.
    pub(crate) fn record_ident_ref(&mut self, span: &Span, id: SymbolId) {
        if self.pending_binding_renames.is_empty() {
            return;
        }
        self.ident_ref_offsets.insert(span.offset, id);
    }
}

/// Best-effort local inference of a call-argument's type for the
/// signature-from-call-site stub diagnostic. Returns `None` (rendered as
/// `_`) when the expression's type depends on type-checker state the
/// resolver cannot consult. Slice 2 covers the literal cases that are
/// fully determinable at parse time:
///
/// - Integer literal with a suffix → the suffix's wire form (`i32`,
///   `u64`, `i128`, …). Unsuffixed integers fall back to `i64`, the
///   language's default integer type (see
///   `typechecker::const_eval::infer_operand_target_ty` for the canonical
///   reference).
/// - Float literal with a suffix → `f32` / `f64`. Unsuffixed floats
///   default to `f64`.
/// - Boolean literal → `bool`. Char literal → `char`.
/// - Plain / multi-line string literal → `String` (matches
///   `type_display(Type::Str)`).
/// - C-string literal → `ref CStr` (matches the
///   `infer_expr` arm shipped with line 587).
///
/// Identifier arguments, complex expressions, struct literals, and
/// collection literals fall back to `None`. The post-typecheck-refinement
/// layer (deferred — see the design.md inference-scope table) is where
/// those gain types; the resolver only sees what's local to the call.
fn infer_stub_arg_type(expr: &Expr) -> Option<String> {
    use crate::token::{FloatSuffix, IntSuffix};
    let ty = match &expr.kind {
        ExprKind::Integer(_, suffix) => match suffix {
            Some(IntSuffix::I8) => "i8",
            Some(IntSuffix::I16) => "i16",
            Some(IntSuffix::I32) => "i32",
            Some(IntSuffix::I64) => "i64",
            Some(IntSuffix::I128) => "i128",
            Some(IntSuffix::U8) => "u8",
            Some(IntSuffix::U16) => "u16",
            Some(IntSuffix::U32) => "u32",
            Some(IntSuffix::U64) => "u64",
            Some(IntSuffix::U128) => "u128",
            Some(IntSuffix::Usize) => "usize",
            Some(IntSuffix::Isize) => "isize",
            None => "i64",
        },
        ExprKind::Float(_, suffix) => match suffix {
            Some(FloatSuffix::F16) => "f16",
            Some(FloatSuffix::BF16) => "bf16",
            Some(FloatSuffix::F32) => "f32",
            Some(FloatSuffix::F64) => "f64",
            None => "f64",
        },
        ExprKind::Bool(_) => "bool",
        ExprKind::CharLit(_) => "char",
        ExprKind::ByteLit(_) | ExprKind::ByteStringLit(_) => "u8",
        ExprKind::StringLit(_) => "String",
        ExprKind::CStringLit { .. } => "ref CStr",
        _ => return None,
    };
    Some(ty.to_string())
}

/// Methods that writers coming from C, Python or Go call as free functions
/// (`abs(x)`, `len(v)`, `sqrt(x)`). An undefined callee of one of these names
/// is reported as the method call it should be (B-2026-10-12-18).
const METHOD_SPELLED_AS_FUNCTION: &[&str] = &[
    "abs",
    "signum",
    "sqrt",
    "cbrt",
    "floor",
    "ceil",
    "round",
    "trunc",
    "pow",
    "powi",
    "powf",
    "exp",
    "ln",
    "log2",
    "log10",
    "sin",
    "cos",
    "tan",
    "len",
    "is_empty",
    "to_string",
    "to_uppercase",
    "to_lowercase",
    "trim",
    "reverse",
    "sort",
    "contains",
    "clamp",
];

/// What `Rc` and `RefCell`, as a name or a type, are in Kāra; the fix is
/// the parser's, at the `use std::rc::Rc;` line (`parser/rust_rc.rs`).
/// B-2026-11-08-65.
const RC_REFCELL_HELP: &str = "`Rc` and `RefCell` are Rust's: Kāra has neither. A `shared struct` \
     is reference counted, and its `mut` fields can be written through any handle (design.md \
     §11), so `Rc<RefCell<T>>` is a `T` declared `shared struct` with `mut` fields, \
     `Rc::new(RefCell::new(x))` is `x`, `Rc::ptr_eq(&a, &b)` is `a.ref_eq(b)`, and `.borrow()` / \
     `.borrow_mut()` are the handle itself";

/// `db.UserDB` or `UserDB` as written in an attribute argument.
fn attribute_dotted_path(expr: &Expr) -> Option<Vec<String>> {
    match &expr.kind {
        ExprKind::Identifier(name) => Some(vec![name.clone()]),
        ExprKind::Path { segments, .. } if !segments.is_empty() => Some(segments.clone()),
        ExprKind::FieldAccess { object, field } => {
            let mut path = attribute_dotted_path(object)?;
            path.push(field.clone());
            Some(path)
        }
        _ => None,
    }
}
