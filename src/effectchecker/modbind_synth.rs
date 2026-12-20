//! Synthetic per-binding resource attribution for module-level
//! `let mut` bindings (design.md §1322 + §1330).
//!
//! Every module-level `let mut BINDING` implicitly declares a
//! project-internal `effect resource BINDING_resource`. Reads of the
//! binding contribute `reads(BINDING_resource)` to the enclosing
//! function's inferred effect set; assignments contribute
//! `writes(BINDING_resource)`. Immutable `let` declares no synthetic
//! resource — reads of immutable bindings are free.
//!
//! Under `#[thread_local]`, the synthetic resource is wrapped as
//! `ThreadLocal[BINDING_resource]` (design.md §1330) so it never
//! conflicts with itself across tasks — each task holds a disjoint
//! instance, semantically.
//!
//! Despite the module name, the walker here serves TWO rules: the
//! module-binding attribution described above, and the function-as-value
//! effect edges of B-2026-08-23-7 (a mention of a free function in value
//! position contributes its effects to the enclosing function). They share
//! one traversal because both need the same two things — a shadow stack over
//! every binding form, and an exhaustive `walk_expr` — and the traversal,
//! not the recording, is the cost. Each rule's recording is independently
//! switchable: `ModBindingSynthWalker::new` takes both tables, and either
//! may be empty.
//!
//! Wiring: a per-binding pair of synthetic "callee" keys
//! (`__modbind_read.<NAME>` / `__modbind_write.<NAME>`) is seeded
//! into `inferred_effects` at start-of-check with the appropriate
//! effect, and a shadow-aware walker pushes those keys as
//! pseudo-call entries when it encounters a read/write of the
//! binding in a function body. The existing call-graph propagation
//! then carries the synthetic effect through callers (a function
//! that calls another function which mutates the binding inherits
//! the `writes(BINDING_resource)`), keeping conflict analysis
//! unchanged.

use rustc_hash::{FxHashMap, FxHashSet};

use crate::intern::{Interner, Symbol};

use crate::ast::*;
use crate::token::Span;

use super::{Effect, EffectOrigin, EffectSet};

/// Metadata for a single module-level `let mut` binding.
#[derive(Debug, Clone)]
pub(crate) struct ModBindingInfo {
    /// `<NAME>_resource` for the bare case, or
    /// `ThreadLocal[<NAME>_resource]` when `#[thread_local]` is
    /// present (design.md §1330).
    pub(crate) resource_name: String,
    /// Source span of the binding declaration. Used as the secondary
    /// label on the slice-7 par-block conflict diagnostic so the
    /// programmer can see both the offending `par { }` and the
    /// declaration that bound the synthetic resource.
    pub(crate) decl_span: Span,
    /// Pre-minted `__modbind_read.<NAME>` / `__modbind_write.<NAME>`
    /// synthetic callee-key symbols, so the body walker pushes a
    /// `Symbol` per site instead of `format!`-ing one.
    pub(crate) read_key: Symbol,
    pub(crate) write_key: Symbol,
    /// `true` when the binding's declared type is one of the
    /// explicit concurrency primitives — `Atomic[T]`, `Mutex[T]`,
    /// `RwLock[T]`, `Arc[T]` — per design.md §1328. Slice 7's
    /// par-block check uses this to skip the rejection: those types
    /// carry their own synchronisation, so writing them concurrently
    /// is well-defined. `#[thread_local]` also escapes the
    /// rejection via the resource-wrapping path (the resource name
    /// is `ThreadLocal[BINDING_resource]`, which never conflicts
    /// with itself across tasks), so this flag stays `false` for
    /// thread-locals; the par-block check filters them out by
    /// resource-name prefix instead.
    pub(crate) is_concurrency_primitive: bool,
}

/// Synthetic callee-key prefix for the read side. The suffix is the
/// binding's source name (e.g. `__modbind_read.COUNTER`). The full
/// key is seeded once in `inferred_effects` with the synthetic
/// `reads(<resource>)` effect.
pub(crate) const MODBIND_READ_PREFIX: &str = "__modbind_read.";

/// Synthetic callee-key prefix for the write side.
pub(crate) const MODBIND_WRITE_PREFIX: &str = "__modbind_write.";

impl<'a> super::EffectChecker<'a> {
    /// Walk `program.items` and populate `modbind_let_mut` with one
    /// entry per `let mut` module binding. Immutable `let` bindings
    /// are skipped — they declare no synthetic resource.
    pub(crate) fn collect_module_let_mut_bindings(&mut self) {
        for item in &self.program.items {
            let b = match item {
                Item::ModuleBinding(b) => b,
                _ => continue,
            };
            if !b.is_mut {
                continue;
            }
            let is_thread_local = b.attributes.iter().any(|a| a.is_bare("thread_local"));
            let base = format!("{}_resource", b.name);
            let resource_name = if is_thread_local {
                format!("ThreadLocal[{}]", base)
            } else {
                base
            };
            let is_concurrency_primitive =
                b.ty.as_ref()
                    .map(type_is_concurrency_primitive)
                    .unwrap_or(false);
            self.modbind_let_mut.insert(
                self.interner.intern(&b.name),
                ModBindingInfo {
                    resource_name,
                    decl_span: b.span,
                    read_key: self
                        .interner
                        .intern(&format!("{}{}", MODBIND_READ_PREFIX, b.name)),
                    write_key: self
                        .interner
                        .intern(&format!("{}{}", MODBIND_WRITE_PREFIX, b.name)),
                    is_concurrency_primitive,
                },
            );
        }
    }

    /// Walk `program.items` and record the initializer closure of every
    /// `let X: LazyLock[T] = LazyLock.new(|| ...)` MODULE binding, keyed by
    /// the binding's name.
    ///
    /// design.md § Module-Level Bindings specifies that a `LazyLock`'s
    /// first-access initialization is attributed to the CALLING function.
    /// The closure is not at the call site — it is at the binding — so the
    /// walk needs a way back from `CACHE.get()` to the closure `CACHE` was
    /// built with, and this map is it (B-2026-08-26-16).
    ///
    /// `let mut` is irrelevant here (a `LazyLock` is declared with plain
    /// `let` by construction), so unlike the sibling above this does not
    /// filter on mutability.
    pub(crate) fn collect_lazy_lock_inits(&mut self) {
        for item in &self.program.items {
            let Item::ModuleBinding(b) = item else {
                continue;
            };
            let Some(init) = lazy_lock_init_closure(&b.value) else {
                continue;
            };
            self.lazy_lock_inits
                .insert(self.interner.intern(&b.name), init.clone());
        }
    }

    /// Look up a binding name in the `let mut` table and return its
    /// metadata. Slice 7's par-block check uses this through the
    /// synthetic resource name carried on the offending effect.
    pub(crate) fn lookup_modbind_by_resource<'r>(
        &self,
        resource: &'r str,
    ) -> Option<(&'r str, &ModBindingInfo)> {
        // Resource names take one of two forms — `<NAME>_resource` for
        // bare bindings and `ThreadLocal[<NAME>_resource]` for
        // `#[thread_local]` ones. We strip either decoration and look
        // the source name up in the table.
        let inner = resource
            .strip_prefix("ThreadLocal[")
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(resource);
        let name = inner.strip_suffix("_resource")?;
        let sym = self.interner.get(name)?;
        self.modbind_let_mut.get(&sym).map(|v| (name, v))
    }

    /// `true` when `resource` is the synthetic effect-resource name
    /// of a module-level `let mut` binding (with or without the
    /// `ThreadLocal[...]` wrapper). Used by slice 8 / verify_declarations
    /// to filter synthetic effects out of the missing/over-declared
    /// checks — they can't be declared in source, so the generic
    /// "add `with reads(X)`" fix-it would be wrong; slice 8's
    /// dedicated rejection owns those diagnostics instead.
    pub(crate) fn is_synthetic_modbind_resource(&self, resource: &str) -> bool {
        self.lookup_modbind_by_resource(resource).is_some()
    }
}

/// Returns `true` when the outermost type name of `ty` is one of the
/// supported concurrency primitives per design.md §1328. Generics
/// are not inspected — `Atomic[i64]`, `Mutex[Vec[i64]]`,
/// `RwLock[shared struct S]`, `Arc[shared struct S]` are all
/// recognised purely by the root path segment.
fn type_is_concurrency_primitive(ty: &TypeExpr) -> bool {
    let segments = match &ty.kind {
        TypeKind::Path(p) => &p.segments,
        _ => return false,
    };
    let last = match segments.last() {
        Some(s) => s.as_str(),
        None => return false,
    };
    matches!(last, "Atomic" | "Mutex" | "RwLock" | "Arc")
}

/// True when a LOCAL `let` binding declares a concurrency primitive — either
/// by an explicit `Atomic[T]` / `Mutex[T]` / `RwLock[T]` / `Arc[..]`
/// annotation, or (unannotated) by an `X.new(..)` constructor RHS for one of
/// those wrapper types (`let c = Atomic.new(0)` parses as
/// `Call(Path([\"Atomic\", \"new\"]), ..)`). Such a binding is the SANCTIONED
/// escape for mutating captured state inside `par {}` (design.md §1329, and
/// B-2026-07-18-28 makes the Atomic/Mutex case actually work under codegen),
/// so a write to it must NOT be flagged by the captured-local-write check.
fn is_concurrency_primitive_local_decl(ty: Option<&TypeExpr>, value: &Expr) -> bool {
    if let Some(te) = ty {
        if type_is_concurrency_primitive(te) {
            return true;
        }
    }
    if let ExprKind::Call { callee, .. } = &value.kind {
        if let ExprKind::Path { segments, .. } = &callee.kind {
            if segments.len() == 2
                && matches!(segments[0].as_str(), "Atomic" | "Mutex" | "RwLock" | "Arc")
            {
                return true;
            }
        }
    }
    false
}

/// The three name-sets the captured-local-write check needs (B-2026-07-18-27),
/// gathered in one AST pass over a function body:
/// - `mut_nonprim`: `let mut` locals declared OUTSIDE any `par {}` whose type
///   is not a concurrency primitive — the bindings a par-branch write races.
/// - `prim`: locals (any) declared OUTSIDE `par {}` whose type IS a
///   concurrency primitive — the sanctioned escape, never flagged.
/// - `branch_local`: every binding name declared INSIDE some `par {}` branch —
///   these shadow enclosing names, so a same-named write in a branch targets
///   the branch-local, not a capture, and must not be flagged.
#[derive(Default)]
struct ParWriteScope {
    mut_nonprim: HashSet<String>,
    prim: HashSet<String>,
    branch_local: HashSet<String>,
}

fn collect_par_write_scope_block(block: &Block, in_par: bool, out: &mut ParWriteScope) {
    for stmt in &block.stmts {
        match &stmt.kind {
            StmtKind::Let {
                is_mut,
                pattern,
                ty,
                value,
            } => {
                collect_par_write_scope_expr(value, in_par, out);
                let is_prim = is_concurrency_primitive_local_decl(ty.as_ref(), value);
                for name in pattern.binding_names() {
                    if in_par {
                        out.branch_local.insert(name);
                    } else if is_prim {
                        out.prim.insert(name);
                    } else if *is_mut {
                        out.mut_nonprim.insert(name);
                    }
                }
            }
            StmtKind::LetElse {
                pattern,
                ty,
                value,
                else_block,
            } => {
                collect_par_write_scope_expr(value, in_par, out);
                collect_par_write_scope_block(else_block, in_par, out);
                // `let ... else` carries no `is_mut` and is rarely mutable;
                // record only the primitive escape / branch-local shadow so a
                // hypothetical mutable one is never wrongly flagged.
                let is_prim = is_concurrency_primitive_local_decl(ty.as_ref(), value);
                for name in pattern.binding_names() {
                    if in_par {
                        out.branch_local.insert(name);
                    } else if is_prim {
                        out.prim.insert(name);
                    }
                }
            }
            StmtKind::LetUninit { is_mut, name, .. } => {
                if in_par {
                    out.branch_local.insert(name.clone());
                } else if *is_mut {
                    out.mut_nonprim.insert(name.clone());
                }
            }
            StmtKind::Assign { target, value } | StmtKind::CompoundAssign { target, value, .. } => {
                collect_par_write_scope_expr(target, in_par, out);
                collect_par_write_scope_expr(value, in_par, out);
            }
            StmtKind::Expr(e) => collect_par_write_scope_expr(e, in_par, out),
            StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => {
                collect_par_write_scope_block(body, in_par, out)
            }
            StmtKind::MultiAssign { .. } => {}
        }
    }
    if let Some(e) = &block.final_expr {
        collect_par_write_scope_expr(e, in_par, out);
    }
}

fn collect_par_write_scope_expr(expr: &Expr, in_par: bool, out: &mut ParWriteScope) {
    macro_rules! ge {
        ($e:expr) => {
            collect_par_write_scope_expr($e, in_par, out)
        };
    }
    macro_rules! gb {
        ($b:expr) => {
            collect_par_write_scope_block($b, in_par, out)
        };
    }
    match &expr.kind {
        // Descend into par branches with `in_par = true` so their local decls
        // register as branch-local shadows (and nested pars stay in_par).
        ExprKind::Par(b) => collect_par_write_scope_block(b, true, out),
        ExprKind::Block(b)
        | ExprKind::Comptime(b)
        | ExprKind::Unsafe(b)
        | ExprKind::Try(b)
        | ExprKind::Seq(b)
        | ExprKind::Providers { body: b, .. }
        | ExprKind::LabeledBlock { body: b, .. } => gb!(b),
        ExprKind::Loop { body, .. } => gb!(body),
        ExprKind::If {
            condition,
            then_block,
            else_branch,
        } => {
            ge!(condition);
            gb!(then_block);
            if let Some(eb) = else_branch {
                ge!(eb);
            }
        }
        ExprKind::IfLet {
            value,
            then_block,
            else_branch,
            ..
        } => {
            ge!(value);
            gb!(then_block);
            if let Some(eb) = else_branch {
                ge!(eb);
            }
        }
        ExprKind::While {
            condition, body, ..
        } => {
            ge!(condition);
            gb!(body);
        }
        ExprKind::WhileLet { value, body, .. } => {
            ge!(value);
            gb!(body);
        }
        ExprKind::For { iterable, body, .. } => {
            ge!(iterable);
            gb!(body);
        }
        ExprKind::Match { scrutinee, arms } => {
            ge!(scrutinee);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    ge!(g);
                }
                ge!(&arm.body);
            }
        }
        ExprKind::Closure { body, .. } => ge!(body),
        ExprKind::Lock { mutex, body, .. } => {
            ge!(mutex);
            gb!(body);
        }
        ExprKind::Binary { left, right, .. }
        | ExprKind::NilCoalesce { left, right }
        | ExprKind::Pipe { left, right } => {
            ge!(left);
            ge!(right);
        }
        ExprKind::Unary { operand, .. } => ge!(operand),
        ExprKind::Call { callee, args } => {
            ge!(callee);
            for a in args {
                ge!(&a.value);
            }
        }
        ExprKind::MethodCall { object, args, .. } => {
            ge!(object);
            for a in args {
                ge!(&a.value);
            }
        }
        ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => ge!(object),
        ExprKind::OptionalChain { object, args, .. } => {
            ge!(object);
            if let Some(args) = args {
                for a in args {
                    ge!(&a.value);
                }
            }
        }
        ExprKind::Index { object, index } => {
            ge!(object);
            ge!(index);
        }
        ExprKind::Question(inner) | ExprKind::Cast { expr: inner, .. } => ge!(inner),
        ExprKind::Range { start, end, .. } => {
            if let Some(s) = start {
                ge!(s);
            }
            if let Some(e) = end {
                ge!(e);
            }
        }
        ExprKind::Tuple(items)
        | ExprKind::ArrayLiteral(items)
        | ExprKind::PrefixCollectionLiteral { items, .. } => {
            for it in items {
                ge!(it);
            }
        }
        ExprKind::RepeatLiteral { value, count, .. } => {
            ge!(value);
            ge!(count);
        }
        ExprKind::MapLiteral { entries, .. } => {
            for (k, v) in entries {
                ge!(k);
                ge!(v);
            }
        }
        ExprKind::StructLiteral { fields, spread, .. } => {
            for f in fields {
                ge!(&f.value);
            }
            if let Some(s) = spread {
                ge!(s);
            }
        }
        ExprKind::Return(opt) | ExprKind::Break { value: opt, .. } => {
            if let Some(e) = opt {
                ge!(e);
            }
        }
        ExprKind::InterpolatedStringLit(parts) => {
            for part in parts {
                if let ParsedInterpolationPart::Expr(e, _) = part {
                    ge!(e);
                }
            }
        }
        _ => {}
    }
}

impl<'a> super::EffectChecker<'a> {
    /// For every module-level `let mut BINDING`, seed `inferred_effects`
    /// with two synthetic callee keys carrying the read/write effects
    /// on the binding's synthetic resource. The walker emits these
    /// keys at call-collection time so existing call-graph propagation
    /// carries the synthetic effect through callers without any
    /// change to the propagation logic.
    pub(crate) fn seed_modbind_synth_effects(&mut self, builtin_span: &Span) {
        let entries: Vec<(Symbol, Symbol, String)> = self
            .modbind_let_mut
            .values()
            .map(|info| (info.read_key, info.write_key, info.resource_name.clone()))
            .collect();
        for (read_key, write_key, resource) in entries {
            let mut read_set = EffectSet::new();
            read_set.add(
                Effect {
                    verb: EffectVerbKind::Reads,
                    resource: resource.clone(),
                },
                EffectOrigin::Direct(*builtin_span),
            );
            let mut write_set = EffectSet::new();
            write_set.add(
                Effect {
                    verb: EffectVerbKind::Writes,
                    resource,
                },
                EffectOrigin::Direct(*builtin_span),
            );
            self.inferred_effects.insert(read_key, read_set);
            self.inferred_effects.insert(write_key, write_set);
        }
    }

    /// Walk a function body and emit synthetic `__modbind_*` call
    /// entries for every read / write of a module-level `let mut`
    /// binding. The shadow stack tracks local-let / parameter /
    /// pattern-introduced names so a body that shadows a module
    /// binding with a local of the same name does not contribute
    /// the synthetic effect (mirrors the typechecker's slice-5
    /// behaviour where local shadowing takes precedence over the
    /// module-binding LHS-mutability check).
    pub(crate) fn collect_modbind_synth_calls_in_block(
        &self,
        block: &Block,
        param_names: &[String],
    ) -> Vec<(Symbol, Span)> {
        if self.modbind_let_mut.is_empty() {
            return Vec::new();
        }
        static NO_FNS: std::sync::OnceLock<FxHashSet<Symbol>> = std::sync::OnceLock::new();
        let mut walker = ModBindingSynthWalker::new(
            &self.modbind_let_mut,
            &self.interner,
            NO_FNS.get_or_init(FxHashSet::default),
        );
        for p in param_names {
            walker.push_shadow(p.clone());
        }
        walker.walk_block(block);
        walker.calls
    }

    /// Function-as-value call edges for one body (B-2026-08-23-7): every
    /// identifier in value position that names a free function, minus the
    /// ones a local binding shadows.
    ///
    /// Computed ONCE per function and cached in
    /// `EffectChecker::fn_value_ref_calls` rather than recomputed at each
    /// use. The edges depend only on the body, but the two consumers ask
    /// repeatedly: `build_call_graph` runs four times per program (bounds,
    /// GPU gate, target gate, inference) and `infer_function_effects` runs
    /// once per convergence pass per SCC member. Walking per request cost
    /// 15–47% of effectcheck time (mesh n=1000: 8.51 → 11.94 ms); caching
    /// gives it back.
    ///
    /// Reuses the modbind walker with an empty binding table — see
    /// `ModBindingSynthWalker::fn_value_refs` for why that walk rather than
    /// a fresh one.
    pub(crate) fn collect_fn_value_ref_calls_in_block(
        &self,
        block: &Block,
        param_names: &[String],
    ) -> Vec<(Symbol, Span)> {
        if self.fn_value_ref_syms.is_empty() {
            return Vec::new();
        }
        static NO_BINDINGS: std::sync::OnceLock<FxHashMap<Symbol, ModBindingInfo>> =
            std::sync::OnceLock::new();
        let mut walker = ModBindingSynthWalker::new(
            NO_BINDINGS.get_or_init(FxHashMap::default),
            &self.interner,
            &self.fn_value_ref_syms,
        );
        for p in param_names {
            walker.push_shadow(p.clone());
        }
        walker.walk_block(block);
        walker.calls
    }

    /// Slice-7 par-block conflict rule (design.md §1328). For every
    /// `par { }` expression reachable from any function or method
    /// body, walk the block as a single execution region (the spec
    /// rejects writes from *any* branch, so the union of branch
    /// effects is the conflict surface); for each transitive effect
    /// of the region that lands on a synthetic per-binding resource,
    /// reject if the binding's type is not an explicit concurrency
    /// primitive (`Atomic[T]` / `Mutex[T]` / `RwLock[T]` / `Arc[...]`)
    /// and not `#[thread_local]`. The diagnostic copies the §1328
    /// fix-it verbatim and embeds the binding-decl line so the
    /// programmer can find the declaration without re-reading the
    /// span column.
    pub(crate) fn check_modbind_par_conflicts(&mut self) {
        if self.modbind_let_mut.is_empty() {
            return;
        }
        // Snapshot the bodies so we can mutate `self.errors` inside the
        // analysis loop without re-borrowing the maps. Cloning is
        // cheap here: the walk produces few results, and this only
        // runs once per program.
        let work: Vec<(Symbol, super::FnHandle)> = self
            .function_bodies
            .iter()
            .map(|(&n, f)| (n, f.clone()))
            .chain(self.method_bodies.iter().map(|(&n, f)| (n, f.clone())))
            .collect();
        for (_fn_name, f) in &work {
            let par_blocks = collect_par_blocks_in_block(&f.body);
            for (par_block, par_span) in par_blocks {
                self.check_one_par_block(&par_block, &par_span);
            }
        }
    }

    fn check_one_par_block(&mut self, block: &Block, par_span: &Span) {
        // Collect the par-block's transitive effects via the same
        // machinery `infer_function_effects` uses: direct calls +
        // synthetic modbind read/write entries → look up each
        // entry's seeded effect set.
        let bounds: FxHashMap<String, Vec<TraitBound>> = FxHashMap::default();
        let direct_calls = self.collect_calls_in_block(block, &bounds);
        let synth_calls = self.collect_modbind_synth_calls_in_block(block, &[]);
        // Function-as-value edges belong here too (B-2026-08-23-7): a par
        // block that reaches a module-binding writer through a VALUE rather
        // than a direct call is the same conflict, and the §1328 rule would
        // otherwise miss it for exactly the reason the public-boundary check
        // did.
        let fn_value_calls = self.collect_fn_value_ref_calls_in_block(block, &[]);
        let mut effects: Vec<Effect> = Vec::new();
        for (callee, _span) in direct_calls
            .into_iter()
            .chain(synth_calls)
            .chain(fn_value_calls)
        {
            for e in self.callee_effect_sets(callee).iter() {
                if !effects.contains(e) {
                    effects.push(e.clone());
                }
            }
        }
        // Track which bindings already reported so a par block that
        // writes the same binding twice still produces one
        // diagnostic per offending binding (not one per write site).
        let mut seen: HashSet<String> = HashSet::new();
        for effect in &effects {
            if !matches!(effect.verb, EffectVerbKind::Writes) {
                continue;
            }
            // `ThreadLocal[...]` resources never participate in the
            // conflict — per-task disjoint instances by construction.
            if effect.resource.starts_with("ThreadLocal[") {
                continue;
            }
            let Some((name, info)) = self.lookup_modbind_by_resource(&effect.resource) else {
                continue;
            };
            if info.is_concurrency_primitive {
                continue;
            }
            if !seen.insert(name.to_string()) {
                continue;
            }
            let decl_line = info.decl_span.line;
            let name_owned = name.to_string();
            self.errors.push(super::EffectError {
                message: format!(
                    "module-level let mut '{}' cannot be written from inside par {{ }} — wrap in Atomic[T], Mutex[T], or use #[thread_local] for per-task state (binding declared at line {})",
                    name_owned, decl_line
                ),
                span: *par_span,
                kind: super::EffectErrorKind::ModuleBindingWriteInPar,
                subtype_trace: None,
                replacement: None,
                undeclared: None,
                help: None,
            });
        }
    }

    /// B-2026-07-18-27: reject a captured LOCAL `let mut` written from inside a
    /// `par {}` branch. `check_one_par_block` above only catches MODULE-level
    /// bindings (they carry synthetic per-binding write effects); a captured
    /// local carries none, so `let mut a = 0; par { a = 10; }` slipped through
    /// the static check — a data race that then produces DIVERGENT results
    /// (codegen copies each branch's env by value and drops the write; the
    /// interpreter merges only the last branch), never the naive answer. Per
    /// design.md §104 (data-race freedom) + §1329 such a write must be a
    /// compile error unless the binding is wrapped in Atomic/Mutex/RwLock/Arc
    /// (the sanctioned escape B-2026-07-18-28 makes actually work), or marked
    /// `#[thread_local]` for per-task state.
    ///
    /// The check is deliberately CONSERVATIVE (the ledger flagged over-rejection
    /// risk): it flags only a `let mut` local declared outside every `par {}`
    /// (`mut_nonprim`) that is neither a concurrency primitive (`prim`) nor
    /// shadowed by any par-branch-local of the same name (`branch_local`). The
    /// resolver already guarantees a name assigned inside a branch is in scope,
    /// so any surviving flagged root is necessarily a captured enclosing
    /// binding — no per-branch scope stack needed. Bindings shadowed in a
    /// SIBLING branch are conservatively skipped (a rare false negative, never
    /// a false positive).
    pub(crate) fn check_captured_local_par_writes(&mut self) {
        let work: Vec<super::FnHandle> = self
            .function_bodies
            .values()
            .cloned()
            .chain(self.method_bodies.values().cloned())
            .collect();
        for f in &work {
            let body = &f.body;
            let mut scope = ParWriteScope::default();
            collect_par_write_scope_block(body, false, &mut scope);
            // The flag set: enclosing non-primitive `let mut` locals that are
            // neither the sanctioned primitive escape nor a par-branch shadow.
            let flagged: HashSet<String> = scope
                .mut_nonprim
                .iter()
                .filter(|n| !scope.prim.contains(*n) && !scope.branch_local.contains(*n))
                .cloned()
                .collect();
            if flagged.is_empty() {
                continue;
            }
            // One diagnostic per offending binding per function body (dedup
            // across the body's par blocks and any nested-par re-report).
            let mut reported: HashSet<String> = HashSet::new();
            for (par_block, par_span) in collect_par_blocks_in_block(body) {
                // Three write routes to the same binding, all equally dropped
                // by the by-value branch env: a direct assignment, a mutating
                // built-in collection method on the receiver, and a `mut`-marked
                // argument to a `mut ref T` parameter. Collecting only the first
                // is what let `par { xs.push(v); … }` and `par { bump(mut v); … }`
                // through (see `collect_mut_arg_roots_block`).
                let mut roots: HashSet<String> = HashSet::new();
                collect_assigned_roots_block(&par_block, &mut roots);
                collect_mut_method_receiver_roots_block(&par_block, &mut roots);
                collect_mut_arg_roots_block(&par_block, &mut roots);
                let mut ordered: Vec<&String> =
                    roots.iter().filter(|r| flagged.contains(*r)).collect();
                ordered.sort(); // deterministic diagnostic order
                for root in ordered {
                    if !reported.insert(root.clone()) {
                        continue;
                    }
                    self.errors.push(super::EffectError {
                        message: format!(
                            "local let mut '{}' cannot be written from inside par {{ }} — each branch runs on its own thread, so the write races and is dropped under codegen (the interpreter merges only the last branch); wrap it in Atomic[T], Mutex[T], RwLock[T], or Arc[shared struct S], or use #[thread_local] for per-task state",
                            root
                        ),
                        span: par_span,
                        kind: super::EffectErrorKind::ModuleBindingWriteInPar,
                        subtype_trace: None,
                        replacement: None,
                        undeclared: None,
                        help: None,
                    });
                }
            }
        }
    }

    /// Slice-8 `pub fn` synthetic-resource rejection (design.md §1326).
    /// Runs only under `public_effects = "declared"`. For each public
    /// function (top-level or impl method), walk its inferred effect
    /// set and emit one diagnostic per offending (function, binding)
    /// pair when the effect's resource is the synthetic per-binding
    /// name of a `let mut` whose type is NOT an explicit concurrency
    /// primitive (`Atomic[T]` / `Mutex[T]` / `RwLock[T]` / `Arc[...]`)
    /// and is NOT `#[thread_local]` (whose `ThreadLocal[...]` wrapper
    /// never conflicts across tasks, so a public function carrying
    /// that effect raises no synchronisation concern).
    ///
    /// The two supported escapes — verbatim per §1326 — are: wrap the
    /// binding in a named concurrency primitive and declare effects
    /// on the well-known wrapper resource, or set
    /// `public_effects = "inferred"` at the project level. The
    /// diagnostic carries both, plus the binding's decl line so the
    /// programmer can navigate without re-reading the span column.
    pub(crate) fn verify_pub_fn_no_synthetic_resource(&mut self) {
        if self.public_effects_policy != super::PublicEffectsPolicy::Declared
            && self.profile_config.package_effects.is_empty()
        {
            return;
        }
        if self.modbind_let_mut.is_empty() {
            return;
        }
        let fn_names: Vec<Symbol> = self.function_bodies.keys().copied().collect();
        let method_names: Vec<Symbol> = self.method_bodies.keys().copied().collect();
        for &name in fn_names.iter().chain(method_names.iter()) {
            let is_pub = self
                .function_visibility
                .get(&name)
                .copied()
                .unwrap_or(false);
            if !is_pub {
                continue;
            }
            let Some(inferred) = self.inferred_effects.get(&name).cloned() else {
                continue;
            };
            let span = self.function_spans.get(&name).cloned().unwrap_or(Span {
                line: 0,
                column: 0,
                offset: 0,
                length: 0,
            });
            if self.public_policy_of(name) != super::PublicEffectsPolicy::Declared {
                continue;
            }
            // One diagnostic per (function, offending binding). A
            // function that reads AND writes the same binding still
            // produces one diagnostic for that binding (writes
            // strictly dominates; both contribute the same fix).
            let mut seen: HashSet<String> = HashSet::new();
            for te in &inferred.effects {
                if self.is_transparent_verb(&te.effect.verb) {
                    continue;
                }
                // ThreadLocal-wrapped resources are per-task disjoint —
                // §1326's "no named synchronisation primitive" concern
                // doesn't apply, mirroring slice 7's filter.
                if te.effect.resource.starts_with("ThreadLocal[") {
                    continue;
                }
                let Some((binding_name, info)) =
                    self.lookup_modbind_by_resource(&te.effect.resource)
                else {
                    continue;
                };
                // Concurrency-primitive escape (§1326 path (a)): the
                // developer has chosen the supported wrapping; the
                // synthetic-resource concern doesn't apply.
                if info.is_concurrency_primitive {
                    continue;
                }
                let binding_name = binding_name.to_string();
                if !seen.insert(binding_name.clone()) {
                    continue;
                }
                let verb = super::verb_name(&te.effect.verb);
                let decl_line = info.decl_span.line;
                self.errors.push(super::EffectError {
                    message: format!(
                        "public function '{}' performs {}({}) on module-level let mut '{}' \
                         (binding declared at line {}); the synthetic per-binding resource \
                         is not nameable in a `with ...` declaration. Either wrap the \
                         binding in Atomic[T], Mutex[T], RwLock[T], or Arc[shared struct S] \
                         and expose pub fn methods that declare effects on those well-known \
                         resources, or set public_effects = \"inferred\" in kara.toml",
                        self.interner.resolve(name),
                        verb,
                        te.effect.resource,
                        binding_name,
                        decl_line,
                    ),
                    span,
                    kind: super::EffectErrorKind::PubFnSyntheticResource,
                    subtype_trace: None,
                    replacement: None,
                    undeclared: None,
                    help: None,
                });
            }
        }
    }
}

use std::collections::HashSet;

/// Collect the root binding of every CALL-SITE MUTATION MARKER (`f(mut x)`,
/// `f(mut x.field)`, `f(mut x[i])` → `x`) reachable in `block`.
///
/// The third leg of the captured-local-par-write check, beside
/// [`collect_assigned_roots_block`] (`=` / `[i] =` targets) and
/// [`collect_mut_method_receiver_roots_block`] (`acc.push(v)` receivers).
/// Without it, a write routed through a `mut ref T` parameter —
/// `par { bump(mut v); … }` — recorded NO root, so the check passed and both
/// backends then dropped the write silently: codegen copies each capture by
/// value into the branch env struct (`codegen/par_blocks.rs`, whose by-value
/// design explicitly assumes "plain `let mut` captures are rejected upstream by
/// the concurrency checker"), while the interpreter harvests only the branch's
/// own innermost scope at the join. That produced a run-vs-build divergence
/// (interpreter applies the write, native drops it) on a program `karac check`
/// called clean.
///
/// The `mut` marker is an exact signal for the flagged set and needs no type
/// information: design.md Feature 4 Part 1½ REQUIRES the marker on precisely
/// the arguments whose place root is a fresh owned binding — which is what a
/// `let mut` local is — while an argument already rooted at an in-scope
/// `mut ref` binding forwards unmarked (and is never a `let mut` local, so it
/// is not in the flagged set to begin with). The auto-par analyzer already
/// keys on the same marker (`concurrency.rs`'s `arg.mut_marker ||
/// param_is_mut_ref` test); this brings explicit `par {}` to parity.
fn collect_mut_arg_roots_block(block: &Block, out: &mut HashSet<String>) {
    for stmt in &block.stmts {
        match &stmt.kind {
            StmtKind::Assign { target, value } | StmtKind::CompoundAssign { target, value, .. } => {
                collect_mut_arg_roots_expr(target, out);
                collect_mut_arg_roots_expr(value, out);
            }
            StmtKind::Let { value, .. } => collect_mut_arg_roots_expr(value, out),
            StmtKind::LetElse {
                value, else_block, ..
            } => {
                collect_mut_arg_roots_expr(value, out);
                collect_mut_arg_roots_block(else_block, out);
            }
            StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => {
                collect_mut_arg_roots_block(body, out)
            }
            StmtKind::Expr(e) => collect_mut_arg_roots_expr(e, out),
            StmtKind::LetUninit { .. } | StmtKind::MultiAssign { .. } => {}
        }
    }
    if let Some(final_expr) = &block.final_expr {
        collect_mut_arg_roots_expr(final_expr, out);
    }
}

/// Expression sibling of [`collect_mut_arg_roots_block`].
fn collect_mut_arg_roots_expr(expr: &Expr, out: &mut HashSet<String>) {
    // Every argument list in the language is reached through one of the three
    // arms below; record the marked ones, then recurse uniformly.
    match &expr.kind {
        ExprKind::Call { callee, args } => {
            collect_mut_arg_roots_expr(callee, out);
            for arg in args {
                if arg.mut_marker {
                    if let Some(root) = assign_target_root(&arg.value) {
                        out.insert(root);
                    }
                }
                collect_mut_arg_roots_expr(&arg.value, out);
            }
        }
        ExprKind::MethodCall { object, args, .. } => {
            collect_mut_arg_roots_expr(object, out);
            for arg in args {
                if arg.mut_marker {
                    if let Some(root) = assign_target_root(&arg.value) {
                        out.insert(root);
                    }
                }
                collect_mut_arg_roots_expr(&arg.value, out);
            }
        }
        ExprKind::OptionalChain { object, args, .. } => {
            collect_mut_arg_roots_expr(object, out);
            if let Some(args) = args {
                for arg in args {
                    if arg.mut_marker {
                        if let Some(root) = assign_target_root(&arg.value) {
                            out.insert(root);
                        }
                    }
                    collect_mut_arg_roots_expr(&arg.value, out);
                }
            }
        }
        ExprKind::InterpolatedStringLit(parts) => {
            for part in parts {
                if let ParsedInterpolationPart::Expr(e, _) = part {
                    collect_mut_arg_roots_expr(e, out);
                }
            }
        }
        ExprKind::Binary { left, right, .. }
        | ExprKind::NilCoalesce { left, right }
        | ExprKind::Pipe { left, right } => {
            collect_mut_arg_roots_expr(left, out);
            collect_mut_arg_roots_expr(right, out);
        }
        ExprKind::Unary { operand, .. } => collect_mut_arg_roots_expr(operand, out),
        ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
            collect_mut_arg_roots_expr(object, out);
        }
        ExprKind::Index { object, index } => {
            collect_mut_arg_roots_expr(object, out);
            collect_mut_arg_roots_expr(index, out);
        }
        ExprKind::Block(b)
        | ExprKind::Comptime(b)
        | ExprKind::Par(b)
        | ExprKind::Seq(b)
        | ExprKind::Unsafe(b)
        | ExprKind::Try(b)
        | ExprKind::Providers { body: b, .. } => collect_mut_arg_roots_block(b, out),
        ExprKind::If {
            condition,
            then_block,
            else_branch,
        } => {
            collect_mut_arg_roots_expr(condition, out);
            collect_mut_arg_roots_block(then_block, out);
            if let Some(eb) = else_branch {
                collect_mut_arg_roots_expr(eb, out);
            }
        }
        ExprKind::IfLet {
            value,
            then_block,
            else_branch,
            ..
        } => {
            collect_mut_arg_roots_expr(value, out);
            collect_mut_arg_roots_block(then_block, out);
            if let Some(eb) = else_branch {
                collect_mut_arg_roots_expr(eb, out);
            }
        }
        ExprKind::While {
            condition, body, ..
        } => {
            collect_mut_arg_roots_expr(condition, out);
            collect_mut_arg_roots_block(body, out);
        }
        ExprKind::WhileLet { value, body, .. } => {
            collect_mut_arg_roots_expr(value, out);
            collect_mut_arg_roots_block(body, out);
        }
        ExprKind::Loop { body, .. } | ExprKind::LabeledBlock { body, .. } => {
            collect_mut_arg_roots_block(body, out)
        }
        ExprKind::For { iterable, body, .. } => {
            collect_mut_arg_roots_expr(iterable, out);
            collect_mut_arg_roots_block(body, out);
        }
        ExprKind::Match { scrutinee, arms } => {
            collect_mut_arg_roots_expr(scrutinee, out);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    collect_mut_arg_roots_expr(g, out);
                }
                collect_mut_arg_roots_expr(&arm.body, out);
            }
        }
        ExprKind::Closure { body, .. } => collect_mut_arg_roots_expr(body, out),
        ExprKind::Lock { mutex, body, .. } => {
            collect_mut_arg_roots_expr(mutex, out);
            collect_mut_arg_roots_block(body, out);
        }
        ExprKind::Tuple(items)
        | ExprKind::ArrayLiteral(items)
        | ExprKind::PrefixCollectionLiteral { items, .. } => {
            for it in items {
                collect_mut_arg_roots_expr(it, out);
            }
        }
        ExprKind::RepeatLiteral { value, count, .. } => {
            collect_mut_arg_roots_expr(value, out);
            collect_mut_arg_roots_expr(count, out);
        }
        ExprKind::MapLiteral { entries, .. } => {
            for (k, v) in entries {
                collect_mut_arg_roots_expr(k, out);
                collect_mut_arg_roots_expr(v, out);
            }
        }
        ExprKind::StructLiteral { fields, spread, .. } => {
            for f in fields {
                collect_mut_arg_roots_expr(&f.value, out);
            }
            if let Some(s) = spread {
                collect_mut_arg_roots_expr(s, out);
            }
        }
        ExprKind::Return(opt) | ExprKind::Break { value: opt, .. } => {
            if let Some(e) = opt {
                collect_mut_arg_roots_expr(e, out);
            }
        }
        ExprKind::Question(inner) | ExprKind::Cast { expr: inner, .. } => {
            collect_mut_arg_roots_expr(inner, out);
        }
        ExprKind::Range { start, end, .. } => {
            if let Some(s) = start {
                collect_mut_arg_roots_expr(s, out);
            }
            if let Some(e) = end {
                collect_mut_arg_roots_expr(e, out);
            }
        }
        ExprKind::Identifier(_)
        | ExprKind::Path { .. }
        | ExprKind::Integer(_, _)
        | ExprKind::Float(_, _)
        | ExprKind::Bool(_)
        | ExprKind::CharLit(_)
        | ExprKind::ByteLit(_)
        | ExprKind::ByteStringLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::CStringLit { .. }
        | ExprKind::SelfValue
        | ExprKind::SelfType
        | ExprKind::PipePlaceholder
        | ExprKind::Continue { .. }
        | ExprKind::OffsetOf { .. }
        | ExprKind::Error => {}
    }
}

/// Recursively walk a block and collect every `par { }` expression
/// reachable from it, paired with the span of the par-block
/// expression itself. The returned span is the locus of the slice-7
/// diagnostic. Nested par blocks (a par inside an outer par's
/// branch) are reported too — each carries its own conflict
/// surface.
fn collect_par_blocks_in_block(block: &Block) -> Vec<(Block, Span)> {
    let mut out = Vec::new();
    for stmt in &block.stmts {
        collect_par_in_stmt(stmt, &mut out);
    }
    if let Some(ref e) = block.final_expr {
        collect_par_in_expr(e, &mut out);
    }
    out
}

fn collect_par_in_stmt(stmt: &Stmt, out: &mut Vec<(Block, Span)>) {
    match &stmt.kind {
        StmtKind::MultiAssign { .. } => unreachable!(
            "StmtKind::MultiAssign is removed by the desugar pass before reaching this phase"
        ),
        StmtKind::Let { value, .. }
        | StmtKind::Assign { value, .. }
        | StmtKind::CompoundAssign { value, .. }
        | StmtKind::Expr(value) => collect_par_in_expr(value, out),
        StmtKind::LetElse {
            value, else_block, ..
        } => {
            collect_par_in_expr(value, out);
            for s in &else_block.stmts {
                collect_par_in_stmt(s, out);
            }
            if let Some(ref e) = else_block.final_expr {
                collect_par_in_expr(e, out);
            }
        }
        StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => {
            for s in &body.stmts {
                collect_par_in_stmt(s, out);
            }
            if let Some(ref e) = body.final_expr {
                collect_par_in_expr(e, out);
            }
        }
        StmtKind::LetUninit { .. } => {}
    }
}

fn collect_par_in_expr(expr: &Expr, out: &mut Vec<(Block, Span)>) {
    match &expr.kind {
        ExprKind::Par(block) => {
            out.push((block.clone(), expr.span));
            // Walk INTO the par-block's branches so nested par blocks
            // are caught too.
            for s in &block.stmts {
                collect_par_in_stmt(s, out);
            }
            if let Some(ref e) = block.final_expr {
                collect_par_in_expr(e, out);
            }
        }
        ExprKind::Block(b)
        | ExprKind::Comptime(b)
        | ExprKind::Unsafe(b)
        | ExprKind::Try(b)
        | ExprKind::Seq(b)
        | ExprKind::LabeledBlock { body: b, .. }
        | ExprKind::Lock { body: b, .. } => {
            for s in &b.stmts {
                collect_par_in_stmt(s, out);
            }
            if let Some(ref e) = b.final_expr {
                collect_par_in_expr(e, out);
            }
        }
        ExprKind::If {
            condition,
            then_block,
            else_branch,
        } => {
            collect_par_in_expr(condition, out);
            for s in &then_block.stmts {
                collect_par_in_stmt(s, out);
            }
            if let Some(ref e) = then_block.final_expr {
                collect_par_in_expr(e, out);
            }
            if let Some(e) = else_branch {
                collect_par_in_expr(e, out);
            }
        }
        ExprKind::IfLet {
            value,
            then_block,
            else_branch,
            ..
        } => {
            collect_par_in_expr(value, out);
            for s in &then_block.stmts {
                collect_par_in_stmt(s, out);
            }
            if let Some(ref e) = then_block.final_expr {
                collect_par_in_expr(e, out);
            }
            if let Some(e) = else_branch {
                collect_par_in_expr(e, out);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            collect_par_in_expr(scrutinee, out);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    collect_par_in_expr(g, out);
                }
                collect_par_in_expr(&arm.body, out);
            }
        }
        ExprKind::While {
            condition, body, ..
        } => {
            collect_par_in_expr(condition, out);
            for s in &body.stmts {
                collect_par_in_stmt(s, out);
            }
            if let Some(ref e) = body.final_expr {
                collect_par_in_expr(e, out);
            }
        }
        ExprKind::WhileLet { value, body, .. } => {
            collect_par_in_expr(value, out);
            for s in &body.stmts {
                collect_par_in_stmt(s, out);
            }
            if let Some(ref e) = body.final_expr {
                collect_par_in_expr(e, out);
            }
        }
        ExprKind::For { iterable, body, .. } => {
            collect_par_in_expr(iterable, out);
            for s in &body.stmts {
                collect_par_in_stmt(s, out);
            }
            if let Some(ref e) = body.final_expr {
                collect_par_in_expr(e, out);
            }
        }
        ExprKind::Loop { body, .. } => {
            for s in &body.stmts {
                collect_par_in_stmt(s, out);
            }
            if let Some(ref e) = body.final_expr {
                collect_par_in_expr(e, out);
            }
        }
        ExprKind::Closure { body, .. } => collect_par_in_expr(body, out),
        ExprKind::Binary { left, right, .. } | ExprKind::Pipe { left, right } => {
            collect_par_in_expr(left, out);
            collect_par_in_expr(right, out);
        }
        ExprKind::NilCoalesce { left, right } => {
            collect_par_in_expr(left, out);
            collect_par_in_expr(right, out);
        }
        ExprKind::Unary { operand, .. } | ExprKind::Question(operand) => {
            collect_par_in_expr(operand, out);
        }
        ExprKind::OptionalChain { object, args, .. } => {
            collect_par_in_expr(object, out);
            if let Some(args) = args {
                for a in args {
                    collect_par_in_expr(&a.value, out);
                }
            }
        }
        ExprKind::Call { callee, args } => {
            collect_par_in_expr(callee, out);
            for a in args {
                collect_par_in_expr(&a.value, out);
            }
        }
        ExprKind::MethodCall { object, args, .. } => {
            collect_par_in_expr(object, out);
            for a in args {
                collect_par_in_expr(&a.value, out);
            }
        }
        ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
            collect_par_in_expr(object, out);
        }
        ExprKind::Index { object, index } => {
            collect_par_in_expr(object, out);
            collect_par_in_expr(index, out);
        }
        ExprKind::Tuple(items) | ExprKind::ArrayLiteral(items) => {
            for e in items {
                collect_par_in_expr(e, out);
            }
        }
        ExprKind::PrefixCollectionLiteral { items, .. } => {
            for e in items {
                collect_par_in_expr(e, out);
            }
        }
        ExprKind::RepeatLiteral { value, count, .. } => {
            collect_par_in_expr(value, out);
            collect_par_in_expr(count, out);
        }
        ExprKind::MapLiteral { entries, .. } => {
            for (k, v) in entries {
                collect_par_in_expr(k, out);
                collect_par_in_expr(v, out);
            }
        }
        ExprKind::StructLiteral { fields, spread, .. } => {
            for f in fields {
                collect_par_in_expr(&f.value, out);
            }
            if let Some(s) = spread {
                collect_par_in_expr(s, out);
            }
        }
        ExprKind::Cast { expr: inner, .. } => collect_par_in_expr(inner, out),
        ExprKind::Range { start, end, .. } => {
            if let Some(s) = start {
                collect_par_in_expr(s, out);
            }
            if let Some(e) = end {
                collect_par_in_expr(e, out);
            }
        }
        ExprKind::Return(Some(inner)) => collect_par_in_expr(inner, out),
        ExprKind::Break {
            value: Some(inner), ..
        } => collect_par_in_expr(inner, out),
        ExprKind::Providers { bindings, body } => {
            for b in bindings {
                collect_par_in_expr(&b.value, out);
            }
            for s in &body.stmts {
                collect_par_in_stmt(s, out);
            }
            if let Some(ref e) = body.final_expr {
                collect_par_in_expr(e, out);
            }
        }
        // A `par { }` cannot be a hole's whole expression — it evaluates to
        // `()` and a hole requires `Display`, so the typechecker rejects
        // `f"{par { .. }}"` before this phase runs. It CAN sit inside one:
        // `f"{ { par { COUNTER = 1; } 5 } }"` types fine, and while that
        // block form was diagnosed normally the hole-wrapped twin escaped
        // the par-conflict check entirely (B-2026-08-30-35). Third instance
        // of the same leaf-list omission, alongside `collect_calls_in_expr`
        // and `walk_expr`.
        ExprKind::InterpolatedStringLit(parts) => {
            for part in parts {
                if let ParsedInterpolationPart::Expr(inner, _) = part {
                    collect_par_in_expr(inner, out);
                }
            }
        }
        // Leaves with no nested expressions.
        ExprKind::Identifier(_)
        | ExprKind::Path { .. }
        | ExprKind::SelfValue
        | ExprKind::SelfType
        | ExprKind::Integer(_, _)
        | ExprKind::Float(_, _)
        | ExprKind::CharLit(_)
        | ExprKind::ByteLit(_)
        | ExprKind::ByteStringLit(_)
        | ExprKind::StringLit(_)
        | ExprKind::CStringLit { .. }
        | ExprKind::Bool(_)
        | ExprKind::Continue { .. }
        | ExprKind::Return(None)
        | ExprKind::Break { value: None, .. }
        | ExprKind::PipePlaceholder
        | ExprKind::OffsetOf { .. }
        | ExprKind::Error => {}
    }
}

/// Walker state for the synthetic-resource pass. Each entry on
/// `shadow` is a name introduced into the current local scope (let
/// binding, parameter, closure binder, for-loop pattern, match arm
/// pattern, if-let / while-let / let-else pattern). `push_shadow` /
/// `pop_shadow` form a stack so block exits restore the prior view.
struct ModBindingSynthWalker<'a> {
    bindings: &'a FxHashMap<Symbol, ModBindingInfo>,
    interner: &'a Interner,
    /// Free-function symbols to treat as effect-carrying when mentioned in
    /// VALUE position (B-2026-08-23-7). Empty on the par-conflict path,
    /// which walks a block for module-binding writes only.
    ///
    /// This walk is reused rather than duplicated because it already has the
    /// two properties the function-value rule needs and a fresh walker would
    /// have to re-earn: a shadow stack covering every binding form (`let`,
    /// match arm, `if`/`while let`, `for`, closure params), and an
    /// EXHAUSTIVE `walk_expr` match with no catch-all — so a new
    /// `ExprKind` is a compile error here rather than a silently unwalked
    /// path that leaks an effect.
    fn_value_refs: &'a FxHashSet<Symbol>,
    shadow: Vec<ShadowEntry>,
    /// Live count per shadowed name: `is_shadowed` scanning the stack
    /// per identifier is quadratic in a long function (B-2026-12-04-75).
    shadow_counts: FxHashMap<String, Vec<Option<Symbol>>>,
    calls: Vec<(Symbol, Span)>,
}

/// One local name in scope, plus — when the name was bound by a `let`
/// whose value was nothing but a mention of an effect-carrying free
/// function — the symbol of that function (B-2026-08-23-11).
///
/// The alias rides the SHADOW STACK rather than a side map because the
/// two need identical scoping, and a flat map would misfire on exactly
/// the case the stack already gets right: an inner `let f = 5` must hide
/// an outer `let f = save`, so alias lookup is innermost-wins
/// (`fn_alias` scans in reverse) while `is_shadowed` stays any-match.
struct ShadowEntry {
    name: String,
    fn_alias: Option<Symbol>,
}

impl<'a> ModBindingSynthWalker<'a> {
    fn new(
        bindings: &'a FxHashMap<Symbol, ModBindingInfo>,
        interner: &'a Interner,
        fn_value_refs: &'a FxHashSet<Symbol>,
    ) -> Self {
        ModBindingSynthWalker {
            bindings,
            interner,
            fn_value_refs,
            shadow: Vec::new(),
            shadow_counts: FxHashMap::default(),
            calls: Vec::new(),
        }
    }

    fn push_shadow(&mut self, name: String) {
        self.shadow_counts
            .entry(name.clone())
            .or_default()
            .push(None);
        self.shadow.push(ShadowEntry {
            name,
            fn_alias: None,
        });
    }

    fn truncate_shadow(&mut self, saved: usize) {
        for e in self.shadow.drain(saved..) {
            if let Some(v) = self.shadow_counts.get_mut(&e.name) {
                v.pop();
                if v.is_empty() {
                    self.shadow_counts.remove(&e.name);
                }
            }
        }
    }

    /// `push_shadow` for a binding that aliases a free function
    /// (`let f = save;`). See [`ShadowEntry::fn_alias`].
    fn push_shadow_fn_alias(&mut self, name: String, target: Symbol) {
        self.shadow_counts
            .entry(name.clone())
            .or_default()
            .push(Some(target));
        self.shadow.push(ShadowEntry {
            name,
            fn_alias: Some(target),
        });
    }

    fn is_shadowed(&self, name: &str) -> bool {
        self.shadow_counts.contains_key(name)
    }

    /// The free function `name` aliases, if the innermost binding of that
    /// name is a function alias. Innermost-wins: an inner `let f = 5`
    /// shadowing an outer `let f = save` must answer `None`, not `save`.
    fn fn_alias(&self, name: &str) -> Option<Symbol> {
        self.shadow_counts
            .get(name)
            .and_then(|v| v.last().copied())
            .flatten()
    }

    /// Non-inserting probe: binding names were interned at
    /// `collect_module_let_mut_bindings`, so an unknown name proves a
    /// miss.
    fn let_mut_binding(&self, name: &str) -> Option<&'a ModBindingInfo> {
        self.interner.get(name).and_then(|s| self.bindings.get(&s))
    }

    fn record_read(&mut self, name: &str, span: &Span) {
        self.record_modbind_read(name, span);
        self.record_fn_value_ref(name, span);
    }

    /// The module-binding half of [`Self::record_read`], without the
    /// function-as-value half. Used for the callee of a direct call: calling
    /// a fn-typed module binding still READS that binding, but naming a
    /// function in order to call it is not a use of it as a value — the
    /// ordinary call graph already carries that edge.
    fn record_modbind_read(&mut self, name: &str, span: &Span) {
        if self.is_shadowed(name) {
            return;
        }
        if let Some(info) = self.let_mut_binding(name) {
            self.calls.push((info.read_key, *span));
        }
    }

    /// Attribute a use of a function ALIAS, returning whether `name` was
    /// one (B-2026-08-23-11).
    ///
    /// EVERY mention of an alias attributes, including the callee of a
    /// direct call — `f(1)` performs `save`'s effects, and so does any
    /// other use, because a function value that leaves this binding
    /// (returned, passed on, stored, captured) may be called anywhere.
    /// The single site that does NOT attribute is the alias's own binding
    /// `let f = save;`, which is what buys the precision: a function value
    /// that is bound and never mentioned again is never called, so it
    /// contributes nothing.
    ///
    /// That asymmetry is the whole fix, and it is why no escape analysis
    /// is needed: "used at all, other than being bound" is already a
    /// sound over-approximation of "escapes or is called", and the walker
    /// visits every mention.
    fn record_fn_alias_use(&mut self, name: &str, span: &Span) -> bool {
        match self.fn_alias(name) {
            Some(target) => {
                self.calls.push((target, *span));
                true
            }
            None => false,
        }
    }

    /// The free-function symbol a `let` VALUE names outright, if it names
    /// one: a bare identifier or single-segment path that resolves to an
    /// effect-carrying free function and is not locally shadowed.
    ///
    /// Deliberately narrow — only a naked mention qualifies. `let f = if c
    /// { save } else { other };` is not an alias and keeps the
    /// attribute-at-mention behaviour, because the binding then stands for
    /// more than one function and this walker does not track sets.
    fn let_value_fn_target<'e>(&self, value: &'e Expr) -> Option<(&'e str, Symbol)> {
        if self.fn_value_refs.is_empty() {
            return None;
        }
        let name = match &value.kind {
            ExprKind::Identifier(n) => n.as_str(),
            ExprKind::Path { segments, .. } if segments.len() == 1 => segments[0].as_str(),
            _ => return None,
        };
        // A locally-shadowed name is not the free function, and an alias
        // of an alias is not tracked — both fall through to the mention
        // rule, which attributes. Sound in the safe direction.
        if self.is_shadowed(name) {
            return None;
        }
        self.interner
            .get(name)
            .filter(|s| self.fn_value_refs.contains(s))
            .map(|s| (name, s))
    }

    /// A mention of a free function in value position contributes that
    /// function's effects to the enclosing function (B-2026-08-23-7).
    ///
    /// Deliberately an OVER-approximation: `let f = save;` attributes
    /// `save`'s effects even if `f` is never called. That direction is the
    /// safe one — declaring an effect a function does not perform is
    /// accepted (verified: a `pub fn` declaring an unperformed
    /// `writes(UserDB)` passes), so the cost of a spurious attribution is an
    /// annotation, while the cost of a missing one is a public function
    /// silently performing an undeclared effect. Precise tracking would need
    /// the effect row on `Type::Function` that design.md § First-Class
    /// Functions describes and the type system does not yet carry.
    ///
    /// Shadowing is what makes this safe to do by name: `is_shadowed` has
    /// already rejected identifiers bound locally, so a `let save = 5` in
    /// scope does not masquerade as the function.
    ///
    /// A direct call's callee does NOT reach here — `walk_callee` routes it
    /// past this — because naming a function in order to call it is not a
    /// use of it as a value, and the ordinary call graph already holds that
    /// edge. See `walk_callee` for what recording it cost.
    fn record_fn_value_ref(&mut self, name: &str, span: &Span) {
        if self.fn_value_refs.is_empty() {
            return;
        }
        // An ALIAS use attributes the function it aliases
        // (B-2026-08-23-11). Checked before `is_shadowed`, because an
        // alias IS a local binding and would otherwise be rejected by it.
        if self.record_fn_alias_use(name, span) {
            return;
        }
        // Guarded HERE, not only in the caller: `record_modbind_read` holds
        // its own copy of this check, so a shared guard in `record_read`
        // would leave this half unprotected the moment the two are called
        // separately — which `walk_callee` now does.
        if self.is_shadowed(name) {
            return;
        }
        if let Some(sym) = self.interner.get(name) {
            if self.fn_value_refs.contains(&sym) {
                self.calls.push((sym, *span));
            }
        }
    }

    fn record_write(&mut self, name: &str, span: &Span) {
        if self.is_shadowed(name) {
            return;
        }
        if let Some(info) = self.let_mut_binding(name) {
            self.calls.push((info.write_key, *span));
        }
    }

    fn walk_block(&mut self, block: &Block) {
        let saved = self.shadow.len();
        for stmt in &block.stmts {
            self.walk_stmt(stmt);
        }
        if let Some(ref e) = block.final_expr {
            self.walk_expr(e);
        }
        self.truncate_shadow(saved);
    }

    fn walk_stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::MultiAssign { .. } => unreachable!(
                "StmtKind::MultiAssign is removed by the desugar pass before reaching this phase"
            ),
            StmtKind::Let { pattern, value, .. } => {
                // `let f = save;` binds an ALIAS and attributes NOTHING
                // (B-2026-08-23-11) — walking the value would record the
                // mention, which is the over-approximation being retired.
                // Every later use of `f` attributes; only the bind does not.
                if let PatternKind::Binding(bound) = &pattern.kind {
                    if let Some((name, target)) = self.let_value_fn_target(value) {
                        // Only the function-as-value half is skipped. The
                        // module-binding half still fires, so the skip is
                        // lossless by construction rather than by relying on
                        // a free fn and a module `let mut` never colliding.
                        let name = name.to_string();
                        self.record_modbind_read(&name, &value.span);
                        self.push_shadow_fn_alias(bound.clone(), target);
                        return;
                    }
                }
                self.walk_expr(value);
                for name in pattern.binding_names() {
                    self.push_shadow(name);
                }
            }
            StmtKind::LetUninit { name, .. } => {
                self.push_shadow(name.clone());
            }
            StmtKind::LetElse {
                pattern,
                value,
                else_block,
                ..
            } => {
                self.walk_expr(value);
                // Else block runs without the binding in scope.
                self.walk_block(else_block);
                for name in pattern.binding_names() {
                    self.push_shadow(name);
                }
            }
            StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => {
                self.walk_block(body);
            }
            StmtKind::Assign { target, value } => {
                self.walk_assign_target(target);
                self.walk_expr(value);
            }
            StmtKind::CompoundAssign { target, value, .. } => {
                self.walk_compound_target(target);
                self.walk_expr(value);
            }
            StmtKind::Expr(e) => self.walk_expr(e),
        }
    }

    /// Pure-write target. A bare identifier `X = …` writes the
    /// binding (no read); compound targets (`x.y = …`, `x[i] = …`)
    /// recurse normally so any nested identifier reads still count.
    fn walk_assign_target(&mut self, target: &Expr) {
        if let ExprKind::Identifier(name) = &target.kind {
            self.record_write(name, &target.span);
        } else {
            self.walk_expr(target);
        }
    }

    /// Read-and-write target. `X += …` reads the binding before
    /// adding (load+store at codegen), so the spec contributes both
    /// `reads(X_resource)` and `writes(X_resource)`.
    fn walk_compound_target(&mut self, target: &Expr) {
        if let ExprKind::Identifier(name) = &target.kind {
            self.record_read(name, &target.span);
            self.record_write(name, &target.span);
        } else {
            self.walk_expr(target);
        }
    }

    /// The callee of a direct call `f(x)`. A bare name here is being CALLED,
    /// not used as a value, so it takes the module-binding read but not a
    /// function-as-value edge (B-2026-08-23-7).
    ///
    /// Skipping it is a correctness no-op — `collect_calls_in_expr` already
    /// records the same edge, and `infer_function_effects` deduped the
    /// duplicate — but not a performance one: recording it made every direct
    /// call in the program emit a second, redundant graph edge, roughly
    /// doubling the call graph. That cost 15–47% of effectcheck time on
    /// call-graph-heavy programs, which is what these benchmarks are.
    ///
    /// Anything that is not a bare name (`(h.f)(x)`, `v[0](x)`) walks
    /// normally: its inner identifiers ARE value uses.
    fn walk_callee(&mut self, callee: &Expr) {
        match &callee.kind {
            ExprKind::Identifier(name) => {
                // An alias in callee position is the ONE use that is a
                // genuine call rather than an escape, and it is exactly as
                // effectful (B-2026-08-23-11). Recorded here because
                // `walk_callee` deliberately bypasses `record_fn_value_ref`.
                self.record_fn_alias_use(name, &callee.span);
                self.record_modbind_read(name, &callee.span)
            }
            ExprKind::Path { segments, .. } if segments.len() == 1 => {
                self.record_fn_alias_use(&segments[0], &callee.span);
                self.record_modbind_read(&segments[0], &callee.span)
            }
            _ => self.walk_expr(callee),
        }
    }

    fn walk_expr(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::Identifier(name) => {
                self.record_read(name, &expr.span);
            }
            ExprKind::Path { segments, .. } => {
                // A bare single-segment path can also reference a
                // module binding (less common — usually parses as
                // Identifier). Multi-segment paths address something
                // qualified and are not a bare module-binding read.
                if segments.len() == 1 {
                    self.record_read(&segments[0], &expr.span);
                }
            }
            ExprKind::Binary { left, right, .. } | ExprKind::Pipe { left, right } => {
                self.walk_expr(left);
                self.walk_expr(right);
            }
            ExprKind::NilCoalesce { left, right } => {
                self.walk_expr(left);
                self.walk_expr(right);
            }
            ExprKind::Unary { operand, .. } => self.walk_expr(operand),
            ExprKind::Question(inner) => self.walk_expr(inner),
            ExprKind::OptionalChain { object, args, .. } => {
                self.walk_expr(object);
                if let Some(args) = args {
                    for a in args {
                        self.walk_expr(&a.value);
                    }
                }
            }
            ExprKind::Call { callee, args } => {
                self.walk_callee(callee);
                for a in args {
                    self.walk_expr(&a.value);
                }
            }
            ExprKind::MethodCall { object, args, .. } => {
                self.walk_expr(object);
                for a in args {
                    self.walk_expr(&a.value);
                }
            }
            ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
                self.walk_expr(object);
            }
            ExprKind::Index { object, index } => {
                self.walk_expr(object);
                self.walk_expr(index);
            }
            ExprKind::Block(b) | ExprKind::Comptime(b) => self.walk_block(b),
            ExprKind::If {
                condition,
                then_block,
                else_branch,
            } => {
                self.walk_expr(condition);
                self.walk_block(then_block);
                if let Some(e) = else_branch {
                    self.walk_expr(e);
                }
            }
            ExprKind::IfLet {
                pattern,
                value,
                then_block,
                else_branch,
            } => {
                self.walk_expr(value);
                let saved = self.shadow.len();
                for n in pattern.binding_names() {
                    self.push_shadow(n);
                }
                self.walk_block(then_block);
                self.truncate_shadow(saved);
                if let Some(e) = else_branch {
                    self.walk_expr(e);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                self.walk_expr(scrutinee);
                for arm in arms {
                    let saved = self.shadow.len();
                    for n in arm.pattern.binding_names() {
                        self.push_shadow(n);
                    }
                    if let Some(g) = &arm.guard {
                        self.walk_expr(g);
                    }
                    self.walk_expr(&arm.body);
                    self.truncate_shadow(saved);
                }
            }
            ExprKind::While {
                condition, body, ..
            } => {
                self.walk_expr(condition);
                self.walk_block(body);
            }
            ExprKind::WhileLet {
                pattern,
                value,
                body,
                ..
            } => {
                self.walk_expr(value);
                let saved = self.shadow.len();
                for n in pattern.binding_names() {
                    self.push_shadow(n);
                }
                self.walk_block(body);
                self.truncate_shadow(saved);
            }
            ExprKind::For {
                pattern,
                iterable,
                body,
                ..
            } => {
                self.walk_expr(iterable);
                let saved = self.shadow.len();
                for n in pattern.binding_names() {
                    self.push_shadow(n);
                }
                self.walk_block(body);
                self.truncate_shadow(saved);
            }
            ExprKind::Loop { body, .. }
            | ExprKind::Unsafe(body)
            | ExprKind::Try(body)
            | ExprKind::Seq(body)
            | ExprKind::Par(body)
            | ExprKind::LabeledBlock { body, .. } => {
                self.walk_block(body);
            }
            ExprKind::Lock { body, .. } => {
                self.walk_block(body);
            }
            ExprKind::Closure { params, body, .. } => {
                let saved = self.shadow.len();
                for p in params {
                    for n in p.pattern.binding_names() {
                        self.push_shadow(n);
                    }
                }
                self.walk_expr(body);
                self.truncate_shadow(saved);
            }
            ExprKind::Return(Some(inner)) => self.walk_expr(inner),
            ExprKind::Break {
                value: Some(inner), ..
            } => self.walk_expr(inner),
            ExprKind::Tuple(items) | ExprKind::ArrayLiteral(items) => {
                for e in items {
                    self.walk_expr(e);
                }
            }
            ExprKind::PrefixCollectionLiteral { items, .. } => {
                for e in items {
                    self.walk_expr(e);
                }
            }
            ExprKind::RepeatLiteral { value, count, .. } => {
                self.walk_expr(value);
                self.walk_expr(count);
            }
            ExprKind::MapLiteral { entries, .. } => {
                for (k, v) in entries {
                    self.walk_expr(k);
                    self.walk_expr(v);
                }
            }
            ExprKind::StructLiteral { fields, spread, .. } => {
                for f in fields {
                    self.walk_expr(&f.value);
                }
                if let Some(s) = spread {
                    self.walk_expr(s);
                }
            }
            ExprKind::Cast { expr: inner, .. } => self.walk_expr(inner),
            ExprKind::Range { start, end, .. } => {
                if let Some(s) = start {
                    self.walk_expr(s);
                }
                if let Some(e) = end {
                    self.walk_expr(e);
                }
            }
            ExprKind::Providers { bindings, body } => {
                for b in bindings {
                    self.walk_expr(&b.value);
                }
                self.walk_block(body);
            }
            // An f-string hole holds a real sub-expression, so a module
            // binding named inside one is a genuine read of it. Measured:
            // `fn f() -> i64 { COUNTER }` attributed `reads(COUNTER_resource)`
            // while `fn f() -> String { f"{COUNTER}" }` — the same
            // tail-position read of the same binding — attributed nothing
            // (B-2026-08-30-35). Sibling of the identical omission in
            // `collect_calls_in_expr`; both walkers had the literal in their
            // leaf list.
            ExprKind::InterpolatedStringLit(parts) => {
                for part in parts {
                    if let ParsedInterpolationPart::Expr(inner, _) = part {
                        self.walk_expr(inner);
                    }
                }
            }
            // Leaves with no nested expressions.
            ExprKind::SelfValue
            | ExprKind::SelfType
            | ExprKind::Integer(_, _)
            | ExprKind::Float(_, _)
            | ExprKind::CharLit(_)
            | ExprKind::ByteLit(_)
            | ExprKind::ByteStringLit(_)
            | ExprKind::StringLit(_)
            | ExprKind::CStringLit { .. }
            | ExprKind::Bool(_)
            | ExprKind::Continue { .. }
            | ExprKind::Return(None)
            | ExprKind::Break { value: None, .. }
            | ExprKind::PipePlaceholder
            | ExprKind::OffsetOf { .. }
            | ExprKind::Error => {}
        }
    }
}

/// The initializer closure of a `LazyLock.new(|| ...)` call expression, or
/// `None` for any other expression. Mirrors codegen's
/// `module_bindings::lazy_init_closure_of` — the two recognizers must agree
/// on what counts as a `LazyLock` construction, or the effects attributed
/// would not match the closure actually compiled in.
fn lazy_lock_init_closure(e: &Expr) -> Option<&Expr> {
    let ExprKind::Call { callee, args } = &e.kind else {
        return None;
    };
    let ExprKind::Path { segments, .. } = &callee.kind else {
        return None;
    };
    if segments.len() != 2 || segments[0] != "LazyLock" || segments[1] != "new" {
        return None;
    }
    args.first().map(|a| &a.value)
}
