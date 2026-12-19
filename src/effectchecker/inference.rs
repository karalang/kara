//! Effect inference: walk each user-defined function body, gather
//! its set of effects via callee-effect propagation, and seed
//! `inferred_effects`. Driven by `infer_effects` (Phase B) and
//! `infer_private_trait_ceilings` (private-trait ceiling refinement).
//!
//! Houses the call-graph walk (`build_call_graph`), the per-function
//! fixpoint (`infer_function_effects`), the callee-effect lookup
//! (`get_callee_effects`), and the three-way body walker that
//! collects each call site (`collect_calls_in_block`,
//! `collect_calls_in_stmt`, `collect_calls_in_expr`) with its
//! resolved callee name + sub-bounds. The two polymorphism predicates
//! (`is_polymorphic_callee`, `is_user_function`) classify each edge.
//!
//! Lives in a sibling `impl<'a> super::EffectChecker<'a>` block.

use rustc_hash::{FxHashMap, FxHashSet};

use crate::ast::*;
use crate::intern::Symbol;
use crate::resolver::SpanKey;
use crate::token::Span;

use super::elem_impls::{self, ElemTrait, Family, ImplReach, Scope, TypeImpls};
use super::{
    tarjan_scc, BoundEvent, DeclaredEffects, Effect, EffectError, EffectErrorKind, EffectOrigin,
    EffectSet, TracedEffect, TraitImpls,
};

/// Which edge kinds `build_call_graph_with` puts in the graph.
///
/// The distinction only matters for a consumer that makes a claim about
/// CALLS specifically; everything that reasons about effect propagation
/// wants both, because a function mentioned as a value contributes its
/// effects exactly as a called one does (B-2026-08-23-7).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EdgeKinds {
    /// Call edges plus function-as-value mention edges — the graph effect
    /// inference runs on.
    CallsAndValueRefs,
    /// Call edges only.
    CallsOnly,
}

/// E0412 predicate: does this declared `with` clause mention `resource`
/// under some verb while omitting `writes(resource)`? Returns the
/// `/`-joined verb names that do mention it (for the diagnostic text),
/// or `None` when there is no contradiction. Clauses containing groups,
/// `with _`, or effect variables are skipped conservatively — any of
/// those could expand to `writes(resource)` after resolution, so no
/// definition-site contradiction can be proven.
fn clause_verbs_on_resource_without_writes(
    effects: Option<&EffectList>,
    resource: &str,
) -> Option<String> {
    let effects = effects?;
    let mut mentioned: Vec<&'static str> = Vec::new();
    for item in &effects.items {
        match item {
            EffectItem::Verb(v) => {
                if !v.resources.iter().any(|r| r.path.join(".") == resource) {
                    continue;
                }
                match v.kind {
                    EffectVerbKind::Writes => return None,
                    EffectVerbKind::Reads => mentioned.push("reads"),
                    EffectVerbKind::Sends => mentioned.push("sends"),
                    EffectVerbKind::Receives => mentioned.push("receives"),
                    EffectVerbKind::Allocates => mentioned.push("allocates"),
                    // Execution verbs / panics / user-defined verbs
                    // don't promise a read-only resource contract —
                    // mentioning the resource through them isn't the
                    // contradiction this check targets.
                    _ => {}
                }
            }
            EffectItem::Group(_) | EffectItem::Polymorphic | EffectItem::Variable(_) => {
                return None;
            }
        }
    }
    if mentioned.is_empty() {
        None
    } else {
        mentioned.dedup();
        Some(mentioned.join("/"))
    }
}

/// The effect sets a callee contributes, borrowed from the checker's
/// tables — see [`super::EffectChecker::callee_effect_sets`]. `Two` is
/// the `PolymorphicWithFixed` union: iteration yields the first set in
/// full, then the second set filtered by membership in the first (the
/// same deduped union the old `HashSet`-collecting lookup built, minus
/// the allocations).
pub(crate) enum CalleeEffectSets<'a> {
    None,
    One(&'a EffectSet),
    Two(&'a EffectSet, &'a EffectSet),
}

pub(crate) struct CalleeEffectIter<'a> {
    first: std::slice::Iter<'a, super::TracedEffect>,
    /// `(filter_set, iter)` — yield only effects absent from `filter_set`.
    second: Option<(&'a EffectSet, std::slice::Iter<'a, super::TracedEffect>)>,
}

impl<'a> CalleeEffectSets<'a> {
    pub(crate) fn iter(&self) -> CalleeEffectIter<'a> {
        match self {
            CalleeEffectSets::None => CalleeEffectIter {
                first: [].iter(),
                second: None,
            },
            CalleeEffectSets::One(set) => CalleeEffectIter {
                first: set.effects.iter(),
                second: None,
            },
            CalleeEffectSets::Two(first, second) => CalleeEffectIter {
                first: first.effects.iter(),
                second: Some((first, second.effects.iter())),
            },
        }
    }
}

impl<'a> Iterator for CalleeEffectIter<'a> {
    type Item = &'a Effect;

    fn next(&mut self) -> Option<&'a Effect> {
        if let Some(te) = self.first.next() {
            return Some(&te.effect);
        }
        if let Some((filter_set, iter)) = &mut self.second {
            for te in iter.by_ref() {
                if !filter_set.contains(&te.effect) {
                    return Some(&te.effect);
                }
            }
        }
        None
    }
}

impl<'a> super::EffectChecker<'a> {
    /// Seed `inferred_effects` for the synthetic `Resource.method` keys
    /// produced by `R.method(...)` call sites. For each
    /// `effect resource R: Trait` declaration, walk `Trait`'s methods
    /// and contribute the verb implied by the method's receiver mode:
    /// `mut ref self` / owned `self` → `writes(R)`, `ref self` →
    /// `reads(R)` — unioned with the method's declared effect ceiling
    /// (the parsed `declared_effects["Trait.method"]` entry, so groups
    /// arrive expanded and the trait-level ceiling fallback applies),
    /// so a clause like `with reads(Cfg) writes(Log)` contributes its
    /// `writes(Log)` to every `Cfg.get(...)` caller rather than being
    /// silently dropped. Polymorphic remainders (`with _`, effect
    /// variables) contribute nothing — same conservative skip as the
    /// E0412 predicate. Must run after `collect_declared_effects`.
    /// Methods with no `self` receiver are skipped — those
    /// are associated functions and don't go through the per-task
    /// provider stack at runtime, so they carry no inherent resource
    /// verb. Supertrait methods are intentionally not walked here; the
    /// typechecker handles dispatch through supertraits but the bug
    /// repro that motivated this seed (and the v1 surface) only
    /// exercises the direct provider trait.
    pub(crate) fn seed_resource_trait_dispatch_effects(&mut self, builtin_span: &Span) {
        // Collect the per-trait method facts once so each resource that
        // names that trait can reuse the lookup. Alongside the receiver
        // mode (which decides the seeded verb), carry the declared
        // `with` clause plus the trait/receiver spans so the E0412
        // contradiction check below can fire at the definition site
        // with a machine-applicable receiver rewrite.
        struct SeedMethod {
            trait_name: String,
            name: String,
            self_param: SelfParam,
            self_is_own: bool,
            self_span: Option<Span>,
            span: Span,
            effects: Option<EffectList>,
        }
        let mut trait_methods: FxHashMap<String, Vec<SeedMethod>> = FxHashMap::default();
        // Copy the `&'a Program` out of `self` so the walk below can
        // push onto `self.errors` without holding a `&self` borrow.
        let program = self.program;
        for item in &program.items {
            let t = match item {
                Item::TraitDef(t) => t,
                _ => continue,
            };
            for ti in &t.items {
                let m = match ti {
                    TraitItem::Method(m) => m,
                    TraitItem::AssocType(_) => continue,
                };
                if let Some(ref sp) = m.self_param {
                    trait_methods
                        .entry(t.name.clone())
                        .or_default()
                        .push(SeedMethod {
                            trait_name: t.name.clone(),
                            name: m.name.clone(),
                            self_param: sp.clone(),
                            self_is_own: m.self_is_own,
                            self_span: m.self_span,
                            span: m.span,
                            effects: m.effects.clone(),
                        });
                }
            }
        }

        for item in &program.items {
            let r = match item {
                Item::EffectResource(r) => r,
                _ => continue,
            };
            // The UNION of every declared bound's methods (design.md:7216 —
            // a provider must implement all of them, so every one of their
            // methods is reachable as `R.method(...)`). One bound is the
            // common case and iterates once; a bare resource iterates zero
            // times. B-2026-08-19-3.
            for m in r
                .provider_bounds
                .iter()
                .filter_map(|b| trait_methods.get(&b.name))
                .flatten()
            {
                // Core semantics §14.2: a bare `self` borrows the provider
                // shared (D5), so it reads `R`, also on a path that has not
                // rewritten bare parameters as borrows (`karac query`,
                // B-2026-10-30-15); `mut ref self` writes it. An `own self`
                // method cannot be called through a resource, and is
                // charged `writes(R)`, the stronger verb.
                let verb = match m.self_param {
                    SelfParam::Ref => EffectVerbKind::Reads,
                    SelfParam::Owned if !m.self_is_own && crate::d5_params::on() => {
                        EffectVerbKind::Reads
                    }
                    SelfParam::MutRef | SelfParam::Owned => EffectVerbKind::Writes,
                };
                // E0412: the receiver seeds `writes(R)` on every
                // `R.method(...)` call site, but the method's declared
                // `with` clause promises a non-writes contract on R.
                // The declaration can never hold — flag the definition
                // (the root cause) instead of letting each caller trip
                // over E0400 with no path back here.
                if verb == EffectVerbKind::Writes {
                    if let Some(declared) =
                        clause_verbs_on_resource_without_writes(m.effects.as_ref(), &r.name)
                    {
                        let receiver = match m.self_param {
                            SelfParam::Owned => "own self",
                            SelfParam::MutRef => "mut ref self",
                            SelfParam::Ref => unreachable!("ref self seeds reads"),
                        };
                        let span = m.self_span.unwrap_or(m.span);
                        self.errors.push(EffectError {
                            message: format!(
                                "trait method '{}.{}' declares {}({}) but its `{}` \
                                 receiver makes every '{}.{}' call infer writes({}); \
                                 change the receiver to `self`, which borrows, or declare writes({})",
                                m.trait_name,
                                m.name,
                                declared,
                                r.name,
                                receiver,
                                r.name,
                                m.name,
                                r.name,
                                r.name,
                            ),
                            span,
                            kind: EffectErrorKind::ResourceReceiverContradiction,
                            subtype_trace: None,
                            replacement: Some(Box::new(crate::resolver::TextEdit {
                                offset: span.offset,
                                length: span.length,
                                replacement: "ref self".to_string(),
                            })),
                            undeclared: None,
                            help: None,
                        });
                    }
                }
                let key = self.interner.dotted_str(&r.name, &m.name);
                let mut set = EffectSet::new();
                set.add(
                    Effect {
                        verb,
                        resource: r.name.clone(),
                    },
                    EffectOrigin::Direct(*builtin_span),
                );
                // Union the method's declared effect ceiling: a dispatch
                // call site inherits everything the clause declares
                // (e.g. `writes(Log)` on `Cfg.get`), not just the
                // receiver-implied verb on R. The verb-on-R floor above
                // stays receiver-derived; E0412 already rejects
                // clause-vs-receiver contradictions on R, and union
                // dedupes the agreeing case. A `Polymorphic` ceiling
                // (`with _` / effect variable) contributes nothing —
                // the same conservative skip as the E0412 predicate.
                match self
                    .declared_effects
                    .get(&self.interner.dotted_str(&m.trait_name, &m.name))
                {
                    Some(DeclaredEffects::Explicit(declared))
                    | Some(DeclaredEffects::PolymorphicWithFixed(declared)) => {
                        for te in &declared.effects {
                            set.add(te.effect.clone(), te.origin.clone());
                        }
                    }
                    Some(DeclaredEffects::Polymorphic) | Some(DeclaredEffects::None) | None => {}
                }
                self.inferred_effects.insert(key, set);
            }
        }
    }

    // ── Phase B: Inference ──────────────────────────────────────

    /// What the body of each function with an explicit clause performs,
    /// apart from the clause its set was seeded from: one more pass of the
    /// body from an empty set, every callee's set being final. The set
    /// callers read is left as the fixed point made it (B-2026-12-04-5).
    pub(crate) fn compute_body_effects(&mut self) {
        let mut seeded: Vec<Symbol> = self
            .declared_effects
            .iter()
            .filter(|(_, d)| matches!(d, DeclaredEffects::Explicit(_)))
            .map(|(&k, _)| k)
            .filter(|k| self.function_bodies.contains_key(k) || self.method_bodies.contains_key(k))
            .collect();
        seeded.sort_by_key(|k| self.interner.resolve(*k).to_string());
        for sym in seeded {
            let Some(f) = self
                .function_bodies
                .get(&sym)
                .cloned()
                .or_else(|| self.method_bodies.get(&sym).cloned())
            else {
                continue;
            };
            let saved = self.inferred_effects.remove(&sym);
            let saved_roots = self.inferred_value_roots.remove(&sym);
            let was_poly = self.calls_polymorphic.contains(&sym);
            self.infer_function_effects(sym, &f.body);
            if let Some(body) = self.inferred_effects.remove(&sym) {
                self.body_effects.insert(sym, body);
            }
            match saved {
                Some(set) => self.inferred_effects.insert(sym, set),
                None => self.inferred_effects.remove(&sym),
            };
            match saved_roots {
                Some(r) => self.inferred_value_roots.insert(sym, r),
                None => self.inferred_value_roots.remove(&sym),
            };
            if !was_poly {
                self.calls_polymorphic.remove(&sym);
            }
        }
    }

    pub(crate) fn infer_effects(&mut self) {
        // Initialize all functions with empty effect sets (except externs, already done)
        for name in self.function_bodies.keys().copied().collect::<Vec<_>>() {
            self.inferred_effects.entry(name).or_default();
        }
        for name in self.method_bodies.keys().copied().collect::<Vec<_>>() {
            self.inferred_effects.entry(name).or_default();
        }

        // Build the call graph and decompose into SCCs (Tarjan's algorithm).
        // tarjan_scc returns SCCs in reverse topological order — leaves first,
        // roots last — so processing them in order propagates callee effects
        // into callers before callers are processed.
        let call_graph = self.build_call_graph();
        let all_fn_names: FxHashSet<Symbol> = self
            .function_bodies
            .keys()
            .chain(self.method_bodies.keys())
            .copied()
            .collect();
        let sccs = tarjan_scc(&all_fn_names, &call_graph, &self.interner);
        self.fixpoint_chains.clear();

        for scc in &sccs {
            if scc.len() == 1 {
                // Non-recursive: one pass is sufficient because all callees
                // (in earlier SCCs) are already fully resolved. A function
                // that calls itself converges in that pass too, since the
                // self-call adds only what it already has.
                let name = scc[0];
                let body = self
                    .function_bodies
                    .get(&name)
                    .cloned()
                    .or_else(|| self.method_bodies.get(&name).cloned());
                let calls_itself = call_graph
                    .get(&name)
                    .is_some_and(|edges| edges.iter().any(|&(callee, _)| callee == name));
                let before = self.fixpoint_len(name, calls_itself);
                if let Some(f) = body {
                    self.infer_function_effects(name, &f.body);
                }
                self.record_fixpoint_step(name, scc, before);
            } else {
                // Mutually-recursive SCC: iterate until convergence.
                // Effects are monotone, so at most |SCC| passes are needed
                // (each pass can propagate effects one hop around the cycle).
                for _ in 0..=scc.len() {
                    let mut changed = false;
                    for &name in scc {
                        let body = self
                            .function_bodies
                            .get(&name)
                            .cloned()
                            .or_else(|| self.method_bodies.get(&name).cloned());
                        let before = self.fixpoint_len(name, true);
                        if let Some(f) = body {
                            if self.infer_function_effects(name, &f.body) {
                                changed = true;
                            }
                        }
                        self.record_fixpoint_step(name, scc, before);
                    }
                    if !changed {
                        break;
                    }
                }
            }
        }
    }

    /// The size of `name`'s set before a pass of the fixed point, when its
    /// chain is recorded: it is in a recursive group (`recursive`).
    fn fixpoint_len(&self, name: Symbol, recursive: bool) -> Option<usize> {
        recursive.then(|| {
            self.inferred_effects
                .get(&name)
                .map_or(0, |s| s.effects.len())
        })
    }

    /// Record what one pass added to `name`'s set, as one step of the chain
    /// `karac explain` shows (design.md §12 Recursion and fixpoints;
    /// B-2026-11-24-46). A pass that adds nothing is no step: the chain is
    /// strictly increasing. `EffectSet::add` only appends, so the atoms a
    /// pass added are the set's tail.
    fn record_fixpoint_step(&mut self, name: Symbol, group: &[Symbol], before: Option<usize>) {
        let Some(before) = before else {
            return;
        };
        let added: Vec<TracedEffect> = self
            .inferred_effects
            .get(&name)
            .map(|s| s.effects[before.min(s.effects.len())..].to_vec())
            .unwrap_or_default();
        let entry = self
            .fixpoint_chains
            .entry(name)
            .or_insert_with(|| (group.to_vec(), Vec::new()));
        if !added.is_empty() {
            entry.1.push(added);
        }
    }

    /// After the SCC inference pass, update `declared_effects` for private trait
    /// methods that have no explicit ceiling to the union of all impl inferred
    /// effects.  This makes the formal ceiling correct (spec compliance) and lets
    /// `verify_impl_trait_ceilings` use a real set instead of skipping with `None`.
    ///
    /// Public traits and methods that already carry an explicit `with` clause are
    /// left untouched — their declared ceilings are authoritative.
    pub(crate) fn infer_private_trait_ceilings(&mut self) {
        // Build (trait_name, method_name) → [impl_type_name] from all impl blocks.
        let mut trait_impl_types: FxHashMap<(Symbol, Symbol), Vec<Symbol>> = FxHashMap::default();
        for item in &self.program.items {
            let imp = match item {
                Item::ImplBlock(i) => i,
                _ => continue,
            };
            let trait_name = match &imp.trait_name {
                Some(p) => p.segments.last().cloned().unwrap_or_default(),
                None => continue,
            };
            let type_name = match &imp.target_type.kind {
                TypeKind::Path(p) => p.segments.last().cloned().unwrap_or_default(),
                _ => continue,
            };
            for impl_item in &imp.items {
                let method = match impl_item {
                    ImplItem::Method(m) => m,
                    ImplItem::AssocType(_) => continue,
                };
                trait_impl_types
                    .entry((
                        self.interner.intern(&trait_name),
                        self.interner.intern(&method.name),
                    ))
                    .or_default()
                    .push(self.impl_method_key(&type_name, &method.name, Some(&trait_name)));
            }
        }

        // For each private trait method with no explicit ceiling, union impl effects.
        let items: &[Item] = &self.program.items;
        for item in items {
            let t = match item {
                Item::TraitDef(t) => t,
                _ => continue,
            };
            if t.is_pub {
                continue; // Public traits always use declared ceilings.
            }
            for trait_item in &t.items {
                let m = match trait_item {
                    TraitItem::Method(m) => m,
                    TraitItem::AssocType(_) => continue,
                };
                let trait_key = self.interner.dotted_str(&t.name, &m.name);
                // Only infer for methods with no explicit ceiling (None).
                if !matches!(
                    self.declared_effects.get(&trait_key),
                    Some(DeclaredEffects::None) | None
                ) {
                    continue;
                }
                let impl_types = trait_impl_types
                    .get(&(self.interner.intern(&t.name), self.interner.intern(&m.name)))
                    .cloned()
                    .unwrap_or_default();
                let mut ceiling = EffectSet::new();
                for &impl_key in &impl_types {
                    if let Some(impl_set) = self.inferred_effects.get(&impl_key) {
                        for te in &impl_set.effects {
                            if !ceiling.contains(&te.effect) {
                                ceiling.add(te.effect.clone(), te.origin.clone());
                            }
                        }
                    }
                }
                if !ceiling.is_empty() {
                    self.declared_effects
                        .insert(trait_key, DeclaredEffects::Explicit(ceiling));
                }
            }
        }
    }

    /// Build a call graph restricted to user-defined functions and methods.
    /// Edges to builtins and external callees are omitted since they have no
    /// bodies to infer from (their effects are seeded directly into
    /// `inferred_effects` during initialization).
    pub(crate) fn build_call_graph(&self) -> FxHashMap<Symbol, Vec<(Symbol, Span)>> {
        self.build_call_graph_with(EdgeKinds::CallsAndValueRefs)
    }

    /// The same graph with the function-as-value edges (B-2026-08-23-7) left
    /// out, so every remaining edge is a genuine call.
    ///
    /// Effect inference wants both edge kinds — a mentioned function's
    /// effects propagate exactly as a called one's do, which is the whole
    /// point of -7 — so `build_call_graph` is the right graph for every
    /// consumer that asks "whose effects feed whose". This variant exists
    /// for the one question where the distinction is load-bearing: the
    /// `mutual_recursion_note` claims two functions CALL each other, and a
    /// cycle built out of value references is not that (B-2026-08-23-13).
    pub(crate) fn build_call_graph_calls_only(&self) -> FxHashMap<Symbol, Vec<(Symbol, Span)>> {
        self.build_call_graph_with(EdgeKinds::CallsOnly)
    }

    fn build_call_graph_with(&self, kinds: EdgeKinds) -> FxHashMap<Symbol, Vec<(Symbol, Span)>> {
        let all_fn_names: FxHashSet<Symbol> = self
            .function_bodies
            .keys()
            .chain(self.method_bodies.keys())
            .copied()
            .collect();
        let mut graph: FxHashMap<Symbol, Vec<(Symbol, Span)>> = FxHashMap::default();
        let empty_bounds: FxHashMap<String, Vec<TraitBound>> = FxHashMap::default();
        // Function-as-value edges (B-2026-08-23-7) belong in the GRAPH, not
        // only in `infer_function_effects`. A single-member SCC is inferred
        // in ONE pass on the premise that every callee sits in an earlier
        // SCC and is already resolved; an edge missing here breaks that
        // premise, and a mentioned function whose own effects are INFERRED
        // (rather than declared, hence seeded up front) would be read while
        // still empty. Declared-effect callees would have masked this.
        for (&name, func) in &self.function_bodies {
            let bounds = self.fn_bounds_index.get(&name).unwrap_or(&empty_bounds);
            let mut relevant = self
                .collect_calls_in_block(&func.body, bounds)
                .into_iter()
                .chain(
                    self.fn_value_ref_calls
                        .get(&name)
                        .filter(|_| kinds == EdgeKinds::CallsAndValueRefs)
                        .into_iter()
                        .flatten()
                        .copied(),
                )
                .chain(self.drop_calls.get(&name).into_iter().flatten().copied())
                .collect::<Vec<_>>();
            if kinds == EdgeKinds::CallsAndValueRefs {
                for &(callee, span) in self.fn_value_ref_calls.get(&name).into_iter().flatten() {
                    self.charge_bound_calls_unresolved(callee, span, &mut relevant);
                }
            }
            relevant.retain(|(callee, _)| all_fn_names.contains(callee));
            graph.insert(name, relevant);
        }
        for (&name, func) in &self.method_bodies {
            let bounds = self.fn_bounds_index.get(&name).unwrap_or(&empty_bounds);
            let mut relevant = self
                .collect_calls_in_block(&func.body, bounds)
                .into_iter()
                .chain(
                    self.fn_value_ref_calls
                        .get(&name)
                        .filter(|_| kinds == EdgeKinds::CallsAndValueRefs)
                        .into_iter()
                        .flatten()
                        .copied(),
                )
                .chain(self.drop_calls.get(&name).into_iter().flatten().copied())
                .collect::<Vec<_>>();
            if kinds == EdgeKinds::CallsAndValueRefs {
                for &(callee, span) in self.fn_value_ref_calls.get(&name).into_iter().flatten() {
                    self.charge_bound_calls_unresolved(callee, span, &mut relevant);
                }
            }
            relevant.retain(|(callee, _)| all_fn_names.contains(callee));
            graph.insert(name, relevant);
        }
        graph
    }

    /// Extract the names of bindings introduced by a function's
    /// parameters (and `self`, if present) so the module-binding
    /// synthetic-resource walker can treat them as shadowing — a
    /// parameter named `COUNTER` (rare in practice — params are
    /// almost always lowercase) takes precedence over a module-level
    /// `let mut COUNTER`.
    pub(crate) fn function_param_names(&self, func: &Function) -> Vec<String> {
        let mut names = Vec::new();
        if func.self_param.is_some() {
            names.push("self".to_string());
        }
        for p in &func.params {
            names.extend(p.pattern.binding_names());
        }
        names
    }

    /// The callees `fn_name`'s body reaches, each once with the first call
    /// site: its calls, its reads and writes of module-level bindings, and
    /// the functions it names as values (B-2026-08-23-7).
    pub(crate) fn body_calls(&self, fn_name: Symbol, body: &Block) -> Vec<(Symbol, Span)> {
        let mut seen_callees: FxHashSet<Symbol> = FxHashSet::default();
        self.body_calls_discharged(fn_name, body, false)
            .into_iter()
            .filter(|(callee, ..)| seen_callees.insert(*callee))
            .map(|(callee, span, ..)| (callee, span))
            .collect()
    }

    /// [`Self::body_calls`], each call with the resources a provider bound
    /// around it supplies (core semantics §14.4, B-2026-11-17-14): those are
    /// not among `fn_name`'s effects through that call. A callee reached
    /// both inside and outside such an extent is kept once per extent set.
    /// With `shapes`, each call to a callee that roots an effect at its
    /// receiver or a parameter also carries what the call passes there
    /// ([`CallShape`]), and is kept once per shape.
    pub(crate) fn body_calls_discharged(
        &self,
        fn_name: Symbol,
        body: &Block,
        shapes: bool,
    ) -> Vec<(Symbol, Span, Vec<String>, Option<CallShape>)> {
        let outer_regions = self.provider_regions.take();
        let mut calls = {
            // Borrow the bounds map instead of cloning it per call — the
            // collection walk only needs `&self` (the old clone predates
            // that; DHAT flagged it as real per-pass traffic).
            let empty_bounds: FxHashMap<String, Vec<TraitBound>> = FxHashMap::default();
            let bounds = self.fn_bounds_index.get(&fn_name).unwrap_or(&empty_bounds);
            self.collect_calls_in_block(body, bounds)
        };
        // Append synthetic per-binding-resource call entries
        // (design.md §1322) — reads / writes of module-level `let mut`
        // bindings flow through the same call-graph propagation by
        // dispatching to seeded `__modbind_*` synthetic keys.
        let param_names: Vec<String> = self
            .function_bodies
            .get(&fn_name)
            .map(|f| self.function_param_names(f))
            .or_else(|| {
                self.method_bodies
                    .get(&fn_name)
                    .map(|f| self.function_param_names(f))
            })
            .unwrap_or_default();
        calls.extend(self.collect_modbind_synth_calls_in_block(body, &param_names));
        // Function-as-value edges (B-2026-08-23-7) ride the same channel: a
        // mention of a free function in value position contributes its
        // effects exactly as a direct call would. Precomputed per function,
        // so an SCC's convergence passes re-read rather than re-walk.
        calls.extend(
            self.fn_value_ref_calls
                .get(&fn_name)
                .into_iter()
                .flatten()
                .copied(),
        );
        for &(callee, span) in self.fn_value_ref_calls.get(&fn_name).into_iter().flatten() {
            self.charge_bound_calls_unresolved(callee, span, &mut calls);
        }
        // The `drop` bodies its own drops run (B-2026-11-17-13).
        calls.extend(self.drop_calls.get(&fn_name).into_iter().flatten().copied());

        let regions = self.provider_regions.replace(outer_regions);
        let supplied = |span: Span| -> Vec<String> {
            let mut out: Vec<String> = regions
                .iter()
                .filter(|(r, _)| {
                    span.offset >= r.offset && span.offset + span.length <= r.offset + r.length
                })
                .map(|(_, resource)| resource.clone())
                .collect();
            out.sort();
            out.dedup();
            out
        };

        // Dedupe callees in place (first call site wins — matching
        // `EffectSet::add`'s first-origin-wins semantics), per set of
        // supplied resources.
        let shapes = (shapes
            && calls
                .iter()
                .any(|&(callee, _)| self.callee_value_roots(callee).is_some()))
        .then(|| self.call_shapes_of(fn_name))
        .flatten();
        let shape_of = |callee: Symbol, span: Span| -> Option<CallShape> {
            let shapes = shapes.as_ref()?;
            self.callee_value_roots(callee)?;
            shapes.get(&SpanKey::from_span(&span)).cloned()
        };
        let mut seen_callees: FxHashSet<(Symbol, Vec<String>, Option<CallShape>)> =
            FxHashSet::default();
        calls
            .into_iter()
            .map(|(callee, span)| (callee, span, supplied(span), shape_of(callee, span)))
            .filter(|(callee, _, sup, shape)| {
                seen_callees.insert((*callee, sup.clone(), shape.clone()))
            })
            .collect()
    }

    /// Walk a function body, find all calls, and add callee effects.
    /// Returns true if any new effects were added.
    ///
    /// Callees are deduplicated per pass (first call site wins): repeated
    /// calls to the same callee could only re-contribute the same effects,
    /// and `EffectSet::add` keeps the first origin anyway, so skipping the
    /// duplicates is behavior-identical and drops the per-call-site
    /// effect-clone traffic. `fn_name`'s own entry is temporarily taken out
    /// of `inferred_effects` while its callees are consulted — a
    /// self-recursive lookup then sees an empty set instead of the pre-pass
    /// set, which is equivalent: everything the pre-pass set contains is
    /// already in `current`, so those adds were no-ops either way.
    pub(crate) fn infer_function_effects(&mut self, fn_name: Symbol, body: &Block) -> bool {
        let calls = self.body_calls_discharged(fn_name, body, true);

        // Propagate the polymorphic marker only for callees that use
        // `with _` (anonymous polymorphism). A callee that declares
        // only `with E` (named) resolves its effect variable at the
        // call site against concrete bindings, so it does not "leak"
        // through callers that lack a `with _` of their own. Hoisted
        // out of the effects loop so that loop holds no `&mut self`
        // (equivalent: the marker only ever inserts `fn_name` itself,
        // which could only influence a self-recursive callee check
        // that was already poly-or-not identically).
        let any_poly = calls.iter().any(|&(callee, ..)| {
            self.fn_uses_with_underscore.contains(&callee)
                || self.calls_polymorphic.contains(&callee)
        });
        if any_poly {
            self.calls_polymorphic.insert(fn_name);
        }

        let mut changed = false;
        let mut current = self.inferred_effects.remove(&fn_name).unwrap_or_default();
        let mut roots = self
            .inferred_value_roots
            .remove(&fn_name)
            .unwrap_or_default();
        for (callee_name, call_span, supplied, shape) in &calls {
            let (callee_name, call_span) = (*callee_name, *call_span);
            let callee_roots = self.callee_value_roots(callee_name);
            // Iterate the callee's effects by reference — clone an
            // `Effect` only when it is genuinely new to `current`.
            for effect in self.callee_effect_sets(callee_name).iter() {
                if supplied.contains(&effect.resource) {
                    continue;
                }
                // An effect the callee roots at what this call passes: on
                // this function's own values it is not this function's
                // effect, and on its parameters it is rooted at them
                // (design.md § Value-rooted resources).
                let contribution = match (callee_roots.and_then(|r| r.get(effect)), shape) {
                    (Some(positions), Some(shape)) => {
                        self.rooted_contribution(callee_name, shape, positions)
                    }
                    _ => Contribution::Unrooted,
                };
                let positions = match contribution {
                    Contribution::Drop => continue,
                    Contribution::Rooted(ps) => Some(ps),
                    Contribution::Unrooted => None,
                };
                if !current.contains(effect) {
                    current.add(
                        effect.clone(),
                        EffectOrigin::Callee {
                            fn_name: self.interner.resolve(callee_name).to_string(),
                            span: call_span,
                        },
                    );
                    if let Some(ps) = positions {
                        roots.insert(effect.clone(), ps);
                    }
                    changed = true;
                } else if let Some(have) = roots.get_mut(effect) {
                    match positions {
                        Some(ps) => {
                            for p in ps {
                                if !have.contains(&p) {
                                    have.push(p);
                                    have.sort_unstable();
                                    changed = true;
                                }
                            }
                        }
                        None => {
                            roots.remove(effect);
                            changed = true;
                        }
                    }
                }
            }
        }
        self.inferred_effects.insert(fn_name, current);
        if !roots.is_empty() {
            self.inferred_value_roots.insert(fn_name, roots);
        }
        changed
    }

    /// Contract purity (design.md § Contracts rule 1): every contract
    /// expression — `requires`, `ensures` body, struct `invariant` — must
    /// have an inferred effect set that is a subset of `{panics}`. Any of the
    /// seven non-panic effects (`reads`/`writes`/`sends`/`receives`/
    /// `allocates`/`blocks`/`suspends`) appearing via a call inside a
    /// contract is a compile error naming the forbidden effect. `panics` is
    /// permitted (indexing / division / `unwrap` / `panic()` are idiomatic in
    /// predicates). Runs after inference so callee effect sets are settled.
    pub(crate) fn check_contract_purity(&mut self) {
        // Collect every (contract-expression, kind) pair up front so the
        // immutable call-collection walk doesn't overlap the mutable error
        // push. Contract clauses live on free functions, impl methods, and
        // struct invariants.
        let mut clauses: Vec<(Expr, &'static str)> = Vec::new();
        for item in &self.program.items {
            match item {
                Item::Function(f) => {
                    clauses.extend(f.requires.iter().map(|e| (e.clone(), "requires")));
                    clauses.extend(f.ensures.iter().map(|e| (e.body.clone(), "ensures")));
                }
                Item::StructDef(s) => {
                    clauses.extend(s.invariants.iter().map(|e| (e.clone(), "invariant")));
                    clauses.extend(s.impl_invariants.iter().map(|e| (e.clone(), "invariant")));
                }
                Item::ImplBlock(imp) => {
                    for it in &imp.items {
                        if let ImplItem::Method(m) = it {
                            clauses.extend(m.requires.iter().map(|e| (e.clone(), "requires")));
                            clauses.extend(m.ensures.iter().map(|e| (e.body.clone(), "ensures")));
                        }
                    }
                }
                _ => {}
            }
        }

        let empty_bounds: FxHashMap<String, Vec<TraitBound>> = FxHashMap::default();
        let mut violations: Vec<(Effect, Span, &'static str)> = Vec::new();
        for (expr, kind) in &clauses {
            let mut calls = Vec::new();
            self.collect_calls_in_expr(expr, &mut calls, &empty_bounds);
            for &(callee, call_span) in &calls {
                for effect in self.callee_effect_sets(callee).iter() {
                    if effect.verb != EffectVerbKind::Panics {
                        violations.push((effect.clone(), call_span, *kind));
                    }
                }
            }
        }

        for (effect, span, kind) in violations {
            let rendered = if effect.resource.is_empty() {
                super::verb_name(&effect.verb)
            } else {
                effect.to_string()
            };
            self.errors.push(super::EffectError {
                message: format!(
                    "error[E_CONTRACT_IMPURE]: `{rendered}` is not permitted in a {kind} \
                     contract expression — contract predicates must be pure (effect set ⊆ \
                     {{panics}}); only `panics` (indexing, division, unwrap) is allowed"
                ),
                span,
                kind: super::EffectErrorKind::ForbiddenEffectInContract,
                subtype_trace: None,
                replacement: None,
                undeclared: None,
                help: None,
            });
        }
    }

    /// A constant's initializer is computed at compile time, so it may not
    /// call anything (design.md § Constants); the typechecker refuses the
    /// initializer as not constant. When the call it refuses performs an
    /// effect, this note names that effect at the call, so the reader sees
    /// WHY the value cannot be built at compile time (`writes(Stdout)` via
    /// `println`, `reads(Fs)` via a loader) rather than only that a call is
    /// not a constant form. A note, never an error: the typechecker's refusal
    /// is what fails the build. One note per constant, at its first
    /// effectful call.
    pub(crate) fn check_const_initializer_effects(&mut self) {
        let empty_bounds: FxHashMap<String, Vec<TraitBound>> = FxHashMap::default();
        let mut notes: Vec<(String, Span)> = Vec::new();
        for item in &self.program.items {
            let Item::ConstDecl(c) = item else { continue };
            let mut calls = Vec::new();
            self.collect_calls_in_expr(&c.value, &mut calls, &empty_bounds);
            for &(callee, call_span) in &calls {
                let mut rendered: Vec<String> = Vec::new();
                for effect in self.callee_effect_sets(callee).iter() {
                    if effect.verb == EffectVerbKind::Panics {
                        continue;
                    }
                    let r = if effect.resource.is_empty() {
                        super::verb_name(&effect.verb)
                    } else {
                        effect.to_string()
                    };
                    if !rendered.contains(&r) {
                        rendered.push(r);
                    }
                }
                if rendered.is_empty() {
                    continue;
                }
                rendered.sort();
                let via = self.interner.resolve(callee).to_string();
                notes.push((
                    format!(
                        "the initializer of constant '{}' performs `{}` here, through `{via}`: \
                         a constant is computed at compile time, so its initializer can have \
                         no effects (design.md § Constants)",
                        c.name,
                        rendered.join(", ")
                    ),
                    call_span,
                ));
                break;
            }
        }
        for (message, span) in notes {
            self.errors.push(super::EffectError {
                message,
                span,
                kind: super::EffectErrorKind::ConstInitEffectNote,
                subtype_trace: None,
                replacement: None,
                undeclared: None,
                help: None,
            });
        }
    }

    /// The effect sets a callee contributes, BY REFERENCE — no
    /// `HashSet` build, no `Effect` clone, no `Vec` (DHAT put the old
    /// collecting version at ~9% of all front-end allocation bytes;
    /// hashing `Effect`'s String resource was also a chunk of the
    /// remaining SipHash tail). Iterate with
    /// [`CalleeEffectSets::iter`]; clone only what you keep.
    ///
    /// For public functions: declared effects (inference firewall).
    /// For private functions: inferred effects.
    /// For polymorphic (`with _`) functions: inferred effects
    /// (transparent — the function's own internal effects are
    /// contributed to the caller). For `PolymorphicWithFixed`: the
    /// union of fixed + inferred, deduped by filtering the inferred
    /// side against the fixed side (same set the old `HashSet` union
    /// produced). Note: effects from closure arguments are already
    /// propagated because `collect_calls_in_expr` walks into closure
    /// bodies at the call site.
    /// The key of `head.name` named as a function value: a user method
    /// with a body, or a library function whose effects are seeded
    /// (`fs.read_to_string`, `File.read`). A std function's value carries
    /// its effects as a user function's does (design.md § Function values,
    /// B-2026-12-03-49).
    pub(crate) fn fn_value_key(&self, head: &str, name: &str) -> Option<Symbol> {
        // An ambient module's functions are seeded under its resource, as
        // the calls are routed (`fs.read_to_string` is
        // `FileSystem.read_to_string`).
        let head = match head {
            "env" => "Env",
            "clock" => "Clock",
            "rand" => "RandomSource",
            "stdin" => "Stdin",
            "stdout" => "Stdout",
            "stderr" => "Stderr",
            "fs" => "FileSystem",
            other => other,
        };
        // A seeded key was interned whole (`"FileSystem.read_to_string"`),
        // not through the pair cache.
        let key = self
            .interner
            .get_dotted(head, name)
            .or_else(|| self.interner.get(&format!("{head}.{name}")))?;
        (self.method_bodies.contains_key(&key) || self.inferred_effects.contains_key(&key))
            .then_some(key)
    }

    pub(crate) fn callee_effect_sets(&self, callee_name: Symbol) -> CalleeEffectSets<'_> {
        if self.observability.contains(&callee_name) {
            return CalleeEffectSets::None;
        }
        let is_pub = self
            .function_visibility
            .get(&callee_name)
            .copied()
            .unwrap_or(false);

        if is_pub {
            match self.declared_effects.get(&callee_name) {
                Some(DeclaredEffects::Explicit(set)) => CalleeEffectSets::One(set),
                Some(DeclaredEffects::Polymorphic) => {
                    match self.inferred_effects.get(&callee_name) {
                        Some(set) => CalleeEffectSets::One(set),
                        None => CalleeEffectSets::None,
                    }
                }
                Some(DeclaredEffects::PolymorphicWithFixed(fixed)) => {
                    match self.inferred_effects.get(&callee_name) {
                        Some(inferred) => CalleeEffectSets::Two(fixed, inferred),
                        None => CalleeEffectSets::One(fixed),
                    }
                }
                // Under `public_effects = "inferred"` a public function
                // with no clause is inferred like a private one, and its
                // callers are charged what it performs.
                Some(DeclaredEffects::None) | None if self.public_is_inferred(callee_name) => {
                    match self.inferred_effects.get(&callee_name) {
                        Some(set) => CalleeEffectSets::One(set),
                        None => CalleeEffectSets::None,
                    }
                }
                Some(DeclaredEffects::None) | None => CalleeEffectSets::None, // pure
            }
        } else {
            match self.inferred_effects.get(&callee_name) {
                Some(set) => CalleeEffectSets::One(set),
                None => CalleeEffectSets::None,
            }
        }
    }

    /// Empty bounds map for callers that don't have generic-param context.
    /// Threaded through `collect_calls_in_*` so they can redirect typeparam
    /// dispatch (`T.method()`, bare `method()` against a bound) to the
    /// matching `Trait.method` ceiling key.
    /// [`Self::collect_calls_in_expr`] over a value stored into a slot
    /// whose type carries an effect clause: a closure literal, alone or as
    /// an element of an array literal, is stored, not run, so its body's
    /// calls are not collected (B-2026-11-19-22).
    fn collect_calls_storing_closures(
        &self,
        expr: &Expr,
        calls: &mut Vec<(Symbol, Span)>,
        bounds: &FxHashMap<String, Vec<TraitBound>>,
    ) {
        match &expr.kind {
            ExprKind::Closure { .. } => {}
            ExprKind::ArrayLiteral(items) => {
                if self.heap_nodes.contains(&expr.id) {
                    calls.push((self.syms.builtin_heap_alloc, expr.span));
                }
                for item in items {
                    self.collect_calls_storing_closures(item, calls, bounds);
                }
            }
            // Lowering rewrites a `Vec`-typed `[..]` into this form before
            // the effect checker runs, so `[|e| record(e)]` arrives here.
            ExprKind::PrefixCollectionLiteral { items, type_name } => {
                if type_name != "Array" {
                    calls.push((self.syms.builtin_heap_alloc, expr.span));
                }
                for item in items {
                    self.collect_calls_storing_closures(item, calls, bounds);
                }
            }
            _ => self.collect_calls_in_expr(expr, calls, bounds),
        }
    }

    pub(crate) fn collect_calls_in_block(
        &self,
        block: &Block,
        bounds: &FxHashMap<String, Vec<TraitBound>>,
    ) -> Vec<(Symbol, Span)> {
        let mut calls = Vec::new();
        for stmt in &block.stmts {
            self.collect_calls_in_stmt(stmt, &mut calls, bounds);
        }
        if let Some(ref expr) = block.final_expr {
            self.collect_calls_in_expr(expr, &mut calls, bounds);
        }
        calls
    }

    pub(crate) fn collect_calls_in_stmt(
        &self,
        stmt: &Stmt,
        calls: &mut Vec<(Symbol, Span)>,
        bounds: &FxHashMap<String, Vec<TraitBound>>,
    ) {
        match &stmt.kind {
            StmtKind::MultiAssign { .. } => unreachable!(
                "StmtKind::MultiAssign is removed by the desugar pass before reaching this phase"
            ),
            StmtKind::Let { value, .. } => self.collect_calls_in_expr(value, calls, bounds),
            StmtKind::LetUninit { .. } => {}
            StmtKind::LetElse {
                value, else_block, ..
            } => {
                self.collect_calls_in_expr(value, calls, bounds);
                let block_calls = self.collect_calls_in_block(else_block, bounds);
                calls.extend(block_calls);
            }
            StmtKind::Defer { body } | StmtKind::ErrDefer { body, .. } => {
                let block_calls = self.collect_calls_in_block(body, bounds);
                calls.extend(block_calls);
            }
            StmtKind::Assign { target, value } => {
                self.charge_index_writes(target, calls);
                self.collect_calls_in_expr(target, calls, bounds);
                self.collect_calls_in_expr(value, calls, bounds);
            }
            StmtKind::CompoundAssign { target, op, value } => {
                // `a += b` on a program type is `a = a + b`: its `add`.
                self.charge_operator(stmt.id, stmt.span, calls);
                self.charge_param_operator(target, compound_methods(op), stmt.span, calls, bounds);
                self.charge_index_writes(target, calls);
                self.collect_calls_in_expr(target, calls, bounds);
                self.collect_calls_in_expr(value, calls, bounds);
                // `x += 1` on an integer is the checked `+` (B-2026-11-04-29).
                if self.int_nodes.contains(&target.id) || self.int_nodes.contains(&value.id) {
                    let atom = match op {
                        CompoundOp::Div | CompoundOp::Mod => Some(self.syms.builtin_div_rem),
                        CompoundOp::Add
                        | CompoundOp::Sub
                        | CompoundOp::Mul
                        | CompoundOp::Shl
                        | CompoundOp::Shr => Some(self.syms.builtin_int_overflow),
                        CompoundOp::BitAnd | CompoundOp::BitOr | CompoundOp::BitXor => None,
                    };
                    if let Some(key) = atom {
                        calls.push((key, stmt.span));
                    }
                }
            }
            StmtKind::Expr(expr) => self.collect_calls_in_expr(expr, calls, bounds),
        }
    }

    /// True if `name` is a `with _` (polymorphic) callee.
    fn is_polymorphic_callee(&self, name: Symbol) -> bool {
        matches!(
            self.declared_effects.get(&name),
            Some(DeclaredEffects::Polymorphic | DeclaredEffects::PolymorphicWithFixed(_))
        )
    }

    /// The symbol for `name` iff it names a user-defined function (not a
    /// local variable). A non-inserting probe: a name the interner has
    /// never seen cannot key either body table.
    fn user_function_sym(&self, name: &str) -> Option<Symbol> {
        let sym = self.interner.get(name)?;
        (self.function_bodies.contains_key(&sym) || self.method_bodies.contains_key(&sym))
            .then_some(sym)
    }

    /// True iff `ty` is a path naming a refinement type alias — i.e. an
    /// `x as ty` cast is a refinement assertion that propagates `panics`.
    /// Borrow / pointer / generic wrappers around a refinement are not
    /// themselves assertion targets, so only a bare path is checked.
    fn cast_target_is_refinement(&self, ty: &crate::ast::TypeExpr) -> bool {
        if let crate::ast::TypeKind::Path(path) = &ty.kind {
            if let Some(name) = path.segments.last() {
                return self
                    .interner
                    .get(name)
                    .is_some_and(|sym| self.refinement_type_names.contains(&sym));
            }
        }
        false
    }

    /// Whether the bare-name fallback for a method call may push `key`, given
    /// the typechecker's resolution `precise` of the same call. With no
    /// resolution, or one naming a trait (a `dyn` receiver), any impl may be
    /// the callee. A resolution to a concrete type's own method excludes
    /// every other impl; one to a concrete type with no such body (a trait
    /// default it inherits, or a built-in type's method) keeps only the
    /// defaults of the traits that type implements (B-2026-10-15-21).
    fn fallback_can_reach(&self, precise: Option<Symbol>, key: Symbol) -> bool {
        let Some(precise) = precise else {
            return true;
        };
        let owner = |sym: Symbol| -> Option<String> {
            self.interner
                .resolve(sym)
                .rsplit_once('.')
                .map(|(o, _)| o.to_string())
        };
        let is_trait = |name: &Option<String>| {
            name.as_ref()
                .is_some_and(|n| self.trait_names.contains(n.as_str()))
        };
        if is_trait(&owner(precise)) {
            return true;
        }
        if self.method_bodies.contains_key(&precise) {
            return false;
        }
        // Only a default of a trait the receiver's type implements: a
        // built-in type's own method is no trait's default, whatever traits
        // have a default of its name (B-2026-11-23-5).
        match (owner(precise), owner(key)) {
            (Some(ty), Some(tr)) if self.trait_names.contains(tr.as_str()) => {
                self.trait_impls.gives(&ty, &tr)
            }
            _ => false,
        }
    }

    /// Whether a method call on `self` in a default body of the trait `own`
    /// may run `key`: a method of a type that implements `own`, or a default
    /// of `own` or of one of its supertraits (B-2026-11-23-5).
    fn self_call_can_reach(&self, own: &str, key: Symbol) -> bool {
        let text = self.interner.resolve(key);
        let Some((owner, _)) = text.rsplit_once('.') else {
            return true;
        };
        if self.trait_names.contains(owner) {
            self.trait_impls.is_or_extends(own, owner)
        } else {
            self.trait_impls.gives(owner, own)
        }
    }

    /// Whether `trait_name` declares a method `method_name`, with or without a
    /// receiver.
    fn trait_declares_method(&self, trait_name: &str, method_name: &str) -> bool {
        // The standard traits are declared by no item of the program.
        if elem_impls::standard_trait_declares(trait_name, method_name) {
            return true;
        }
        self.program.items.iter().any(|item| match item {
            Item::TraitDef(t) if t.name == trait_name => t
                .items
                .iter()
                .any(|ti| matches!(ti, TraitItem::Method(m) if m.name == method_name)),
            _ => false,
        })
    }

    /// B-2026-10-15-21: a method call on a value of a type parameter, through
    /// a bound whose trait method declares no effects, is charged "the
    /// effects of the instance's method" (design.md § Generics), which only a
    /// call site that instantiates the parameter knows. Returns true (and
    /// records the fact for `compute_bound_calls`) when the call is deferred
    /// that way. A trait method that declares effects, a `Self` receiver
    /// (a trait default body, instantiated through no call site), and a
    /// method no bound declares keep the old charge, every impl.
    fn defer_bound_method_call(
        &self,
        receiver: &Expr,
        method: Symbol,
        bounds: &FxHashMap<String, Vec<TraitBound>>,
    ) -> bool {
        let Some(param) = self.typeparam_nodes.get(&receiver.id) else {
            return false;
        };
        if param == "Self" {
            return false;
        }
        let Some(bs) = bounds.get(param) else {
            return false;
        };
        let method_str = self.interner.resolve(method).to_string();
        let mut declared_by_a_bound = false;
        for b in bs {
            let Some(t) = b.path.last() else {
                continue;
            };
            if !self.trait_declares_method(t, &method_str) {
                continue;
            }
            declared_by_a_bound = true;
            let key = self.interner.dotted_str(t, &method_str);
            if !matches!(
                self.declared_effects.get(&key),
                Some(DeclaredEffects::None) | None
            ) || self.fn_uses_with_underscore.contains(&key)
            {
                return false;
            }
        }
        if !declared_by_a_bound {
            return false;
        }
        self.note_bound_event(BoundEvent::TypeParam {
            param: param.clone(),
            method,
        });
        true
    }

    /// The seeded ceilings a method call on a value of a type parameter is
    /// charged: each bound's trait method that writes its clause
    /// (`bound_ceiling_keys`, B-2026-11-06-29). The instance's method is
    /// not charged besides (B-2026-11-16-226).
    fn bound_ceiling_charges(
        &self,
        receiver: &Expr,
        method: Symbol,
        bounds: &FxHashMap<String, Vec<TraitBound>>,
    ) -> Vec<Symbol> {
        let Some(param) = self.typeparam_nodes.get(&receiver.id) else {
            return Vec::new();
        };
        let Some(bs) = bounds.get(param) else {
            return Vec::new();
        };
        let method_str = self.interner.resolve(method).to_string();
        bs.iter()
            .filter_map(|b| b.path.last())
            .filter_map(|t| {
                let key = self.interner.get(&format!("{t}.{method_str}"))?;
                self.bound_ceiling_keys.get(&key).copied()
            })
            .collect()
    }

    pub(crate) fn note_bound_event(&self, event: BoundEvent) {
        if let Some(events) = self.bound_events.borrow_mut().as_mut() {
            events.push(event);
        }
    }

    /// Charge the program impl the operator at `node` runs (design.md
    /// § Operator traits: every operator is a call to a trait method): a
    /// binary or unary operator, `c[k]`, a `?` that converts its error, a
    /// compound assignment (`node` its statement) or an `assert_eq` call.
    /// The typechecker keys the impl by the operator's node; one it keyed
    /// only by span is read there, except where copies of a trait default
    /// body share the span and the entry may be another copy's
    /// (B-2026-11-23-10).
    fn charge_operator(
        &self,
        node: crate::ids::NodeId,
        span: Span,
        calls: &mut Vec<(Symbol, Span)>,
    ) {
        let key = self.operator_calls.get(&node).copied().or_else(|| {
            let at = SpanKey::from_span(&span);
            match self.default_copy_spans.contains(&at) {
                true => None,
                false => self.user_operator_calls.get(&at).copied(),
            }
        });
        if let Some(key) = key {
            calls.push((key, span));
            if self.method_bodies.contains_key(&key) {
                self.charge_bound_calls_at(key, node, span, calls);
            }
        }
    }

    /// A place that may be written through: an assignment's target, `mut
    /// ref place`, a `mut` argument, a method call's receiver. Each `c[k]`
    /// on the way to it on a program type runs `index_mut` where the type
    /// has one (design.md § `Index` and `IndexMut`); the typechecker names
    /// `index` there unless the `[]` is itself the assignment's target.
    fn charge_index_writes(&self, place: &Expr, calls: &mut Vec<(Symbol, Span)>) {
        let mut at = place;
        loop {
            match &at.kind {
                ExprKind::Index { object, .. } => {
                    if let Some(key) = self.operator_calls.get(&at.id) {
                        let name = self.interner.resolve(*key);
                        if let Some((ty, "index")) = name.rsplit_once('.') {
                            let written = self.interner.get(&format!("{ty}.index_mut"));
                            if let Some(written) =
                                written.filter(|w| self.method_bodies.contains_key(w))
                            {
                                calls.push((written, at.span));
                            }
                        }
                    }
                    at = object;
                }
                ExprKind::FieldAccess { object, .. } | ExprKind::TupleIndex { object, .. } => {
                    at = object;
                }
                ExprKind::Unary {
                    op: UnaryOp::Deref,
                    operand,
                } => at = operand,
                _ => return,
            }
        }
    }

    /// An operator on a value of a type parameter calls its bound's method
    /// (`a == b` with `T: PartialEq` is `a.eq(b)`), and is charged as that
    /// call is: the bound's written clause, else the instance's method at
    /// each call that instantiates the parameter, else every impl of the
    /// name.
    fn charge_param_operator(
        &self,
        operand: &Expr,
        methods: &[&str],
        span: Span,
        calls: &mut Vec<(Symbol, Span)>,
        bounds: &FxHashMap<String, Vec<TraitBound>>,
    ) {
        if !self.typeparam_nodes.contains_key(&operand.id) {
            return;
        }
        for name in methods {
            let Some(method) = self.interner.get(name) else {
                continue;
            };
            let ceilings = self.bound_ceiling_charges(operand, method, bounds);
            if !ceilings.is_empty() {
                calls.extend(ceilings.into_iter().map(|key| (key, span)));
            } else if !self.defer_bound_method_call(operand, method, bounds) {
                if let Some(keys) = self.method_name_index.get(&method) {
                    calls.extend(keys.iter().map(|&key| (key, span)));
                }
            }
        }
    }

    /// Charge the written impls `tr` reaches in a type (B-2026-11-23-15):
    /// each impl's method; for a type parameter the instance's, at each
    /// call that says what it is; for `Self`, a `dyn` or an opaque type,
    /// every impl of the method.
    pub(crate) fn charge_reach(
        &self,
        reach: &ImplReach,
        tr: ElemTrait,
        span: Span,
        calls: &mut Vec<(Symbol, Span)>,
    ) {
        for key in &reach.keys {
            if let Some(key) = self.interner.get(key) {
                calls.push((key, span));
                // Its own calls through bounds: no call site binds them.
                self.charge_bound_calls_unresolved(key, span, calls);
            }
        }
        if reach.params.is_empty() && !reach.open {
            return;
        }
        let Some(method) = self.interner.get(tr.method()) else {
            return;
        };
        let mut every = reach.open;
        for param in &reach.params {
            if param == "Self" {
                every = true;
            } else {
                self.note_bound_event(BoundEvent::TypeParam {
                    param: param.clone(),
                    method,
                });
            }
        }
        if every {
            if let Some(keys) = self.method_name_index.get(&method) {
                calls.extend(keys.iter().map(|&key| (key, span)));
            }
        }
    }

    /// Whether the method `key` is the library's, not the program's.
    fn is_library_method(&self, key: Symbol) -> bool {
        let Some(start) = self.program.library_start else {
            return false;
        };
        self.method_bodies
            .get(&key)
            .is_some_and(|f| f.span.offset >= start)
    }

    /// Whether the method `key` has a body this check reads. A library
    /// method written in Kāra has none here: a program is checked against
    /// the library's signatures (`library_bodies_unchecked`), so what such
    /// a method runs on its elements is charged by its documented bound,
    /// as a native one's is.
    fn has_written_body(&self, key: Symbol) -> bool {
        self.method_bodies
            .get(&key)
            .is_some_and(|f| !f.body.stmts.is_empty() || f.body.final_expr.is_some())
    }

    /// `T.make()` through a bound whose trait writes no clause on `make`
    /// runs the instance's `make` (design.md § Generics), as a method call
    /// through the bound does: charged at each call that instantiates `T`
    /// (B-2026-11-23-16). A bare `make()` names no parameter, so it is
    /// charged every impl's.
    fn charge_assoc_fn_instance(
        &self,
        callee: &Expr,
        trait_keys: &[Symbol],
        span: Span,
        calls: &mut Vec<(Symbol, Span)>,
    ) {
        let claused = trait_keys.iter().any(|key| {
            !matches!(
                self.declared_effects.get(key),
                Some(DeclaredEffects::None) | None
            ) || self.fn_uses_with_underscore.contains(key)
        });
        if claused {
            return;
        }
        let (param, name) = match &callee.kind {
            ExprKind::Path { segments, .. } if segments.len() == 2 => {
                (Some(&segments[0]), &segments[1])
            }
            ExprKind::Identifier(name) => (None, name),
            _ => return,
        };
        let Some(method) = self.interner.get(name) else {
            return;
        };
        match param.filter(|p| p.as_str() != "Self") {
            Some(param) => self.note_bound_event(BoundEvent::TypeParam {
                param: param.clone(),
                method,
            }),
            None => {
                if let Some(keys) = self.method_name_index.get(&method) {
                    calls.extend(keys.iter().map(|&key| (key, span)));
                }
            }
        }
    }

    /// Charge `traits` on the whole type of the expression `node`.
    fn charge_elem(
        &self,
        node: crate::ids::NodeId,
        traits: &[ElemTrait],
        span: Span,
        calls: &mut Vec<(Symbol, Span)>,
    ) {
        if let Some(impls) = self.elem_impls.get(&node) {
            for &tr in traits {
                self.charge_reach(impls.reach(tr, Scope::Whole), tr, span, calls);
            }
        }
    }

    /// Charge the key traits of the keyed collection the expression `node`
    /// is: `hash` and `eq` for a `Map` or `Set` (and the methods of a
    /// program hasher), `cmp` for a sorted one.
    fn charge_elem_keys(
        &self,
        node: crate::ids::NodeId,
        span: Span,
        calls: &mut Vec<(Symbol, Span)>,
    ) {
        let Some(impls) = self.elem_impls.get(&node) else {
            return;
        };
        let traits: &[ElemTrait] = match impls.family {
            Family::Hashed => &[ElemTrait::Hash, ElemTrait::Eq],
            Family::Sorted => &[ElemTrait::Ord],
            _ => return,
        };
        for &tr in traits {
            self.charge_reach(impls.reach(tr, Scope::Key), tr, span, calls);
        }
        self.charge_hasher(impls, span, calls);
    }

    fn charge_hasher(&self, impls: &TypeImpls, span: Span, calls: &mut Vec<(Symbol, Span)>) {
        for key in &impls.hasher {
            if let Some(key) = self.interner.get(key) {
                calls.push((key, span));
            }
        }
    }

    /// A method of a built-in type, or a trait method no impl writes (a
    /// derived one), runs the element impls its documented bound names
    /// ([`elem_impls::method_traits`]).
    fn charge_elem_method(
        &self,
        call: &Expr,
        object: &Expr,
        method: &str,
        args: &[CallArg],
        calls: &mut Vec<(Symbol, Span)>,
    ) {
        if self.elem_index.is_empty() {
            return;
        }
        let span = call.span;
        // A receiver that is a type parameter itself is a call through its
        // bound, charged above.
        if !self.typeparam_nodes.contains_key(&object.id) {
            if let Some(impls) = self.elem_impls.get(&object.id) {
                let traits = elem_impls::method_traits(impls.family, method);
                for &(tr, scope) in traits {
                    self.charge_reach(impls.reach(tr, scope), tr, span, calls);
                }
                if traits.iter().any(|(tr, _)| *tr == ElemTrait::Hash) {
                    self.charge_hasher(impls, span, calls);
                }
            }
        }
        if elem_impls::BY_KEY.contains(&method) {
            if let Some(key) = args.first() {
                self.charge_elem(key.value.id, &[ElemTrait::Ord], span, calls);
            }
        }
        if elem_impls::BUILDS.contains(&method) {
            self.charge_elem_keys(call.id, span, calls);
        }
        // `mem.take(mut x)` leaves `Default.default()` behind.
        if method == "take" && matches!(&object.kind, ExprKind::Identifier(m) if m == "mem") {
            if let Some(taken) = args.first() {
                self.charge_elem(taken.value.id, &[ElemTrait::Default], span, calls);
            }
        }
    }

    /// A call of a built-in function that renders, compares or copies its
    /// arguments, of a keyed collection's constructor, or of a trait method
    /// no impl writes (`Wrap.eq(a, b)` on a derived `PartialEq`).
    fn charge_elem_call(
        &self,
        call: &Expr,
        callee: &Expr,
        args: &[CallArg],
        calls: &mut Vec<(Symbol, Span)>,
    ) {
        if self.elem_index.is_empty() {
            return;
        }
        let span = call.span;
        let each = |traits: &[ElemTrait], calls: &mut Vec<(Symbol, Span)>| {
            for arg in args {
                self.charge_elem(arg.value.id, traits, span, calls);
            }
        };
        match &callee.kind {
            ExprKind::Identifier(name)
                if !self
                    .interner
                    .get(name)
                    .is_some_and(|f| self.function_bodies.contains_key(&f)) =>
            {
                for (function, traits) in elem_impls::FUNCTIONS {
                    if function == name {
                        each(traits, calls);
                    }
                }
            }
            ExprKind::Path { segments, .. } if segments.len() >= 2 => {
                let head = segments[segments.len() - 2].as_str();
                let tail = segments[segments.len() - 1].as_str();
                let keyed = matches!(
                    head,
                    "Map" | "Set" | "SortedMap" | "SortedSet" | "PriorityQueue"
                );
                if keyed {
                    self.charge_elem_keys(call.id, span, calls);
                } else if let Some((_, _, tr)) = elem_impls::ASSOCIATED
                    .iter()
                    .find(|(ty, function, _)| *ty == head && *function == tail)
                {
                    each(&[*tr], calls);
                } else if let Some(tr) = ElemTrait::of_method(tail) {
                    let written = self
                        .interner
                        .get(&format!("{head}.{tail}"))
                        .is_some_and(|key| self.has_written_body(key));
                    if !written {
                        match args.first() {
                            Some(first) => self.charge_elem(first.value.id, &[tr], span, calls),
                            None => self.charge_elem(call.id, &[tr], span, calls),
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// At a call of `callee` (call node `node`), charge the calls `callee`
    /// makes through bounds (`bound_calls`) to the instances this call binds
    /// its parameters to. A parameter bound to one of the CALLER's own type
    /// parameters is the caller's to pass on (it is in the caller's
    /// `bound_calls`); one the typechecker did not solve, or a type with no
    /// such method body, is charged every impl, as before.
    fn charge_bound_calls_at(
        &self,
        callee: Symbol,
        node: crate::ids::NodeId,
        span: Span,
        calls: &mut Vec<(Symbol, Span)>,
    ) {
        self.note_bound_event(BoundEvent::Generic { callee, node });
        // An observability function's calls through bounds are its own
        // (`std.log`'s `field` serializing a value).
        if self.observability.contains(&callee) {
            return;
        }
        self.charge_bound_calls_under(callee, self.node_call_subs.get(&node), span, calls);
    }

    /// `callee`'s calls through bounds, with its type parameters bound by
    /// `subs`: a call's, or what a type binds a generic impl's to. One bound
    /// to a type parameter of the function being walked is that function's
    /// to pass on.
    pub(crate) fn charge_bound_calls_under(
        &self,
        callee: Symbol,
        subs: Option<&FxHashMap<String, crate::typechecker::Type>>,
        span: Span,
        calls: &mut Vec<(Symbol, Span)>,
    ) {
        // The traits `callee` hands a parameter to a library method under
        // (B-2026-11-23-17): the impl of the type this call binds it to.
        for (param, tr) in self.bound_traits.get(&callee).into_iter().flatten() {
            match subs.and_then(|s| s.get(param)) {
                Some(crate::typechecker::Type::TypeParam(q)) if q != "Self" => self
                    .note_bound_event(BoundEvent::TraitParam {
                        param: q.clone(),
                        tr: tr.clone(),
                    }),
                Some(ty) => self.charge_trait_bound(ty, tr, span, calls),
                None => self.charge_trait_bound_open(tr, span, calls),
            }
        }
        let Some(pairs) = self.bound_calls.get(&callee) else {
            return;
        };
        for (param, method) in pairs {
            let resolved = subs.and_then(|s| s.get(param));

            if let Some(ty) = resolved {
                if let crate::typechecker::Type::TypeParam(q) = ty {
                    if q != "Self" {
                        self.note_bound_event(BoundEvent::TypeParam {
                            param: q.clone(),
                            method: *method,
                        });
                        continue;
                    }
                } else if let Some(name) = crate::typechecker::type_to_concrete_or_param_name(ty) {
                    let key = self
                        .interner
                        .dotted_str(&name, &self.interner.resolve(*method));
                    if self.method_bodies.contains_key(&key) {
                        calls.push((key, span));
                        // A provided method the type inherits from a library
                        // trait has no body here: its signature says what it
                        // calls on the type.
                        if !self.has_written_body(key) {
                            self.charge_signature(key, Some(ty), None, None, &[], span, calls);
                        }
                        continue;
                    }
                }
                // A built-in type, or one whose impl is derived: the written
                // impls the trait reaches in it, and no other type's
                // (B-2026-11-23-15).
                if let Some(tr) = ElemTrait::of_method(&self.interner.resolve(*method)) {
                    if !self.elem_index.is_empty() && elem_impls::is_solved(ty) {
                        if let Some(impls) = self.elem_index.of(ty) {
                            self.charge_reach(impls.reach(tr, Scope::Whole), tr, span, calls);
                        }
                        continue;
                    }
                }
            }
            if let Some(keys) = self.method_name_index.get(method) {
                for &key in keys {
                    calls.push((key, span));
                }
            }
        }
    }

    /// A function mentioned as a VALUE is instantiated where no call site
    /// says at what, so its calls through bounds are charged every impl, as
    /// are its non-escaping `dyn` parameters.
    pub(crate) fn charge_bound_calls_unresolved(
        &self,
        callee: Symbol,
        span: Span,
        calls: &mut Vec<(Symbol, Span)>,
    ) {
        self.charge_dyn_params_unresolved(callee, span, calls);
        for (_, tr) in self.bound_traits.get(&callee).into_iter().flatten() {
            self.charge_trait_bound_open(tr, span, calls);
        }
        let Some(pairs) = self.bound_calls.get(&callee) else {
            return;
        };
        for (_, method) in pairs {
            if let Some(keys) = self.method_name_index.get(method) {
                for &key in keys {
                    calls.push((key, span));
                }
            }
        }
    }

    /// B-2026-10-15-21: fill `bound_calls`. Each body is walked once with
    /// `bound_events` set, collecting its deferred calls through bounds and
    /// its calls to other user functions with their call nodes; then a
    /// generic callee's pairs flow to a caller that instantiates them at the
    /// caller's own type parameters, to a fixed point.
    pub(crate) fn compute_bound_calls(&mut self) {
        self.trait_names = self
            .program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::TraitDef(t) => Some(t.name.clone()),
                _ => None,
            })
            .collect();
        self.trait_impls = TraitImpls::of(self.program, &self.trait_names);
        if self.typeparam_nodes.is_empty() {
            return;
        }
        // A generic program impl reached through a library method's bound
        // (B-2026-11-23-17) is resolved from the tables this computes, so
        // the walk is repeated with them until it finds nothing new.
        for _round in 0..4 {
            let names: Vec<Symbol> = self
                .function_bodies
                .keys()
                .chain(self.method_bodies.keys())
                .copied()
                .collect();
            let empty_bounds: FxHashMap<String, Vec<TraitBound>> = FxHashMap::default();
            let mut events: Vec<(Symbol, Vec<BoundEvent>)> = Vec::new();
            for name in names {
                let Some(func) = self
                    .function_bodies
                    .get(&name)
                    .or_else(|| self.method_bodies.get(&name))
                else {
                    continue;
                };
                let bounds = self.fn_bounds_index.get(&name).unwrap_or(&empty_bounds);
                *self.bound_events.borrow_mut() = Some(Vec::new());
                let _ = self.collect_calls_in_block(&func.body, bounds);
                let walked = self.bound_events.borrow_mut().take().unwrap_or_default();
                if !walked.is_empty() {
                    events.push((name, walked));
                }
            }
            let mut bound_calls: FxHashMap<Symbol, FxHashSet<(String, Symbol)>> =
                FxHashMap::default();
            let mut bound_traits: FxHashMap<Symbol, FxHashSet<(String, String)>> =
                FxHashMap::default();
            for (f, walked) in &events {
                for e in walked {
                    match e {
                        BoundEvent::TypeParam { param, method } => {
                            bound_calls
                                .entry(*f)
                                .or_default()
                                .insert((param.clone(), *method));
                        }
                        BoundEvent::TraitParam { param, tr } => {
                            bound_traits
                                .entry(*f)
                                .or_default()
                                .insert((param.clone(), tr.clone()));
                        }
                        BoundEvent::Generic { .. } => {}
                    }
                }
            }
            loop {
                let mut changed = false;
                for (f, walked) in &events {
                    for e in walked {
                        let BoundEvent::Generic { callee, node } = e else {
                            continue;
                        };
                        // A trait the callee hands on, bound here to a type that
                        // holds one of this function's own parameters.
                        for (p, tr) in bound_traits.get(callee).cloned().unwrap_or_default() {
                            let Some(ty) = self.node_call_subs.get(node).and_then(|s| s.get(&p))
                            else {
                                continue;
                            };
                            for passed in self.trait_bound_events(ty, &tr, Span::default()) {
                                let added = match passed {
                                    BoundEvent::TraitParam { param, tr } => {
                                        bound_traits.entry(*f).or_default().insert((param, tr))
                                    }
                                    BoundEvent::TypeParam { param, method } => {
                                        bound_calls.entry(*f).or_default().insert((param, method))
                                    }
                                    BoundEvent::Generic { .. } => false,
                                };
                                changed |= added;
                            }
                        }
                        let Some(pairs) = bound_calls.get(callee).cloned() else {
                            continue;
                        };
                        for (p, m) in pairs {
                            let bound = self.node_call_subs.get(node).and_then(|s| s.get(&p));
                            // The caller's own parameters in the type: the one
                            // the parameter is bound to, or for an element trait
                            // those inside it (`Vec[Q]`).
                            let passed_on: Vec<String> = match bound {
                                Some(crate::typechecker::Type::TypeParam(q)) => vec![q.clone()],
                                Some(ty) => ElemTrait::of_method(&self.interner.resolve(m))
                                    .and_then(|tr| {
                                        let impls = self.elem_index.of(ty)?;
                                        Some(impls.reach(tr, Scope::Whole).params.clone())
                                    })
                                    .unwrap_or_default(),
                                None => Vec::new(),
                            };
                            for q in passed_on {
                                if q != "Self" && bound_calls.entry(*f).or_default().insert((q, m))
                                {
                                    changed = true;
                                }
                            }
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
            let same = bound_calls == self.bound_calls && bound_traits == self.bound_traits;
            self.bound_calls = bound_calls;
            self.bound_traits = bound_traits;
            if same || !self.sig_active() {
                break;
            }
        }
    }

    pub(crate) fn collect_calls_in_expr(
        &self,
        expr: &Expr,
        calls: &mut Vec<(Symbol, Span)>,
        bounds: &FxHashMap<String, Vec<TraitBound>>,
    ) {
        // A function value stored on its way into a place whose type spells
        // the set performs nothing here: a call through that place is
        // charged the set (`stored_charges.rs`, B-2026-12-03-59).
        if self.stored_fn_values.contains(&expr.id) {
            return;
        }
        // A `with E` call on a receiver whose type spells the set performs
        // that set (B-2026-12-03-61).
        if let Some(&sym) = self.spelled_call_charges.get(&expr.id) {
            calls.push((sym, expr.span));
        }
        self.charge_var_clause_coercion(expr, calls);
        match &expr.kind {
            ExprKind::Call { callee, args } => {
                if let Some((resource, extent)) = super::with_provider_extent(callee, args) {
                    self.provider_regions.borrow_mut().push((extent, resource));
                }
                // `assert_eq(a, b)` compares with the operands' `eq`.
                if self.operator_calls.contains_key(&expr.id) {
                    self.charge_operator(expr.id, expr.span, calls);
                }
                self.charge_elem_call(expr, callee, args, calls);
                // Trait-assoc-fn redirect: when the callee dispatches through
                // a typeparam-bound trait, push the resolved `Trait.method`
                // key(s) so the trait's declared ceiling propagates to the
                // caller. Concrete-type dispatch (`Wrapper.method()`) and
                // ordinary free-function calls still use `extract_callee_name`.
                let trait_keys = self.extract_trait_assoc_fn_keys(callee, bounds);
                // A call through an escaping function value (a field, an
                // element, an `escaping` parameter, a `for` binding over a
                // collection of them) has the effects its type declares
                // (design.md §12, B-2026-11-19-38).
                if let Some(key) = self.fn_value_call_key(expr) {
                    calls.push((key, expr.span));
                }
                // B-2026-11-04-29: a built-in integer operator the lowering
                // wrote as `i64.rem(a, b)` / `i64.neg(a)` is a `panics` atom
                // (design.md §12): `/` and `%` may divide by zero, and `+`,
                // `-`, `*`, the shifts and negation may overflow or shift out
                // of range in checked mode.
                if let Some(atom) = super::lowered_int_op_panic_atom(callee, args) {
                    let key = if atom == super::INT_OVERFLOW_KEY {
                        self.syms.builtin_int_overflow
                    } else {
                        self.syms.builtin_div_rem
                    };
                    calls.push((key, expr.span));
                }
                let callee_name: Option<Symbol> =
                    if super::is_lowered_builtin_operator_call(callee, args) {
                        // The built-in operator, never a program impl under the
                        // same `f64.mul` key (B-2026-10-29-48): pure.
                        None
                    } else if !trait_keys.is_empty() {
                        for &key in &trait_keys {
                            calls.push((key, expr.span));
                        }
                        self.charge_assoc_fn_instance(callee, &trait_keys, expr.span, calls);
                        trait_keys.into_iter().next()
                    } else {
                        let n = self.extract_callee_name(callee);
                        if let Some(name) = n {
                            calls.push((name, expr.span));
                            self.charge_bound_calls_at(name, expr.id, expr.span, calls);
                            let shape = self.sig_type_of(expr.id);
                            self.charge_signature(
                                name,
                                None,
                                shape.as_deref(),
                                Some(expr.id),
                                args,
                                expr.span,
                                calls,
                            );
                        }
                        n
                    };
                // What the arguments passed to non-escaping `dyn` parameters
                // run is charged here, not in the callee. `Type.method(x, ..)`
                // passes the receiver first.
                if let Some(cname) = callee_name {
                    let offset = usize::from(
                        self.method_bodies
                            .get(&cname)
                            .is_some_and(|f| f.self_param.is_some()),
                    );
                    self.charge_dyn_args(&[cname], args, offset, calls);
                }
                // Combined distinct-type constructor `T(value)` where
                // `distinct type T = Base where pred`: the constructor runs a
                // runtime predicate assertion → propagates `panics`,
                // attributed to the synthetic `__builtin_refinement_assert`
                // callee (mirrors the `x as Refined` cast arm). The callee is
                // a bare `Identifier(T)`; `Path` callees (`T.try_from`) carry
                // their own declared effects.
                if let ExprKind::Identifier(n) = &callee.kind {
                    if self
                        .interner
                        .get(n)
                        .is_some_and(|sym| self.refinement_type_names.contains(&sym))
                    {
                        calls.push((self.syms.builtin_refinement_assert, expr.span));
                    }
                }
                // The callee path of a lowered built-in operator would read as
                // a reference to the program impl under its key.
                if !super::is_lowered_builtin_operator_call(callee, args) {
                    self.collect_calls_in_expr(callee, calls, bounds);
                }
                for arg in args {
                    if arg.mut_marker {
                        self.charge_index_writes(&arg.value, calls);
                    }
                    self.collect_calls_in_expr(&arg.value, calls, bounds);
                }
                // When calling a `with _` function (or a private function that
                // transitively calls one), named-function-reference args contribute
                // their effects directly (per-call-site resolution).
                // Inline closure args are already handled by the recursive walk above.
                if let Some(cname) = callee_name {
                    if self.is_polymorphic_callee(cname) || self.calls_polymorphic.contains(&cname)
                    {
                        for arg in args {
                            if let ExprKind::Identifier(arg_name) = &arg.value.kind {
                                if let Some(sym) = self.user_function_sym(arg_name) {
                                    calls.push((sym, arg.value.span));
                                }
                            }
                        }
                    }
                }
            }
            ExprKind::MethodCall {
                object,
                method,
                args,
                ..
            } => {
                // `Self.method()` inside a trait default body dispatches
                // through the trait's supertraits; redirect to the matching
                // `Trait.method` ceiling key. Bounds for Self are populated
                // by `trait_method_bounds` (supertraits as Self bounds).
                if matches!(object.kind, ExprKind::SelfType) {
                    if let Some(bs) = bounds.get("Self") {
                        for b in bs {
                            if let Some(t) = b.path.last() {
                                if self.trait_declares_no_self_method(t, method) {
                                    calls.push((self.interner.dotted_str(t, method), expr.span));
                                }
                            }
                        }
                    }
                }
                // Precise resolution first: when the typechecker recorded the
                // exact `Type.method` callee for this call site, push that key.
                // This is the only path that reaches the effects of baked-stdlib
                // instance methods whose `inferred_effects` seed is keyed by the
                // fully-qualified name but which are absent from `method_bodies`
                // and from the name-only `STDLIB_METHOD_MAP` below — notably the
                // `std.http` client surface (`Client.get` / `Client.post` /
                // `RequestBuilder.send`), whose `sends(Network)`/`receives(Network)`
                // seeds were otherwise unreachable (the name-only heuristics can't
                // distinguish `client.get()` from `map.get()`, so they cannot
                // safely map `get`/`post`/`send`). Precise and additive: it can
                // only contribute effects that genuinely belong to the resolved
                // method, so it never taints `map.get()` / `sender.send()`.
                // A call through a non-escaping `dyn` parameter is charged to
                // each caller with the value it passes (design.md § `dyn
                // Trait`): nothing here. One through a `dyn` value whose type
                // writes a clause is charged the clause, not the impls.
                let through_dyn_param = self.is_dyn_param_receiver(object);
                let clause_key = (!through_dyn_param)
                    .then(|| {
                        self.stored_dyn_clause_key(object, method)
                            .or_else(|| self.stored_dyn_every_key(object, method))
                    })
                    .flatten();
                if let Some(key) = clause_key {
                    calls.push((key, expr.span));
                }
                let through_dyn = through_dyn_param || clause_key.is_some();
                let precise = self
                    .resolve_method_callee_key(expr)
                    .filter(|_| !through_dyn);
                // A buffer over a connection has the connection's effects,
                // not a file's (B-2026-11-10-14).
                let precise = match precise {
                    Some(k) if self.net_buffer_nodes.contains(&object.id) => {
                        let key = self.interner.resolve(k).to_string();
                        match key.split_once('.') {
                            Some((ty @ ("BufReader" | "BufWriter"), m)) => {
                                Some(self.interner.intern(&format!("{ty}[TcpStream].{m}")))
                            }
                            _ => Some(k),
                        }
                    }
                    // And one over a child's pipe has the pipe's
                    // (B-2026-11-27-76).
                    Some(k) if self.pipe_buffer_nodes.contains(&object.id) => {
                        let key = self.interner.resolve(k).to_string();
                        match key.split_once('.') {
                            Some(("BufReader", m)) => {
                                Some(self.interner.intern(&format!("BufReader[ChildStdout].{m}")))
                            }
                            Some(("BufWriter", m)) => {
                                Some(self.interner.intern(&format!("BufWriter[ChildStdin].{m}")))
                            }
                            _ => Some(k),
                        }
                    }
                    other => other,
                };
                // `p.read_volatile()` / `p.write_volatile(v)` on a raw pointer
                // are the `volatile_read` / `volatile_write` intrinsics' device
                // access, and carry their `reads(Hardware)` /
                // `writes(Hardware)` (review ruling 2026-11-26,
                // B-2026-11-26-98). A program type's own method of that name
                // is not on a pointer, so it keeps its own effects.
                if matches!(method.as_str(), "read_volatile" | "write_volatile")
                    && self.raw_ptr_calls.contains(&SpanKey::from_span(&expr.span))
                {
                    let intrinsic = if method == "read_volatile" {
                        "volatile_read"
                    } else {
                        "volatile_write"
                    };
                    if let Some(key) = self.interner.get(intrinsic) {
                        calls.push((key, expr.span));
                    }
                }
                if let Some(precise_key) = precise {
                    calls.push((precise_key, expr.span));
                    if self.method_bodies.contains_key(&precise_key) {
                        self.charge_bound_calls_at(precise_key, expr.id, expr.span, calls);
                    }
                }
                // `CACHE.get()` on a module-level `LazyLock[T]` — attribute the
                // stored initializer's effects to THIS function, which is what
                // design.md § Module-Level Bindings requires: "the effect system
                // attributes the first-access initialization to the *calling*
                // function, not to the module" (B-2026-08-26-16).
                //
                // Without this the effects vanished entirely. `LazyLock.get` is
                // a `#[compiler_builtin]` with no `with` clause, so the callee
                // key contributes nothing, and the closure is at the BINDING
                // rather than at the call site — so unlike
                // `cell.get_or_init(|| load())`, whose closure is a syntactic
                // argument the walk below descends into, there was nothing here
                // to descend into. A `pub fn` could therefore perform undeclared
                // effects, and since effect sets drive conflict analysis, what
                // the checker could not see the scheduler could not conflict-
                // check either.
                //
                // Attributing at EVERY `get()` rather than only the first is
                // deliberate: which call runs the initializer is a runtime race,
                // so the static answer has to hold for all of them. That
                // over-approximates for the callers that hit the cache, which is
                // the sound direction — and it is the same answer the caller
                // would get from `get_or_init`.
                //
                // Gated on the TYPECHECKER's resolved callee, not on the
                // receiver's name alone. A local binding may shadow a module
                // `LazyLock`'s name — `let CACHE: Map[String, i64] = ...;
                // CACHE.get("k")` inside a function, with a module-level
                // `CACHE: LazyLock[i64]` in scope — and a name-only test
                // attributes the LazyLock's effects to that unrelated
                // `Map.get`, which is the exact `map.get()` taint the precise-
                // resolution comment above exists to avoid. The resolved key
                // is `Map.get` there and `LazyLock.get` here, so it separates
                // them by type rather than by spelling.
                // (`is_some` matters: if neither name was ever minted both
                // sides are `None` and a bare `==` would compare equal.)
                let lazy_get_key = self.interner.get("LazyLock.get");
                if method == "get"
                    && lazy_get_key.is_some()
                    && self.resolve_method_callee_key(expr) == lazy_get_key
                {
                    if let ExprKind::Identifier(recv) = &object.kind {
                        if let Some(sym) = self.interner.get(recv.as_str()) {
                            // Cloned out of the map so the borrow ends before the
                            // recursive call, which re-reads `self`.
                            let init = self.lazy_lock_inits.get(&sym).cloned();
                            if let Some(init) = init {
                                // Cycle guard: two `LazyLock`s whose closures call
                                // each other's `get()` form a loop through the
                                // binding table, not through the AST, so
                                // structural descent alone would not terminate.
                                let fresh = self.lazy_lock_in_progress.borrow_mut().insert(sym);
                                if fresh {
                                    self.collect_calls_in_expr(&init, calls, bounds);
                                    self.lazy_lock_in_progress.borrow_mut().remove(&sym);
                                }
                            }
                        }
                    }
                }
                // The bare method name as a symbol — a non-inserting probe:
                // a name the interner never minted cannot key the index, the
                // stdlib-seed map, or match a pre-minted builtin symbol.
                let method_sym = self.interner.get(method.as_str());
                // For method calls without a recorded precise callee, we'd need
                // type info to know the exact method. Fall back to every impl
                // method with a matching bare name, via the index built in
                // `collect_function_info` (scanning all `method_bodies` keys
                // here, once per call site, was the front end's top hotspot).
                //
                // Two narrowings (B-2026-10-15-21). A call through a bound
                // whose trait method declares no effects is charged at the
                // instance, by whoever instantiates this function, so it adds
                // nothing here. And a call the typechecker resolved to a
                // concrete type's own method cannot reach another type's impl
                // of the same name: without that, `self.items.remove(i)` in
                // one store's method was an edge to every `remove` in the
                // program, which also made unrelated impls a "mutual
                // recursion group".
                // An ambient module's method (`fs.write(...)`) that the
                // typechecker left unresolved is routed to its own key by the
                // alias map below, so neither name-keyed fallback applies to
                // it: matching `write` by name charged it `TcpStream.write`'s
                // network effects whenever the program used a socket.
                let ambient_routed = precise.is_none()
                    && matches!(&object.kind, ExprKind::Identifier(n)
                        if matches!(n.as_str(), "env" | "clock" | "rand" | "stdin" | "stdout" | "stderr" | "fs"));
                // A call through a bound whose trait method writes a clause
                // is charged that clause and nothing else: generic code is
                // checked against the trait's signature, never against the
                // impls the program happens to have (review-thread ruling
                // 2026-11-16, B-2026-11-16-226).
                let ceilings = method_sym
                    .map(|m| self.bound_ceiling_charges(object, m, bounds))
                    .unwrap_or_default();
                let deferred = through_dyn
                    || ambient_routed
                    || !ceilings.is_empty()
                    || method_sym.is_some_and(|m| self.defer_bound_method_call(object, m, bounds));
                for key in ceilings {
                    calls.push((key, expr.span));
                }
                if !deferred {
                    // A call on `self` in a trait default body: the method
                    // of the trait's implementors, or the default of the
                    // trait or of one of its supertraits.
                    let own_trait = precise
                        .is_none()
                        .then(|| self.typeparam_nodes.get(&object.id))
                        .flatten()
                        .filter(|param| param.as_str() == "Self")
                        .and_then(|_| self.trait_impls.default_body_of(expr.id));
                    if let Some(keys) = method_sym.and_then(|m| self.method_name_index.get(&m)) {
                        for &key in keys {
                            let reached = match own_trait {
                                Some(own) => self.self_call_can_reach(own, key),
                                None => self.fallback_can_reach(precise, key),
                            };
                            // A receiver whose type did not check (a name
                            // that resolved to nothing) is no evidence for a
                            // library type's method: `set.range(..).next()`
                            // on an undefined `BTreeSet` was charged a
                            // receiver iterator's `receives(Channel)
                            // suspends`, and `karac fix` wrote it into the
                            // program (B-2026-12-03-2).
                            let unresolved_library = precise.is_none()
                                && own_trait.is_none()
                                && self.is_library_method(key);
                            if reached && !unresolved_library {
                                calls.push((key, expr.span));
                            }
                        }
                    }
                }
                // The arguments passed to the callee's non-escaping `dyn`
                // parameters: the resolved method's, else those of every
                // method of the name.
                match self.resolve_method_callee_key(expr) {
                    Some(key) => self.charge_dyn_args(&[key], args, 0, calls),
                    None => {
                        if let Some(keys) = method_sym.and_then(|m| self.method_name_index.get(&m))
                        {
                            self.charge_dyn_args(keys, args, 0, calls);
                        }
                    }
                }
                // unwrap() and expect() always panic on None/Err (F-057).
                if method_sym == Some(self.syms.unwrap) {
                    calls.push((self.syms.builtin_unwrap, expr.span));
                } else if method_sym == Some(self.syms.expect) {
                    calls.push((self.syms.builtin_expect, expr.span));
                }
                // Lowercase stdlib module aliases routed through `MethodCall`
                // syntax (`env.set(...)`, etc.). The parser produces a
                // `MethodCall` with `object = Identifier("env")` because the
                // module name is value-class — `Env.set(...)` would parse as
                // `Call(Path([Env, set]))` and route through `extract_callee_name`
                // above, but the lowercase form does not. Mirror the
                // typechecker's `infer_method_call` lowercase-module branch
                // (line ~8725) and the interpreter's `eval_method_call` alias
                // map by emitting the capitalized `Env.<method>` call key here
                // so seeded `inferred_effects` flow to the caller.
                if let ExprKind::Identifier(mod_name) = &object.kind {
                    // The lowercase ambient-module alias map, kept in step with
                    // the typechecker's (`method_identifier_receiver.rs`), the
                    // interpreter's, and codegen's `ambient_resource_for_alias`.
                    // Only `env` / `stdin` were routed before B-2026-08-23-8,
                    // so `fs.read_to_string(...)`, `clock.now()`,
                    // `rand.next_u64()` and the explicit `stdout.` / `stderr.`
                    // forms never reached their seeded keys at all.
                    //
                    // Receiver-keyed, NOT method-name-keyed: `lines` collides
                    // with `BufReader.lines` (`reads(FileSystem)`), so routing
                    // by receiver keeps `stdin.lines`'s `reads(Stdin), blocks`
                    // seed off File-backed readers. The capitalized forms
                    // (`Stdin.lines()`) already route via `extract_callee_name`.
                    // An unseeded method simply finds no entry, so listing a
                    // whole module here is inert for the ones with no effect.
                    let ambient = match mod_name.as_str() {
                        "env" => Some("Env"),
                        "clock" => Some("Clock"),
                        "rand" => Some("RandomSource"),
                        "stdin" => Some("Stdin"),
                        "stdout" => Some("Stdout"),
                        "stderr" => Some("Stderr"),
                        "fs" => Some("FileSystem"),
                        _ => None,
                    };
                    if let Some(res) = ambient {
                        calls.push((self.interner.dotted_str(res, method), expr.span));
                    }
                    if mod_name == "critical_section" {
                        // `critical_section.acquire()` → the dotted seed key
                        // (`writes(Hardware)`, seeded in
                        // `effectchecker.rs::seed_builtin_effects`). Receiver-
                        // keyed like `env`/`stdin` so the `Hardware` effect
                        // reaches the caller's inferred set.
                        calls.push((
                            self.interner.dotted_str("critical_section", method),
                            expr.span,
                        ));
                    }
                }
                // Stdlib methods whose effects are pre-seeded in inferred_effects.
                // Matched by method name (conservatively — no receiver type info
                // here; the seed list lives in the constructor's
                // `STDLIB_METHOD_MAP`). Conservative over-approximation is
                // acceptable; false negatives are not.
                //
                // Skipped when the typechecker resolved the call to a method
                // with a body, i.e. one the walker infers for itself: a user
                // type's own `send` or `recv` is not a channel operation, and
                // matching it by name gave it the channel's effects (B-2026-10-21-81).
                //
                // Skipped too when the typechecker resolved the call to a
                // concrete type's method that is not one of the seeded names:
                // `RequestBuilder.send` is not `Sender.send`, and charging it
                // `sends(Channel)` refused a client whose written clause names
                // only the network (B-2026-11-04-27). A trait-owned key still
                // takes the seeds, since the instance behind it is unknown.
                let resolved_to_body = precise.is_some_and(|k| self.method_bodies.contains_key(&k));
                let program_body = precise.is_some_and(|k| self.has_written_body(k));
                if !program_body {
                    // A method the library writes in Kāra is charged what
                    // its signature bounds (B-2026-11-23-17); a native one,
                    // what the library docs say it runs.
                    if !precise.is_some_and(|k| self.is_kara_library_method(k)) {
                        self.charge_elem_method(expr, object, method, args, calls);
                    }
                    let recv = self.sig_type_of(object.id);
                    if let Some(key) = precise {
                        self.charge_signature(
                            key,
                            recv.as_deref(),
                            None,
                            Some(expr.id),
                            args,
                            expr.span,
                            calls,
                        );
                    }
                    if let Some(recv) = recv.as_deref() {
                        let traits = self.receiver_traits(recv, bounds);
                        if !traits.is_empty() {
                            self.charge_provided_method(
                                recv, &traits, method, expr.id, expr.span, calls,
                            );
                        }
                    }
                }
                let resolved_elsewhere = |quals: &Vec<Symbol>| {
                    precise.is_some_and(|k| {
                        !quals.contains(&k)
                            && !self
                                .interner
                                .resolve(k)
                                .rsplit_once('.')
                                .is_some_and(|(o, _)| self.trait_names.contains(o))
                    })
                };
                //
                // Skipped as well for an ambient module's method (`fs.write`),
                // which the alias map above routed to its own key.
                // And for a `.clone()` whose receiver's closed type copies
                // no buffer: the `Map.clone` seed a tuple of numbers took by
                // name is charged by type now, below (B-2026-11-25-51).
                let clone_free =
                    method.as_str() == "clone" && self.clone_free_nodes.contains(&object.id);
                if let Some(quals) = method_sym
                    .filter(|_| !resolved_to_body && !through_dyn && !ambient_routed && !clone_free)
                    .and_then(|m| self.stdlib_method_seeds.get(&m))
                    .filter(|q| !resolved_elsewhere(q))
                {
                    for &qualified in quals {
                        calls.push((qualified, expr.span));
                    }
                }
                // B-2026-11-04-28: `collect`, `to_vec` and `to_string` build a
                // new heap value whatever the receiver. The library bodies do
                // not show it: `collect` is the `Iterator` default, copied into
                // each impl, and hands off through a `FromIterator` bound;
                // `to_vec` and `to_string` are built in. Charged by name, so a
                // program method of the same name is over-approximated, the
                // direction the name-matched seeds above already take.
                if matches!(method.as_str(), "collect" | "to_vec" | "to_string") {
                    calls.push((self.syms.builtin_heap_alloc, expr.span));
                }
                // `.clone()` of a `String`, a collection or a derived-`Clone`
                // value holding one copies its buffer; `Option[ref T]`'s
                // `.cloned()` clones the `T` (B-2026-11-25-51). Keyed on the
                // receiver's type, so a `Copy` or counted clone stays free,
                // and skipped for a program `clone` with a body, which is
                // inferred from it.
                if !program_body
                    && ((method.as_str() == "clone" && self.clone_alloc_nodes.contains(&object.id))
                        || (method.as_str() == "cloned"
                            && self.cloned_alloc_nodes.contains(&object.id)))
                {
                    calls.push((self.syms.builtin_heap_alloc, expr.span));
                }
                // Fallible-allocation instance companions (phase-8-stdlib-floor
                // item 2) — `try_push` / `try_insert` / `try_clone` / … carry
                // `allocates(Heap)`, like their panicking counterparts. Matched
                // by name (conservative over-approximation, consistent with the
                // map above) and routed to the seeded `TRY_ALLOC_EFFECT_KEY`.
                if crate::fallible_alloc::instance_companion_base(method).is_some() {
                    calls.push((self.syms.try_alloc, expr.span));
                }
                // `f.trunc_to_<intN>()` carries `panics` (the trapping float→int
                // form — phase-8 cast slice 2). Matched by name prefix: no
                // non-float type carries a `trunc_to_*` method, so a
                // receiver-type check is unnecessary (and conservative
                // over-approximation is acceptable here anyway). Routed to the
                // `float.trunc_to_int` key seeded in `seed_builtin_effects`.
                if let Some(suffix) = method.as_str().strip_prefix("trunc_to_") {
                    if crate::numeric_conv::is_int_target(suffix) {
                        calls.push((self.syms.float_trunc_to_int, expr.span));
                    }
                }
                // Function-reference argument propagation, mirror of the
                // `Call` branch above. When the resolved `Type.method` callee
                // is `with _`-polymorphic (or transitively calls a `with _`
                // function), every named-fn argument contributes its effects
                // directly so the caller's inferred set covers the closure
                // performed via the function reference. Without this, a public
                // method like `Runner.run_each(write_log)` would infer no
                // effects through `write_log` even though `run_each` calls
                // it with `with E`.
                if let Some(callee_key) = self.resolve_method_callee_key(expr) {
                    if self.is_polymorphic_callee(callee_key)
                        || self.calls_polymorphic.contains(&callee_key)
                    {
                        for arg in args {
                            if let ExprKind::Identifier(arg_name) = &arg.value.kind {
                                if let Some(sym) = self.user_function_sym(arg_name) {
                                    calls.push((sym, arg.value.span));
                                }
                            }
                        }
                    }
                }
                // The receiver may be taken `mut ref`, and a `mut` argument
                // is.
                self.charge_index_writes(object, calls);
                for arg in args.iter().filter(|a| a.mut_marker) {
                    self.charge_index_writes(&arg.value, calls);
                }
                self.collect_calls_in_expr(object, calls, bounds);
                for arg in args {
                    self.collect_calls_in_expr(&arg.value, calls, bounds);
                }
            }
            ExprKind::Binary { left, op, right } => {
                // An operator on a program impl the lowering did not rewrite
                // (its operands differ in type, or it is `==` on a type with
                // no `Eq`) calls that impl (B-2026-10-29-51).
                self.charge_operator(expr.id, expr.span, calls);
                self.charge_param_operator(left, binary_methods(op), expr.span, calls, bounds);
                // A comparison of built-in types, or through a derived impl,
                // compares what they hold.
                let compares = match op {
                    BinOp::Eq | BinOp::NotEq => Some(ElemTrait::Eq),
                    BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq => {
                        Some(ElemTrait::PartialOrd)
                    }
                    _ => None,
                };
                if let Some(tr) = compares {
                    let side = [left, right]
                        .into_iter()
                        .find(|e| self.elem_impls.contains_key(&e.id))
                        .filter(|e| !self.typeparam_nodes.contains_key(&e.id));
                    if let Some(side) = side {
                        self.charge_elem(side.id, &[tr], expr.span, calls);
                        // Two tables are equal when each key of one is found
                        // in the other.
                        if tr == ElemTrait::Eq {
                            self.charge_elem_keys(side.id, expr.span, calls);
                        }
                    }
                }
                self.collect_calls_in_expr(left, calls, bounds);
                self.collect_calls_in_expr(right, calls, bounds);
                if matches!(op, BinOp::Div | BinOp::Mod) {
                    calls.push((self.syms.builtin_div_rem, expr.span));
                } else if matches!(
                    op,
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Shl | BinOp::Shr
                ) && self.int_nodes.contains(&left.id)
                {
                    // An integer operator the lowering left in place
                    // (B-2026-11-04-29).
                    calls.push((self.syms.builtin_int_overflow, expr.span));
                }
            }
            ExprKind::Pipe { left, right } => {
                self.collect_calls_in_expr(left, calls, bounds);
                self.collect_calls_in_expr(right, calls, bounds);
            }
            ExprKind::Unary { operand, op } => {
                self.charge_operator(expr.id, expr.span, calls);
                let method: &[&str] = match op {
                    UnaryOp::Neg => &["neg"],
                    UnaryOp::BitNot => &["not"],
                    _ => &[],
                };
                self.charge_param_operator(operand, method, expr.span, calls, bounds);
                if matches!(op, UnaryOp::MutRef) {
                    self.charge_index_writes(operand, calls);
                }
                self.collect_calls_in_expr(operand, calls, bounds);
                if matches!(op, UnaryOp::Neg) && self.int_nodes.contains(&operand.id) {
                    calls.push((self.syms.builtin_int_overflow, expr.span));
                }
            }
            // B-2026-08-30-35 — an f-string INTERPOLATION HOLE is a real
            // sub-expression, not part of the literal. It sat in the leaf list
            // below, so `println(f"{touch()}")` contributed nothing to the
            // enclosing function's inferred set while the `let`-hoisted spelling
            // of the same call contributed `writes(Db)` — and a DECLARED effect
            // was dropped exactly as readily as an inferred `panics`.
            //
            // Public-fn effect verification checks against this set, so a
            // function whose only effectful call sat in a hole passed with an
            // under-declared row: a hole in the effect system's headline
            // guarantee rather than a cosmetic gap.
            //
            // The concurrency analysis reads holes through its OWN walker
            // (`concurrency/effects_collect.rs`), which already descends here —
            // measured, not assumed: two statements whose holes hide the same
            // resource are correctly refused a parallel group, and two hiding
            // DISTINCT resources are correctly given one. So auto-par was never
            // misled by this, and the shape of that walker's arm is what this
            // one mirrors.
            ExprKind::InterpolatedStringLit(parts) => {
                let mut holes = false;
                for part in parts {
                    if let crate::ast::ParsedInterpolationPart::Expr(inner, spec) = part {
                        holes = true;
                        // A hole renders through `Display`, `{x:?}` through
                        // `Debug`.
                        let tr = match spec.as_deref().is_some_and(|s| s.ends_with('?')) {
                            true => ElemTrait::Debug,
                            false => ElemTrait::Display,
                        };
                        if !self.typeparam_nodes.contains_key(&inner.id) {
                            self.charge_elem(inner.id, &[tr], expr.span, calls);
                        }
                        self.collect_calls_in_expr(inner, calls, bounds);
                    }
                }
                // Formatting a hole builds a `String` (B-2026-11-04-28).
                if holes {
                    calls.push((self.syms.builtin_heap_alloc, expr.span));
                }
            }
            ExprKind::Block(block) | ExprKind::Comptime(block) => {
                for stmt in &block.stmts {
                    self.collect_calls_in_stmt(stmt, calls, bounds);
                }
                if let Some(ref e) = block.final_expr {
                    self.collect_calls_in_expr(e, calls, bounds);
                }
            }
            ExprKind::If {
                condition,
                then_block,
                else_branch,
            } => {
                self.collect_calls_in_expr(condition, calls, bounds);
                let block_calls = self.collect_calls_in_block(then_block, bounds);
                calls.extend(block_calls);
                if let Some(ref e) = else_branch {
                    self.collect_calls_in_expr(e, calls, bounds);
                }
            }
            ExprKind::IfLet {
                value,
                then_block,
                else_branch,
                ..
            } => {
                self.collect_calls_in_expr(value, calls, bounds);
                let block_calls = self.collect_calls_in_block(then_block, bounds);
                calls.extend(block_calls);
                if let Some(ref e) = else_branch {
                    self.collect_calls_in_expr(e, calls, bounds);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                self.collect_calls_in_expr(scrutinee, calls, bounds);
                for arm in arms {
                    if let Some(guard) = &arm.guard {
                        self.collect_calls_in_expr(guard, calls, bounds);
                    }
                    self.collect_calls_in_expr(&arm.body, calls, bounds);
                }
            }
            ExprKind::While {
                condition, body, ..
            } => {
                self.collect_calls_in_expr(condition, calls, bounds);
                let block_calls = self.collect_calls_in_block(body, bounds);
                calls.extend(block_calls);
            }
            ExprKind::For { iterable, body, .. } => {
                // The loop calls the iterator's `next` (B-2026-11-23-17),
                // a library iterator's own effects included (B-2026-12-02-227).
                if let Some(ty) = self.sig_type_of(iterable.id) {
                    let mut head = &*ty;
                    while let crate::typechecker::Type::Ref(inner)
                    | crate::typechecker::Type::MutRef(inner) = head
                    {
                        head = inner;
                    }
                    if let crate::typechecker::Type::Named { name, .. } = head {
                        if let Some(key) = super::effectful_library_iteration(name) {
                            calls.push((self.interner.intern(key), iterable.span));
                        }
                    }
                    self.charge_trait_bound(&ty, "Iterator", iterable.span, calls);
                }
                self.collect_calls_in_expr(iterable, calls, bounds);
                let block_calls = self.collect_calls_in_block(body, bounds);
                calls.extend(block_calls);
            }
            ExprKind::WhileLet { value, body, .. } => {
                self.collect_calls_in_expr(value, calls, bounds);
                let block_calls = self.collect_calls_in_block(body, bounds);
                calls.extend(block_calls);
            }
            ExprKind::Loop { body, .. }
            | ExprKind::Unsafe(body)
            | ExprKind::Try(body)
            | ExprKind::Seq(body)
            | ExprKind::Par(body) => {
                let block_calls = self.collect_calls_in_block(body, bounds);
                calls.extend(block_calls);
            }
            ExprKind::LabeledBlock { body, .. } => {
                let block_calls = self.collect_calls_in_block(body, bounds);
                calls.extend(block_calls);
            }
            ExprKind::Lock { body, .. } => {
                let block_calls = self.collect_calls_in_block(body, bounds);
                calls.extend(block_calls);
            }
            ExprKind::Closure { body, .. } => {
                self.collect_calls_in_expr(body, calls, bounds);
            }
            ExprKind::Return(Some(inner)) => {
                self.collect_calls_in_expr(inner, calls, bounds);
            }
            ExprKind::Question(inner) => {
                // A `?` whose error converts through a program `From` impl
                // calls its `from`, whose effects are the enclosing
                // function's (design.md §10, B-2026-11-04-18).
                self.charge_operator(expr.id, expr.span, calls);
                self.collect_calls_in_expr(inner, calls, bounds);
            }
            ExprKind::Break {
                value: Some(inner), ..
            } => {
                self.collect_calls_in_expr(inner, calls, bounds);
            }
            ExprKind::FieldAccess { object, field } => {
                self.collect_calls_in_expr(object, calls, bounds);
                // `fs.read_to_string` named as a value: a module's (or a
                // type's) function, whose effects the value carries
                // (design.md § Function values, B-2026-12-03-49).
                if let ExprKind::Identifier(m) = &object.kind {
                    if let Some(key) = self.fn_value_key(m, field) {
                        calls.push((key, expr.span));
                    }
                }
                // A read, write or loan of a `shared` value's flagged field
                // checks or takes its borrow flag, which panics when another
                // handle holds it (B-2026-11-19-21).
                let flagged = self
                    .flag_objects
                    .get(&object.id)
                    .and_then(|s| self.flagged_fields.get(s))
                    .is_some_and(|fields| fields.contains(field.as_str()));
                if flagged {
                    calls.push((self.syms.builtin_borrow_flag, expr.span));
                }
            }
            ExprKind::TupleIndex { object, .. } => {
                self.collect_calls_in_expr(object, calls, bounds);
            }
            ExprKind::Index { object, index } => {
                // `c[k]` on a program type runs its `index`, `index_mut`
                // or `index_set`.
                self.charge_operator(expr.id, expr.span, calls);
                self.charge_param_operator(
                    object,
                    &["index", "index_mut", "index_set"],
                    expr.span,
                    calls,
                    bounds,
                );
                // `m[k]` on a keyed collection looks its key up.
                self.charge_elem_keys(object.id, expr.span, calls);
                self.collect_calls_in_expr(object, calls, bounds);
                self.collect_calls_in_expr(index, calls, bounds);
                // Indexing with [] calls Index::index which has panics effect
                // (can panic on out-of-bounds). Use .get() for fallible access.
                // `with_provider[R]` names a resource, and indexes nothing
                // (B-2026-11-17-16).
                if !matches!(&object.kind, ExprKind::Identifier(n) if n == "with_provider") {
                    calls.push((self.syms.builtin_index, expr.span));
                }
            }
            ExprKind::Tuple(exprs) => {
                for e in exprs {
                    self.collect_calls_in_expr(e, calls, bounds);
                }
            }
            ExprKind::MapLiteral { entries, .. } => {
                // A `Map` / `SortedMap` literal builds a heap table
                // (B-2026-11-04-28).
                calls.push((self.syms.builtin_heap_alloc, expr.span));
                // ...and files each key by its `hash` and `eq`, or its `cmp`.
                self.charge_elem_keys(expr.id, expr.span, calls);
                for (key, val) in entries {
                    self.collect_calls_in_expr(key, calls, bounds);
                    self.collect_calls_in_expr(val, calls, bounds);
                }
            }
            ExprKind::StructLiteral {
                path,
                fields,
                spread,
                ..
            } => {
                let name = path.last().map(String::as_str).unwrap_or_default();
                for f in fields {
                    // A closure stored into a slot whose type carries an
                    // effect clause performs none of its effects here: the
                    // slot's type states them, and a call through it is
                    // charged them (design.md §12, B-2026-11-19-22).
                    // A slot whose clause names the struct's effect
                    // variable is charged where the value flows instead
                    // (`stored_fn_values`, B-2026-12-03-61): a call
                    // through it is charged only when its type spells the
                    // set.
                    let var_slot = self.type_effect_var(name).is_some_and(|v| {
                        self.struct_field_type(name, &f.name)
                            .is_some_and(|t| super::effect_vars::mentions_var(&t, &v))
                    });
                    if self
                        .clause_slots
                        .iter()
                        .any(|(n, fn_)| n == name && fn_ == &f.name)
                        && !self.kept_stores.contains(&expr.id)
                        && !var_slot
                    {
                        self.collect_calls_storing_closures(&f.value, calls, bounds);
                    } else {
                        self.collect_calls_in_expr(&f.value, calls, bounds);
                    }
                }
                if let Some(ref s) = spread {
                    self.collect_calls_in_expr(s, calls, bounds);
                }
            }
            ExprKind::Cast { expr: inner, ty } => {
                // `x as Refined` is a refinement assertion — a runtime
                // predicate check that panics on failure (design.md §
                // Refinement Types, "`as` disambiguation rule"). Attribute
                // the synthetic `__builtin_refinement_assert` callee so the
                // `panics` effect propagates to the enclosing function.
                // Numeric / pointer / other casts carry no effect.
                if self.cast_target_is_refinement(ty) {
                    calls.push((self.syms.builtin_refinement_assert, expr.span));
                }
                self.collect_calls_in_expr(inner, calls, bounds);
            }
            ExprKind::Range { start, end, .. } => {
                if let Some(s) = start {
                    self.collect_calls_in_expr(s, calls, bounds);
                }
                if let Some(e) = end {
                    self.collect_calls_in_expr(e, calls, bounds);
                }
            }
            ExprKind::Path { segments, .. } => {
                // A path like Foo::bar used as a value — could be a function
                // reference. Non-inserting probe: every `method_bodies` key is
                // minted through `Interner::dotted`, so the pair cache is
                // authoritative; bare `function_bodies` names can never equal
                // a dotted composite, so that half of the old check was
                // vacuous and is dropped.
                if segments.len() == 2 {
                    if let Some(key) = self.fn_value_key(&segments[0], &segments[1]) {
                        calls.push((key, expr.span));
                    }
                }
            }
            ExprKind::OptionalChain { object, args, .. } => {
                self.collect_calls_in_expr(object, calls, bounds);
                if let Some(args) = args {
                    for arg in args {
                        self.collect_calls_in_expr(&arg.value, calls, bounds);
                    }
                }
            }
            ExprKind::NilCoalesce { left, right } => {
                self.collect_calls_in_expr(left, calls, bounds);
                self.collect_calls_in_expr(right, calls, bounds);
            }
            ExprKind::ArrayLiteral(elements) => {
                for e in elements {
                    self.collect_calls_in_expr(e, calls, bounds);
                }
                // `let v: Vec[i64] = [1, 2]` builds a heap `Vec`; a fixed
                // `Array` does not (B-2026-11-04-28).
                if self.heap_nodes.contains(&expr.id) {
                    calls.push((self.syms.builtin_heap_alloc, expr.span));
                }
                // A literal typed `Set` or `SortedSet` files its elements.
                self.charge_elem_keys(expr.id, expr.span, calls);
            }
            ExprKind::RepeatLiteral {
                value,
                count,
                type_name,
            } => {
                self.collect_calls_in_expr(value, calls, bounds);
                self.collect_calls_in_expr(count, calls, bounds);
                // `[v; n]` clones a `v` that is not `Copy` (design.md
                // § Array literals).
                self.charge_elem(value.id, &[ElemTrait::Clone], expr.span, calls);
                if type_name.as_deref() == Some("Vec") || self.heap_nodes.contains(&expr.id) {
                    calls.push((self.syms.builtin_heap_alloc, expr.span));
                }
            }
            ExprKind::PrefixCollectionLiteral { items, type_name } => {
                if type_name != "Array" {
                    calls.push((self.syms.builtin_heap_alloc, expr.span));
                }
                self.charge_elem_keys(expr.id, expr.span, calls);
                for e in items {
                    self.collect_calls_in_expr(e, calls, bounds);
                }
            }
            ExprKind::Providers { bindings, body } => {
                for b in bindings {
                    self.provider_regions
                        .borrow_mut()
                        .push((body.span, b.resource.clone()));
                    // Phase-10 target gate: record the binding as a
                    // synthetic pseudo-call (same trick as the
                    // `__modbind_*` keys) so the gate pass can recover
                    // per-function provider bindings from the existing
                    // call collection. Real consumers are unaffected:
                    // `build_call_graph` filters to known fn names and
                    // `get_callee_effects` misses harmlessly.
                    calls.push((
                        self.interner
                            .intern(&format!("__providers_bind::{}", b.resource)),
                        b.resource_span,
                    ));
                    self.collect_calls_in_expr(&b.value, calls, bounds);
                }
                let block_calls = self.collect_calls_in_block(body, bounds);
                calls.extend(block_calls);
            }
            // Leaf expressions — no calls to collect
            ExprKind::Identifier(_)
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
}

/// The trait methods a binary operator may call on a value of a type
/// parameter (design.md § Operator traits, § Comparison Traits).
fn binary_methods(op: &BinOp) -> &'static [&'static str] {
    match op {
        BinOp::Add => &["add"],
        BinOp::Sub => &["sub"],
        BinOp::Mul => &["mul"],
        BinOp::Div => &["div"],
        BinOp::Mod => &["rem"],
        BinOp::BitAnd => &["bitand"],
        BinOp::BitOr => &["bitor"],
        BinOp::BitXor => &["bitxor"],
        BinOp::Shl => &["shl"],
        BinOp::Shr => &["shr"],
        BinOp::Eq => &["eq"],
        BinOp::NotEq => &["eq", "ne"],
        BinOp::Lt => &["partial_cmp", "cmp", "lt"],
        BinOp::LtEq => &["partial_cmp", "cmp", "le"],
        BinOp::Gt => &["partial_cmp", "cmp", "gt"],
        BinOp::GtEq => &["partial_cmp", "cmp", "ge"],
        BinOp::And | BinOp::Or | BinOp::Range | BinOp::RangeInclusive => &[],
    }
}

/// The same for a compound assignment: `a += b` is `a = a + b`.
fn compound_methods(op: &CompoundOp) -> &'static [&'static str] {
    match op {
        CompoundOp::Add => &["add"],
        CompoundOp::Sub => &["sub"],
        CompoundOp::Mul => &["mul"],
        CompoundOp::Div => &["div"],
        CompoundOp::Mod => &["rem"],
        CompoundOp::BitAnd => &["bitand"],
        CompoundOp::BitOr => &["bitor"],
        CompoundOp::BitXor => &["bitxor"],
        CompoundOp::Shl => &["shl"],
        CompoundOp::Shr => &["shr"],
    }
}

/// The root position of an effect no parameter roots (in a clause that
/// also names the resource bare).
pub(crate) const UNROOTED: u32 = u32::MAX;

/// Per effect on a channel or a child's pipe, the positions it is rooted
/// at: `0` the receiver, `i + 1` the `i`th parameter.
pub(crate) type ValueRoots = FxHashMap<Effect, Vec<u32>>;

/// The resources an effect on which is keyed by the value it acts on, with
/// no capability behind it: a channel, a child's pipe. Effects on a
/// function's own such values are not its effects (design.md
/// § Value-rooted resources).
pub(crate) fn is_value_class(resource: &str) -> bool {
    resource == crate::ast::CHANNEL_RESOURCE_CANONICAL || resource == "ChildPipe"
}

/// What a value is rooted at, as far as the body shows: the enclosing
/// function's parameters at `Known` positions (none: its own locals and
/// temporaries), or `Unknown` (a module binding, a closure's parameter, a
/// value out of a branch).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Root {
    Known(Vec<u32>),
    Unknown,
}

impl Root {
    fn join(&mut self, other: &Root) -> bool {
        match (&mut *self, other) {
            (Root::Unknown, _) => false,
            (_, Root::Unknown) => {
                *self = Root::Unknown;
                true
            }
            (Root::Known(a), Root::Known(b)) => {
                let mut grew = false;
                for p in b {
                    if !a.contains(p) {
                        a.push(*p);
                        grew = true;
                    }
                }
                a.sort_unstable();
                grew
            }
        }
    }
}

/// The names an expression's value may come from, before the bindings are
/// solved.
#[derive(Clone, Debug, Default)]
struct Src {
    unknown: bool,
    vars: Vec<String>,
    /// Names called as functions: a local one is a closure, whose result is
    /// unknown.
    callees: Vec<String>,
}

/// A call before the bindings are solved: its span, whether it is written
/// as a method call, and its receiver's and arguments' sources.
type RawShape = (SpanKey, bool, Option<Src>, Option<Vec<Src>>);

impl Src {
    fn unknown() -> Self {
        Src {
            unknown: true,
            ..Src::default()
        }
    }
    fn join(&mut self, other: Src) {
        self.unknown |= other.unknown;
        self.vars.extend(other.vars);
        self.callees.extend(other.callees);
    }
}

/// One call's receiver and arguments, by root.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CallShape {
    /// Called as `recv.m(..)` (or the loop's `next` on its iterable).
    method_syntax: bool,
    recv: Option<Root>,
    /// `None` when an argument is labelled, so positions are not known.
    args: Option<Vec<Root>>,
}

/// The call shapes of a body, by call span.
pub(crate) type CallShapes = FxHashMap<SpanKey, CallShape>;

/// What a call contributes of one callee effect rooted at its positions.
enum Contribution {
    /// The positions hold the caller's own values: nothing.
    Drop,
    /// The caller's parameters at these positions root it.
    Rooted(Vec<u32>),
    Unrooted,
}

impl<'a> super::EffectChecker<'a> {
    /// The value roots of `callee` that its effect set as callers see it
    /// ([`Self::callee_effect_sets`]) carries.
    fn callee_value_roots(&self, callee: Symbol) -> Option<&ValueRoots> {
        if self.observability.contains(&callee) {
            return None;
        }
        let is_pub = self
            .function_visibility
            .get(&callee)
            .copied()
            .unwrap_or(false);
        if is_pub {
            match self.declared_effects.get(&callee) {
                Some(DeclaredEffects::Explicit(_)) => self.declared_value_roots.get(&callee),
                Some(DeclaredEffects::Polymorphic) => self.inferred_value_roots.get(&callee),
                Some(DeclaredEffects::None) | None if self.public_is_inferred(callee) => {
                    self.inferred_value_roots.get(&callee)
                }
                _ => None,
            }
        } else {
            self.inferred_value_roots.get(&callee)
        }
    }

    /// The call shapes of `fn_name`'s body, computed once.
    pub(crate) fn call_shapes_of(&self, fn_name: Symbol) -> Option<std::rc::Rc<CallShapes>> {
        if let Some(shapes) = self.call_shapes.borrow().get(&fn_name) {
            return Some(shapes.clone());
        }
        let func = self
            .function_bodies
            .get(&fn_name)
            .or_else(|| self.method_bodies.get(&fn_name))?;
        let shapes = std::rc::Rc::new(self.compute_call_shapes(func));
        self.call_shapes
            .borrow_mut()
            .insert(fn_name, shapes.clone());
        Some(shapes)
    }

    /// The names an expression's value may come from. A value of a plain
    /// type carries no root.
    fn value_src(&self, e: &Expr) -> Src {
        if self.plain_nodes.contains(&e.id) {
            return Src::default();
        }
        let union = |items: &mut dyn Iterator<Item = &Expr>| {
            let mut out = Src::default();
            for i in items {
                out.join(self.value_src(i));
            }
            out
        };
        match &e.kind {
            ExprKind::Integer(..)
            | ExprKind::Float(..)
            | ExprKind::CharLit(_)
            | ExprKind::ByteLit(_)
            | ExprKind::StringLit(_)
            | ExprKind::InterpolatedStringLit(_)
            | ExprKind::CStringLit { .. }
            | ExprKind::ByteStringLit(_)
            | ExprKind::Bool(_)
            | ExprKind::Binary { .. }
            | ExprKind::Range { .. } => Src::default(),
            ExprKind::Identifier(n) => Src {
                vars: vec![n.clone()],
                ..Src::default()
            },
            ExprKind::SelfValue => Src {
                vars: vec!["self".to_string()],
                ..Src::default()
            },
            ExprKind::FieldAccess { object, .. }
            | ExprKind::TupleIndex { object, .. }
            | ExprKind::Index { object, .. } => self.value_src(object),
            ExprKind::Unary { operand, .. } => self.value_src(operand),
            ExprKind::Question(inner) | ExprKind::Cast { expr: inner, .. } => self.value_src(inner),
            ExprKind::MethodCall { object, args, .. } => {
                let mut out = self.value_src(object);
                out.join(union(&mut args.iter().map(|a| &a.value)));
                out
            }
            ExprKind::OptionalChain { object, args, .. } => {
                let mut out = self.value_src(object);
                if let Some(args) = args {
                    out.join(union(&mut args.iter().map(|a| &a.value)));
                }
                out
            }
            ExprKind::Call { callee, args } => {
                let mut out = union(&mut args.iter().map(|a| &a.value));
                match &callee.kind {
                    ExprKind::Identifier(n) => out.callees.push(n.clone()),
                    ExprKind::Path { .. } => {}
                    _ => out.unknown = true,
                }
                out
            }
            ExprKind::NilCoalesce { left, right } => {
                let mut out = self.value_src(left);
                out.join(self.value_src(right));
                out
            }
            ExprKind::Tuple(items)
            | ExprKind::ArrayLiteral(items)
            | ExprKind::PrefixCollectionLiteral { items, .. } => union(&mut items.iter()),
            ExprKind::StructLiteral { fields, spread, .. } => {
                let mut out = union(&mut fields.iter().map(|f| &f.value));
                if let Some(s) = spread {
                    out.join(self.value_src(s));
                }
                out
            }
            ExprKind::MapLiteral { entries, .. } => {
                union(&mut entries.iter().flat_map(|(k, v)| [k, v]))
            }
            _ => Src::unknown(),
        }
    }

    /// Every call's receiver and arguments in `func`'s body, by root: the
    /// bindings are solved together, flow-insensitively, so a name is
    /// rooted at whatever any of its bindings (or what a call stores into
    /// it) may hold.
    fn compute_call_shapes(&self, func: &Function) -> CallShapes {
        // The parameters' positions.
        let mut params: FxHashMap<String, u32> = FxHashMap::default();
        if func.self_param.is_some() {
            params.insert("self".to_string(), 0);
        }
        for (i, p) in func.params.iter().enumerate() {
            for n in p.pattern.binding_names() {
                params.insert(n, i as u32 + 1);
            }
        }
        // Each local name with the sources of what it is bound to.
        let mut binds: Vec<(String, Src)> = Vec::new();
        let bind = |names: Vec<String>, src: &Src, binds: &mut Vec<(String, Src)>| {
            for n in names {
                binds.push((n, src.clone()));
            }
        };
        // The variable a place is rooted at: `x` in `x.f[i]`.
        fn base_var(e: &Expr) -> Option<String> {
            match &e.kind {
                ExprKind::Identifier(n) => Some(n.clone()),
                ExprKind::SelfValue => Some("self".to_string()),
                ExprKind::FieldAccess { object, .. }
                | ExprKind::TupleIndex { object, .. }
                | ExprKind::Index { object, .. }
                | ExprKind::Unary {
                    operand: object, ..
                } => base_var(object),
                _ => None,
            }
        }
        crate::span_visitor::for_each_stmt_in_block(&func.body, &mut |s: &Stmt| match &s.kind {
            StmtKind::Let { pattern, value, .. } | StmtKind::LetElse { pattern, value, .. } => {
                bind(pattern.binding_names(), &self.value_src(value), &mut binds);
            }
            StmtKind::LetUninit { .. } => {}
            StmtKind::Assign { target, value } | StmtKind::CompoundAssign { target, value, .. } => {
                if let Some(v) = base_var(target) {
                    bind(vec![v], &self.value_src(value), &mut binds);
                }
            }
            _ => {}
        });
        let mut raw: Vec<RawShape> = Vec::new();
        crate::span_visitor::for_each_expr_in_block(&func.body, &mut |e: &Expr| {
            let args_src = |args: &[CallArg]| -> Option<Vec<Src>> {
                if args.iter().any(|a| a.label.is_some()) {
                    return None;
                }
                Some(args.iter().map(|a| self.value_src(&a.value)).collect())
            };
            match &e.kind {
                ExprKind::IfLet { pattern, value, .. }
                | ExprKind::WhileLet { pattern, value, .. } => {
                    bind(pattern.binding_names(), &self.value_src(value), &mut binds);
                }
                ExprKind::For {
                    pattern, iterable, ..
                } => {
                    let src = self.value_src(iterable);
                    bind(pattern.binding_names(), &src, &mut binds);
                    raw.push((
                        SpanKey::from_span(&iterable.span),
                        true,
                        Some(src),
                        Some(vec![]),
                    ));
                }
                ExprKind::Match { scrutinee, arms } => {
                    let src = self.value_src(scrutinee);
                    for arm in arms {
                        bind(arm.pattern.binding_names(), &src, &mut binds);
                    }
                }
                ExprKind::Closure { params, .. } => {
                    for p in params {
                        bind(p.pattern.binding_names(), &Src::unknown(), &mut binds);
                    }
                }
                ExprKind::Lock {
                    mutex,
                    alias: Some(alias),
                    ..
                } => {
                    bind(vec![alias.clone()], &self.value_src(mutex), &mut binds);
                }
                ExprKind::MethodCall { object, args, .. } => {
                    let args = args_src(args);
                    // What a call stores into its receiver: a handle pushed
                    // onto a local `Vec` is rooted where it came from.
                    if let (Some(v), Some(srcs)) = (base_var(object), args.as_ref()) {
                        let mut all = Src::default();
                        for s in srcs {
                            all.join(s.clone());
                        }
                        bind(vec![v], &all, &mut binds);
                    }
                    raw.push((
                        SpanKey::from_span(&e.span),
                        true,
                        Some(self.value_src(object)),
                        args,
                    ));
                }
                ExprKind::Call { args, .. } => {
                    let srcs = args_src(args);
                    // And into an argument passed `mut`.
                    if let Some(srcs) = srcs.as_ref() {
                        for (i, a) in args.iter().enumerate() {
                            if !a.mut_marker {
                                continue;
                            }
                            if let Some(v) = base_var(&a.value) {
                                let mut others = Src::default();
                                for (j, s) in srcs.iter().enumerate() {
                                    if j != i {
                                        others.join(s.clone());
                                    }
                                }
                                bind(vec![v], &others, &mut binds);
                            }
                        }
                    }
                    raw.push((SpanKey::from_span(&e.span), false, None, srcs));
                }
                _ => {}
            }
        });
        // Solve: a parameter is rooted at itself, a local at what its
        // bindings hold, anything else (a module binding) is unknown.
        let mut env: FxHashMap<String, Root> = FxHashMap::default();
        for (n, &p) in &params {
            env.insert(n.clone(), Root::Known(vec![p]));
        }
        for (n, _) in &binds {
            env.entry(n.clone()).or_insert(Root::Known(Vec::new()));
        }
        let resolve = |src: &Src, env: &FxHashMap<String, Root>| -> Root {
            if src.unknown || src.callees.iter().any(|c| env.contains_key(c)) {
                return Root::Unknown;
            }
            let mut out = Root::Known(Vec::new());
            for v in &src.vars {
                match env.get(v) {
                    Some(r) => {
                        out.join(r);
                    }
                    None => return Root::Unknown,
                }
            }
            out
        };
        loop {
            let mut changed = false;
            for (n, src) in &binds {
                let r = resolve(src, &env);
                if let Some(slot) = env.get_mut(n) {
                    changed |= slot.join(&r);
                }
            }
            if !changed {
                break;
            }
        }
        let mut shapes = CallShapes::default();
        for (key, method_syntax, recv, args) in raw {
            let shape = CallShape {
                method_syntax,
                recv: recv.map(|s| resolve(&s, &env)),
                args: args.map(|a| a.iter().map(|s| resolve(s, &env)).collect()),
            };
            // A loop's iterable may be a call itself: that call's own shape
            // is the one at its span.
            shapes.entry(key).or_insert(shape);
        }
        shapes
    }

    /// What the call `shape` to `callee` contributes of an effect `callee`
    /// roots at `positions`.
    fn rooted_contribution(
        &self,
        callee: Symbol,
        shape: &CallShape,
        positions: &[u32],
    ) -> Contribution {
        // Which call position a callee position is: the receiver of a
        // method-syntax call, else the arguments, with `Type.m(recv, ..)`
        // passing the receiver first.
        let has_self = self
            .method_bodies
            .get(&callee)
            .or_else(|| self.function_bodies.get(&callee))
            .map(|f| f.self_param.is_some());
        let mut root = Root::Known(Vec::new());
        for &p in positions {
            let at = if shape.method_syntax {
                if p == 0 {
                    shape.recv.clone()
                } else {
                    shape
                        .args
                        .as_ref()
                        .and_then(|a| a.get(p as usize - 1).cloned())
                }
            } else {
                match has_self {
                    Some(true) => shape.args.as_ref().and_then(|a| a.get(p as usize).cloned()),
                    Some(false) if p > 0 => shape
                        .args
                        .as_ref()
                        .and_then(|a| a.get(p as usize - 1).cloned()),
                    _ => None,
                }
            };
            root.join(&at.unwrap_or(Root::Unknown));
        }
        match root {
            Root::Unknown => Contribution::Unrooted,
            Root::Known(ps) if ps.is_empty() => Contribution::Drop,
            Root::Known(ps) => Contribution::Rooted(ps),
        }
    }
}
