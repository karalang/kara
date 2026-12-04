//! Sound effects on resolved calls (redesign C10, REDESIGN_PROPOSAL §4.10),
//! with the value-keyed ordering of D6 (DESIGN_REVIEW_2026-10-07).
//!
//! The pass runs over elaborated MIR, where every call names its callee
//! instance and every drop is an explicit terminator, so the four defaults
//! the legacy checker gets wrong are decided here by construction:
//!
//! 1. **Unknown callees have every effect.** A `Call` whose function is not
//!    a `FnDef` constant, a `FnDef` with no body and no native entry (an
//!    `extern` fn with no effect clause; one with a clause has what it
//!    declares, none if it is `pure`), and a library native missing from
//!    [`native_effects`] all give [`EffectSet::unknown`].
//!    The exception is a call through a function-typed *parameter* (core
//!    §12): the body records [`EffectSet::calls`] for it, and each caller
//!    substitutes the effects of the function it passes, the way keys are
//!    substituted. A call through a field or a local holding a function
//!    value is unknown.
//! 2. **Callees are keyed by instance**, never by name suffix: a body's
//!    callees are the `FnDef` instances its terminators name.
//! 3. **Drops are charged where they happen.** A `Drop(place)` adds the
//!    drop glue of the place's type: the type's own `Drop` body, then the
//!    glue of every part (fields, elements, captures), transitively.
//! 4. **Recursion is a fixpoint** over the call graph's strongly connected
//!    components, starting from no effects.
//!
//! **Keys (D6).** An effect names a resource class (`Stdout`, `Channel`,
//! `Network`, ...) and a [`Key`]: the value it acts on, as a parameter or a
//! local of the body plus a field path, or [`Key::Any`] for "some value of
//! the class". A callee's parameter keys are rewritten to the caller's
//! argument places at each call; a key that does not survive (an element of
//! a collection, a temporary, a body-local value in a summary) widens to
//! `Any`, which conflicts with every value of its class: sound, just less
//! precise. [`conflicts`] is the D6 rule: `reads`/`writes` and `writes`/
//! `writes` conflict on overlapping keys, and so do two `sends` or two
//! `receives`, which keeps two sends on one connection in source order;
//! `sends` with `receives` never conflicts (full duplex), and neither do the
//! capability verbs (`allocates`, `panics`, `blocks`, `suspends`).
//!
//! **Which values a key can name.** Two keys on distinct roots overlap when
//! [`Origins`] finds a value both may hold: a clone of a `Sender` names the
//! clone's channel, and every parameter may be any value the caller has.
//! A key on a value made inside a call (a local of the callee, a connection
//! a client call opens) is [`Key::Fresh`] in that call's summary and
//! overlaps nothing, and so are `Network` and `FileSystem` effects that no
//! value roots: those are capabilities, not conflict keys (core §12 item 5).
//!
//! **`par` branches (core §11.2).** Each [`ParRegion`] is checked after
//! the fixpoint: every pair of branches of a `par` block, and a `par for`
//! body against itself (two iterations), must have no two effects that
//! keep their order. A key on a value the branch makes itself is fresh
//! there, so one iteration's channel does not conflict with the next's.
//! The conflicts are reported in [`EffectReport::par_conflicts`].
//!
//! **Auto-par candidates (M4 item 13).** A loop or run of statements the
//! builder records as one gets the same check, plus the rules of
//! [`auto_par`], and a verdict in [`EffectReport::auto_par`].

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use super::interp::Program;
use super::place_ty::place_ty;
use super::syntax::*;
use super::ty::{AdtId, Ty, TyCtxt, TyInterner, TyKind};
use crate::ids::DefId;
use crate::ty::TyKind as SK;

pub mod auto_par;
mod feasible;
mod task_providers;
pub use task_providers::TaskConflict;

/// The effect verbs MIR can produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Verb {
    Reads,
    Writes,
    Sends,
    Receives,
    Allocates,
    Panics,
    Blocks,
    /// The body can suspend its task: it calls a native the executor parks
    /// on ([`super::coroutine::suspends_native`]), declares `suspends`, or calls a
    /// body that suspends. The bodies with it are the coroutines (M4 item
    /// 3). A spawn does not suspend the spawner: the task it starts is a
    /// root of its own.
    Suspends,
}

impl Verb {
    pub fn name(self) -> &'static str {
        match self {
            Verb::Reads => "reads",
            Verb::Writes => "writes",
            Verb::Sends => "sends",
            Verb::Receives => "receives",
            Verb::Allocates => "allocates",
            Verb::Panics => "panics",
            Verb::Blocks => "blocks",
            Verb::Suspends => "suspends",
        }
    }
}

/// The value an effect acts on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Key {
    /// Some value of the class: overlaps every key.
    Any,
    /// The body's parameter (its MIR local index, from 1), then a path of
    /// field indices into it.
    Param(u32, Vec<u32>),
    /// A local of the body, then a field path. Never appears in a summary.
    Local(u32, Vec<u32>),
    /// A value no other key can name: one made inside the call this summary
    /// describes, or inside the `par` branch being checked, or a capability
    /// with no value at all (a path on the file system). Overlaps nothing.
    Fresh,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Effect {
    pub verb: Verb,
    /// The resource class; empty for `panics` and `blocks`.
    pub class: String,
    pub key: Key,
}

impl Effect {
    fn new(verb: Verb, class: &str, key: Key) -> Effect {
        Effect {
            verb,
            class: class.to_string(),
            key,
        }
    }

    /// `sends(Channel @ p1.0)`, `writes(Stdout)`, `panics`.
    pub fn display(&self) -> String {
        if self.class.is_empty() {
            return self.verb.name().to_string();
        }
        let key = match &self.key {
            Key::Any => String::new(),
            Key::Fresh => " @ fresh".to_string(),
            Key::Param(p, path) | Key::Local(p, path) => {
                let tag = if matches!(self.key, Key::Param(..)) {
                    "p"
                } else {
                    "l"
                };
                let mut s = format!(" @ {tag}{p}");
                for f in path {
                    s.push_str(&format!(".{f}"));
                }
                s
            }
        };
        format!("{}({}{key})", self.verb.name(), self.class)
    }
}

/// The effects of a body, a call site, or a drop.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectSet {
    /// Has every effect (an unknown callee somewhere below); `why` says
    /// where.
    pub unknown: bool,
    pub why: BTreeSet<String>,
    pub effects: BTreeSet<Effect>,
    /// The parameters (MIR local indices) whose function value is called:
    /// each caller substitutes the effects of the argument it passes
    /// (core §12, D6). Never escapes a body as anything but a parameter.
    pub calls: BTreeSet<u32>,
    /// The values through whose stored function values a call is made
    /// (design.md § Effect variables): a body whose clause names an effect
    /// variable calls a handler it reads out of `self`, and each caller
    /// substitutes the function values that can flow into the value it
    /// passes. A local's key is resolved in its own body
    /// ([`Analysis::resolve_stored`]), so a summary keeps only parameters.
    pub stored: BTreeSet<Key>,
    /// Calls through a `dyn Trait` value's method table (design.md §
    /// `dyn Trait`): each has the effects of the method of every concrete
    /// type coerced into the value, resolved where the coercion is in view
    /// ([`Analysis::resolve_stored`]), so a summary keeps only parameters.
    pub slots: BTreeSet<Slot>,
    /// Logs through `std.log`: no effect, and no conflict with anything
    /// but the console (design.md § Observability). Auto-par holds an
    /// auto-par task's records until its join (B-2026-10-27-22), so a
    /// statement that logs keeps its order against one that writes
    /// standard output or standard error, or sets logging up.
    pub logs: bool,
    /// Sets logging up (`log.init`): the backend and level a record held
    /// across it would otherwise miss.
    pub log_setup: bool,
}

impl EffectSet {
    fn unknown(why: String) -> EffectSet {
        EffectSet {
            unknown: true,
            why: BTreeSet::from([why]),
            ..EffectSet::default()
        }
    }

    fn add(&mut self, e: Effect) {
        self.effects.insert(e);
    }

    fn union(&mut self, other: EffectSet) {
        self.unknown |= other.unknown;
        self.why.extend(other.why);
        self.effects.extend(other.effects);
        self.calls.extend(other.calls);
        self.stored.extend(other.stored);
        self.slots.extend(other.slots);
        self.logs |= other.logs;
        self.log_setup |= other.log_setup;
    }

    fn is_empty(&self) -> bool {
        !self.unknown
            && self.effects.is_empty()
            && self.calls.is_empty()
            && self.stored.is_empty()
            && self.slots.is_empty()
            && !self.logs
            && !self.log_setup
    }

    pub fn display(&self) -> Vec<String> {
        let mut v: Vec<String> = self.effects.iter().map(Effect::display).collect();
        v.extend(self.calls.iter().map(|p| format!("calls(p{p})")));
        v.extend(
            self.stored
                .iter()
                .map(|k| format!("calls(in {})", key_text(k))),
        );
        v.extend(self.slots.iter().map(Slot::display));
        if self.unknown {
            v.insert(0, "unknown".to_string());
        }
        v
    }
}

/// A call of the method at `slot` of the `dyn` type `dyn_ty` on the value
/// `key`; `name` is the method's, for a reader.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Slot {
    pub key: Key,
    pub dyn_ty: Ty,
    pub slot: u32,
    pub name: String,
    /// Made in a body whose clause names an effect variable, where a `dyn`
    /// value read out of `self` is one `self`'s caller put there (design.md
    /// § Effect variables): one a call hands back or a parameter holds is
    /// traced, as a stored function value is, rather than having every
    /// effect.
    pub traced: bool,
    /// The effects the value's type declares, when it declares any: its
    /// `with` clause narrowed to the method's own, or the method's clause,
    /// a ceiling every concrete type's method stays within (design.md §
    /// `dyn Trait`). A call the analysis cannot resolve has these rather
    /// than every effect, so two `par` iterations calling a parameter's
    /// `dyn Shape with ()` do not conflict.
    pub bound: Option<Vec<Effect>>,
}

impl Slot {
    /// `calls(p1.area)`.
    fn display(&self) -> String {
        format!("calls({}.{})", key_text(&self.key), self.name)
    }
}

/// `p1.0`, `l3`, `some value`, `a fresh value`: a key, as
/// `Effect::display` writes a rooted one.
fn key_text(k: &Key) -> String {
    match k {
        Key::Any => "some value".to_string(),
        Key::Fresh => "a fresh value".to_string(),
        Key::Param(r, path) | Key::Local(r, path) => {
            let mut s = format!(
                "{}{r}",
                if matches!(k, Key::Param(..)) {
                    "p"
                } else {
                    "l"
                }
            );
            for f in path {
                s.push_str(&format!(".{f}"));
            }
            s
        }
    }
}

/// The effects of one terminator, with keys local to its body.
#[derive(Debug, Clone)]
pub struct Site {
    pub block: BasicBlock,
    pub effects: EffectSet,
}

#[derive(Debug, Default)]
pub struct EffectReport {
    /// Per instance name: its effects as callers see them (keys are
    /// parameters or `Any`).
    pub summaries: BTreeMap<String, EffectSet>,
    /// Per instance name: each effectful terminator's own effects.
    pub sites: BTreeMap<String, Vec<Site>>,
    /// Per instance name: the `par` regions whose branches conflict.
    pub par_conflicts: BTreeMap<String, Vec<ParConflict>>,
    /// Per instance name: the uses of a provider while a `TaskGroup` task
    /// holds it (core semantics §14.9).
    pub task_conflicts: BTreeMap<String, Vec<TaskConflict>>,
    /// The verdict on every auto-par candidate, by instance name and then
    /// in the body's order ([`auto_par`]).
    pub auto_par: Vec<auto_par::AutoParVerdict>,
    /// Per instance name: the hidden provider parameters it takes (core
    /// semantics §14.3), one per resource it reaches, `ref P` for
    /// [`Access::Reads`] and `mut ref P` for [`Access::Writes`]. Instances
    /// that reach no resource are absent.
    pub providers: BTreeMap<String, BTreeMap<String, Access>>,
    /// The calls in `main` or a test body that need a provider nothing
    /// supplies (`E_NO_PROVIDER`, core semantics §14.6).
    pub no_provider: Vec<NoProvider>,
    /// The calls in `main` that write a resource whose default has state,
    /// outside every override (`E_STATEFUL_DEFAULT`, core semantics
    /// §14.14), each with what makes the write.
    pub stateful_default: Vec<(NoProvider, StatefulCaller)>,
    /// What the program's overrides cannot do, which provider
    /// specialisation finds (`E_PROVIDER_UNSUPPORTED` and a handle method
    /// using an overridden resource, §14.11, §14.12).
    pub refused: Vec<super::providers::Refused>,
}

/// What makes an `E_STATEFUL_DEFAULT` write, as its message names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatefulCaller {
    /// The function or method `main` calls, or the one a value `main`
    /// makes runs (a `dyn` method, a function value): its instance name.
    Fn(String),
    /// A closure made in the function named.
    Closure(String),
}

/// A resource a program can bind with `with_provider[R](p, f)` (core
/// semantics §14). Before provider specialisation the MIR builder emits a
/// call on it, `R.m(args)`, as a `Call` of a body-less function named
/// exactly `R.m` with no receiver among `args`, and `with_provider[R](p,
/// f)` as a `Call` of a body-less function named `with_provider[R]`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResourceDecl {
    /// Every method `R`'s bounds declare, `true` when its receiver is
    /// `mut ref self`, so that calling it writes `R` (§14.2).
    pub methods: BTreeMap<String, bool>,
    /// The type of the static default provider of a program-rooted
    /// resource (`Env`, `Clock`, `RandomSource`, §14.7); `None` for a
    /// resource only `with_provider` can bind.
    pub default: Option<Ty>,
    /// The static holding a default the program declares (§14.14), built
    /// before `main` and never dropped: a call outside an override borrows
    /// it, `mut ref` only when its type has no fields.
    pub default_static: Option<u32>,
    /// Whether that default's type has fields, which makes it read-only.
    pub default_stateful: bool,
    /// For each provider type bound to `R` anywhere, and the default, the
    /// instance name of each of its methods; those bodies are in the
    /// program.
    pub impls: BTreeMap<Ty, BTreeMap<String, String>>,
}

/// How a function uses the provider of a resource, which decides its
/// hidden parameter's mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    Reads,
    Writes,
}

impl Access {
    pub fn verb(self) -> Verb {
        match self {
            Access::Reads => Verb::Reads,
            Access::Writes => Verb::Writes,
        }
    }
}

/// A call that needs the provider of `resource` where nothing supplies
/// it: the terminator of `block`, or a statement in it that makes a
/// closure using the resource.
#[derive(Debug, Clone, PartialEq)]
pub struct NoProvider {
    pub instance: String,
    pub block: BasicBlock,
    /// The statement's or the terminator's.
    pub span: crate::token::Span,
    pub resource: String,
}

/// The resources a body needs a provider for, each with the stronger of
/// the accesses that need it.
type Needs = BTreeMap<String, Access>;

/// The resource whose provider's handle methods the native `name`
/// registers, when it is a `providers` block's `R.enter` (§14.11, §14.12).
fn extent_enter(name: &str) -> Option<String> {
    let r = name.strip_suffix(".enter")?;
    super::providers::handle_methods(r).map(|_| r.to_string())
}

fn need(n: &mut Needs, resource: &str, access: Access) {
    let e = n.entry(resource.to_string()).or_insert(access);
    *e = (*e).max(access);
}

fn need_all(n: &mut Needs, other: &Needs) {
    for (r, a) in other {
        need(n, r, *a);
    }
}

/// Two branches of a `par` block, or two iterations of a `par for` body
/// (`branches` is then `(0, 0)`), with an effect from each that must keep
/// its order (core §11.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParConflict {
    /// The index into the body's [`Body::par_regions`].
    pub region: usize,
    pub line: usize,
    pub branches: (usize, usize),
    /// The block and the effect on each side.
    pub first: (BasicBlock, String),
    pub second: (BasicBlock, String),
    /// When the conflict is a `dyn` parameter's method's, which no type
    /// declares: the body the region is in, the caller that passes the
    /// value whose method conflicts, and the line of that call
    /// ([`Analysis::through_callers`]).
    pub via: Option<(String, String, usize)>,
    /// Whether the conflict holds for every caller of the body: a use of
    /// one of its places by both branches, or both branches' effects on
    /// one program-wide resource or on one value-rooted resource through
    /// the same binding. One that rests on which values or providers a
    /// caller passes (two parameters that may be one value, a call through
    /// a parameter's function value) is not (B-2026-11-22-24, review
    /// ruling 2026-11-23).
    pub definite: bool,
    /// Each side as the error says it, with the program's own names
    /// (design.md §13: "branch 1 mutably borrows `log`, and branch 2 reads
    /// it"; §12: "both branches have `sends(tx)`").
    pub said: (Said, Said),
    /// How many branches the region has.
    pub branch_count: usize,
}

/// One side of a `par` conflict, as the error says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Said {
    /// A use of a place: the verb (`mutably borrows`) and the place.
    Place(&'static str, String),
    /// An effect, its value named as the program names it (`sends(tx)`).
    Effect(String),
    /// What the analysis could not see through (`unknown (..)`).
    Other(String),
}

impl Said {
    fn text(&self) -> &str {
        match self {
            Said::Place(_, s) | Said::Effect(s) | Said::Other(s) => s,
        }
    }

    /// `branch 1 mutably borrows `log``, or `branch 1 has `writes(Stdout)``.
    fn clause(&self, who: &str, same_place: bool) -> String {
        match self {
            Said::Place(verb, _) if same_place => format!("{who} {verb} it"),
            Said::Place(verb, name) => format!("{who} {verb} `{name}`"),
            Said::Effect(e) | Said::Other(e) => format!("{who} has `{e}`"),
        }
    }
}

/// The E0418 sentence for branches `i` and `j` (1-based) of a `par` with
/// `count` branches, or two iterations of a `par for` when `i == j`
/// (design.md §12, §13; review-thread ruling 2026-12-02, B-2026-12-02-256,
/// -261).
pub fn par_conflict_sentence(i: usize, j: usize, count: usize, a: &Said, b: &Said) -> String {
    let par_for = i == j;
    let same_effect = matches!(
        (a, b),
        (Said::Effect(x), Said::Effect(y)) | (Said::Other(x), Said::Other(y)) if x == y
    );
    if same_effect {
        let who = if par_for {
            "two iterations of the `par for` both have".to_string()
        } else if count == 2 {
            "both branches have".to_string()
        } else {
            format!("branches {i} and {j} both have")
        };
        return format!("{who} `{}`", a.text());
    }
    let (first, second) = if par_for {
        (
            "one iteration of the `par for`".to_string(),
            "another".to_string(),
        )
    } else {
        (format!("branch {i}"), format!("branch {j}"))
    };
    let same_place = matches!((a, b), (Said::Place(_, x), Said::Place(_, y)) if x == y);
    format!(
        "{}, and {}",
        a.clause(&first, false),
        b.clause(&second, same_place)
    )
}

/// Compute every body's effects.
pub fn analyze(program: &Program, tys: &TyInterner) -> EffectReport {
    analyze_with(program, tys, auto_par::size_gate())
}

/// [`analyze`], with the size half of the auto-par cost gate on or off.
pub(crate) fn analyze_with(program: &Program, tys: &TyInterner, size_gate: bool) -> EffectReport {
    let a = Analysis { program, tys };
    let names: Vec<&String> = program.bodies.keys().collect();
    let index: BTreeMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();
    let edges: Vec<Vec<usize>> = names
        .iter()
        .map(|n| {
            let mut out: Vec<usize> = a
                .callees(&program.bodies[*n])
                .iter()
                .filter_map(|c| index.get(c.as_str()).copied())
                .collect();
            out.sort_unstable();
            out.dedup();
            out
        })
        .collect();
    let origins: Vec<Origins> = names
        .iter()
        .map(|n| Origins::of(&program.bodies[*n], tys))
        .collect();
    let mut report = EffectReport::default();
    // Per body, the function values it makes ([`Analysis::made_effects`]).
    let mut made: BTreeMap<String, EffectSet> = BTreeMap::new();
    // Tarjan yields each component after every component it reaches, so
    // callees are summarised before their callers.
    for scc in tarjan(&edges) {
        loop {
            let mut changed = false;
            for &i in &scc {
                let body = &program.bodies[names[i]];
                let mut sites = a.body_sites(body, &report.summaries);
                let m = a.made_effects(body, &report.summaries, &made);
                if made.get(names[i]) != Some(&m) {
                    made.insert(names[i].clone(), m);
                    changed = true;
                }
                a.resolve_stored(body, &origins[i], &mut sites, &report.summaries, &made);
                let mut summary = EffectSet::default();
                // A declared `suspends` stands even with no suspending
                // call below it.
                if body.suspends {
                    summary.add(Effect::new(Verb::Suspends, "", Key::Any));
                }
                summary.union(a.user_clause(body));
                for s in &sites {
                    let mut e = s.effects.clone();
                    e.effects = e
                        .effects
                        .into_iter()
                        .map(|mut x| {
                            x.key = origins[i].widen(x.key);
                            x
                        })
                        .collect();
                    summary.union(e);
                }
                if report.summaries.get(names[i]) != Some(&summary) {
                    report.summaries.insert(names[i].clone(), summary);
                    changed = true;
                }
                report.sites.insert(names[i].clone(), sites);
                let mut needs = Needs::new();
                for (_, _, n) in a.needs_sites(body, &report.providers) {
                    need_all(&mut needs, &n);
                }
                if !needs.is_empty() && report.providers.get(names[i]) != Some(&needs) {
                    report.providers.insert(names[i].clone(), needs);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }
    for (i, name) in names.iter().enumerate() {
        let body = &program.bodies[*name];
        if body.par_regions.is_empty() {
            continue;
        }
        let found = par_conflicts(body, a.tys, &report.sites[*name], &origins[i]);
        let found = a.through_callers(name, body, found, &report, &origins, &index, &made);
        if !found.is_empty() {
            report.par_conflicts.insert((*name).clone(), found);
        }
    }
    if !program.resources.is_empty() {
        let overridden = a.overridden();
        let escapes = a.escaping_tasks(&report.providers, &overridden);
        for name in &names {
            let found = a.task_conflicts(
                &program.bodies[*name],
                &report.providers,
                &escapes,
                &overridden,
            );
            if !found.is_empty() {
                report.task_conflicts.insert((*name).clone(), found);
            }
        }
    }
    if program
        .bodies
        .values()
        .any(|b| !b.auto_par_candidates.is_empty())
    {
        let cost = auto_par::Cost::of(&a, size_gate);
        for (i, name) in names.iter().enumerate() {
            let body = &program.bodies[*name];
            for r in &body.auto_par_candidates {
                report.auto_par.push(auto_par::verdict(
                    name,
                    body,
                    r,
                    &report.sites[*name],
                    &origins[i],
                    &cost,
                    a.tys,
                ));
            }
        }
    }
    // `main` takes no hidden parameter, so a provider it needs must come
    // from a `with_provider` inside it, or be a program-rooted resource's
    // default (core semantics §14.6, §14.7).
    // A default with state is read-only (§14.14): `main` may not write
    // its resource outside an override.
    if let Some(main) = program.bodies.get("main") {
        for (block, span, n, made) in a.needs_sites_made(main, &report.providers) {
            for (r, access) in &n {
                let Some(d) = program.resources.get(r) else {
                    continue;
                };
                let site = match a.test_site(main, block, r, &report.providers) {
                    Some((instance, block, span)) => NoProvider {
                        instance,
                        block,
                        span,
                        resource: r.clone(),
                    },
                    None => NoProvider {
                        instance: "main".to_string(),
                        block,
                        span,
                        resource: r.clone(),
                    },
                };
                if d.default.is_none() {
                    // A `dyn` `main` makes runs with the defaults, so a
                    // method of it that needs a provider is refused at
                    // the coercion as such (design.md §9).
                    match super::providers::main_dyn_refusal(
                        program,
                        a.tys,
                        main,
                        block,
                        span,
                        r,
                        &report.providers,
                    ) {
                        Some(text) => report
                            .refused
                            .push((site, super::providers::Refusal::DynProvider { text })),
                        None => report.no_provider.push(site),
                    }
                } else if d.default_stateful && *access == Access::Writes {
                    let caller = match made {
                        // A value `main` makes: the closure, `dyn` method or
                        // function it can run that writes `r`.
                        Some(dst) => a.stateful_maker(main, block, span, dst, r, &report.providers),
                        None => match &main.blocks[block.index()].terminator.kind {
                            TerminatorKind::Call {
                                func:
                                    Operand::Const(Const {
                                        kind: ConstKind::FnDef(i),
                                        ..
                                    }),
                                ..
                            } => Some(StatefulCaller::Fn(i.name.clone())),
                            _ => None,
                        },
                    };
                    let caller = caller.unwrap_or_else(|| StatefulCaller::Fn(r.clone()));
                    report.stateful_default.push((site, caller));
                }
            }
        }
    }
    report
}

/// The conflicting branch pairs of `body`'s `par` regions, at most one per
/// pair, given its sites.
fn par_conflicts(
    body: &Body,
    tys: &TyInterner,
    sites: &[Site],
    origins: &Origins,
) -> Vec<ParConflict> {
    let at: BTreeMap<BasicBlock, &EffectSet> =
        sites.iter().map(|s| (s.block, &s.effects)).collect();
    let alias = |a: &Key, b: &Key| origins.may_alias(a, b);
    let mut out = Vec::new();
    for (ri, r) in body.par_regions.iter().enumerate() {
        // Each branch's sites, in block order, with keys on the values the
        // branch makes itself turned fresh. A drop of a local the branch
        // does not own, on its way out of the function, is the enclosing
        // frame's teardown: it runs once, after the `par` is torn down
        // (core §11.7, §11.9), so it is no branch's effect (B-2026-11-01-37:
        // a cancelled task's teardown at each spawn charged its outer
        // local's printing `Drop` to every branch).
        let sides: Vec<Vec<(BasicBlock, EffectSet)>> = r
            .branches
            .iter()
            .map(|br| {
                let blocks: BTreeSet<BasicBlock> = br.iter().copied().collect();
                let leaves = leaving_blocks(body, &blocks);
                let own = own_locals(body, r, br, &blocks, origins);
                let teardown = |b: &BasicBlock| {
                    leaves.contains(b)
                        && matches!(
                            &body.blocks[b.index()].terminator.kind,
                            TerminatorKind::Drop { place, .. } if !own.contains(&place.local.0)
                        )
                };
                let mut v: Vec<(BasicBlock, EffectSet)> = blocks
                    .iter()
                    .filter(|b| !teardown(b))
                    .filter_map(|b| at.get(b).map(|s| (*b, origins.privatize(s, &blocks))))
                    .collect();
                v.sort_by_key(|(b, _)| *b);
                v
            })
            .collect();
        let pairs: Vec<(usize, usize)> = match r.kind {
            ParKind::Block => (0..sides.len())
                .flat_map(|i| (i + 1..sides.len()).map(move |j| (i, j)))
                .collect(),
            // Two iterations run the same body.
            ParKind::For { .. } => (0..sides.len()).map(|i| (i, i)).collect(),
        };
        // Each branch's accesses to the places it shares with the others.
        let touched: Vec<Vec<PlaceAccess>> = r
            .branches
            .iter()
            .map(|br| place_accesses(body, r, br, origins))
            .collect();
        for (i, j) in pairs {
            let found = effect_conflict(&sides, i, j, &alias)
                .or_else(|| place_conflict(body, &touched, i, j, origins));
            if let Some((first, second)) = found {
                let definite = place_conflict(body, &touched, i, j, origins).is_some()
                    || definite_effect_conflict(&sides, i, j);
                let said = effect_conflict_said(body, tys, &sides, i, j, &alias)
                    .or_else(|| place_conflict_said(body, tys, &touched, i, j, origins))
                    .unwrap_or_else(|| {
                        (Said::Other(first.1.clone()), Said::Other(second.1.clone()))
                    });
                out.push(ParConflict {
                    region: ri,
                    line: r.span.line,
                    branches: (i, j),
                    first,
                    second,
                    via: None,
                    definite,
                    said,
                    branch_count: r.branches.len(),
                });
            }
        }
    }
    out
}

/// A call of a `dyn` parameter's method whose type declares no effects:
/// its effects are those of the value each caller passes, charged at the
/// call (design.md § `dyn Trait`), as a generic parameter's are in each
/// instance.
fn open_slot(s: &Slot) -> bool {
    s.bound.is_none() && matches!(&s.key, Key::Param(_, path) if path.is_empty())
}

/// A call through a parameter's own value that its callers resolve: an
/// [`open_slot`], or a call of a parameter that is a function value,
/// which a closure's call of a function value it captured is in its
/// maker ([`Analysis::task_effects`], B-2026-11-19-94).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Open {
    Slot(Slot),
    /// A call of the function value a parameter is ([`EffectSet::calls`]).
    Calls(u32),
    /// A call through the function values a parameter holds, under a
    /// clause naming an effect variable ([`EffectSet::stored`]): an
    /// `EventBus`'s handlers, a `Pool`'s factory. Each caller resolves it
    /// with what flows into the value it passes, as the solving function
    /// would in place (design.md § Effect variables, B-2026-12-03-58).
    Stored(Key),
}

/// The parameters of `body` that are function values, whose calls
/// ([`EffectSet::calls`]) each caller resolves with the value it passes.
/// A call of the function values a struct parameter holds (an
/// `EventBus`'s handlers) is not one: it stays the parameter's.
fn fn_params(body: &Body, tys: &TyInterner) -> BTreeSet<u32> {
    let tcx = tys.tcx();
    body.args()
        .filter(|a| {
            let mut t = body.local(*a).ty;
            while let SK::Ref(i) | SK::MutRef(i) = tcx.kind(t) {
                t = i;
            }
            matches!(
                tcx.kind(t),
                SK::Fn { .. } | SK::Closure { .. } | SK::FnDef { .. }
            )
        })
        .map(|a| a.0)
        .collect()
}

/// The calls of `e` its callers resolve, `fns` being the parameters that
/// are function values ([`fn_params`]).
fn open_parts(e: &EffectSet, fns: &BTreeSet<u32>) -> Vec<Open> {
    let slots = e
        .slots
        .iter()
        .filter(|x| open_slot(x))
        .cloned()
        .map(Open::Slot);
    let calls = e
        .calls
        .iter()
        .copied()
        .filter(|p| fns.contains(p))
        .map(Open::Calls);
    let stored = e
        .stored
        .iter()
        .filter(|k| matches!(k, Key::Param(..)))
        .cloned()
        .map(Open::Stored);
    slots.chain(calls).chain(stored).collect()
}

fn has_open(sites: &[Site], fns: &BTreeSet<u32>) -> bool {
    sites
        .iter()
        .any(|s| !open_parts(&s.effects, fns).is_empty())
}

/// `sites` without their [`Open`] calls. With `keep_stored`, a stored
/// set read through a parameter stays: the body is `pub`, so its
/// parameters' sets come from its signature, not its callers
/// ([`Program::public`]).
fn without_open(sites: &[Site], fns: &BTreeSet<u32>, keep_stored: bool) -> Vec<Site> {
    sites
        .iter()
        .map(|s| {
            let mut e = s.effects.clone();
            e.slots.retain(|x| !open_slot(x));
            e.calls.retain(|p| !fns.contains(p));
            if !keep_stored {
                e.stored.retain(|k| !matches!(k, Key::Param(..)));
            }
            Site {
                block: s.block,
                effects: e,
            }
        })
        .collect()
}

/// How deep [`Analysis::through_callers`] follows a `dyn` value passed on
/// from parameter to parameter before it takes the call to have every
/// effect.
const MAX_CALLER_DEPTH: usize = 4;

type Witness = (BasicBlock, String);

/// The first pair of effects of branches `i` and `j` (two iterations when
/// they are equal) that must keep their order.
fn effect_conflict(
    sides: &[Vec<(BasicBlock, EffectSet)>],
    i: usize,
    j: usize,
    alias: &dyn Fn(&Key, &Key) -> bool,
) -> Option<(Witness, Witness)> {
    for (k, (bx, x)) in sides[i].iter().enumerate() {
        let from = if i == j { k } else { 0 };
        for (by, y) in &sides[j][from..] {
            if let Some((ex, ey)) = conflict_witness(x, y, alias) {
                return Some(((*bx, ex), (*by, ey)));
            }
        }
    }
    None
}

/// [`effect_conflict`]'s pair, as the error says it.
fn effect_conflict_said(
    body: &Body,
    tys: &TyInterner,
    sides: &[Vec<(BasicBlock, EffectSet)>],
    i: usize,
    j: usize,
    alias: &dyn Fn(&Key, &Key) -> bool,
) -> Option<(Said, Said)> {
    for (k, (_, x)) in sides[i].iter().enumerate() {
        let from = if i == j { k } else { 0 };
        for (_, y) in &sides[j][from..] {
            if let Some(pair) = conflict_said(body, tys, x, y, alias) {
                return Some(pair);
            }
        }
    }
    None
}

/// [`conflict_witness`], with each effect's value named as the program
/// names it.
fn conflict_said(
    body: &Body,
    tys: &TyInterner,
    a: &EffectSet,
    b: &EffectSet,
    may_alias: &dyn Fn(&Key, &Key) -> bool,
) -> Option<(Said, Said)> {
    let (a, b) = (&*bounded(a), &*bounded(b));
    let ordered = |s: &EffectSet| {
        use Verb::*;
        top(s).map(Said::Other).or_else(|| {
            s.effects
                .iter()
                .find(|e| {
                    matches!(e.verb, Reads | Writes | Sends | Receives) && e.key != Key::Fresh
                })
                .map(|e| Said::Effect(effect_said(body, tys, e)))
        })
    };
    if let (Some(x), Some(y)) = (top(a), ordered(b)) {
        return Some((Said::Other(x), y));
    }
    if let (Some(x), Some(y)) = (ordered(a), top(b)) {
        return Some((x, Said::Other(y)));
    }
    a.effects.iter().find_map(|x| {
        b.effects
            .iter()
            .find(|y| conflicts(x, y, may_alias))
            .map(|y| {
                (
                    Said::Effect(effect_said(body, tys, x)),
                    Said::Effect(effect_said(body, tys, y)),
                )
            })
    })
}

/// `e` as the error says it: keyed on a value the program names, by that
/// name (`sends(tx)`, design.md §12); otherwise by its class
/// (`writes(Stdout)`). B-2026-12-02-261: it said `sends(Channel @ l2)`.
fn effect_said(body: &Body, tys: &TyInterner, e: &Effect) -> String {
    if e.class.is_empty() {
        return e.verb.name().to_string();
    }
    let named = match &e.key {
        Key::Param(l, path) | Key::Local(l, path) => match body.locals.get(*l as usize) {
            Some(
                d @ LocalDecl {
                    kind: LocalKind::User { name, .. } | LocalKind::Arg { name, .. },
                    ..
                },
            ) => {
                let mut s = name.clone();
                let mut t = Some(d.ty);
                for f in path {
                    s.push('.');
                    s.push_str(&field_said(tys, &mut t, None, *f));
                }
                Some(s)
            }
            _ => None,
        },
        Key::Any | Key::Fresh => None,
    };
    format!(
        "{}({})",
        e.verb.name(),
        named.unwrap_or_else(|| e.class.clone())
    )
}

/// Field `f` of a value of type `*t` (through references; seen as
/// `variant` when it is an enum), as the source names it: a struct's field
/// by its name (`a.tx`, not `a.0`), a tuple's by its number. Moves `*t` to
/// the field's type, or to `None` once the type is not known.
fn field_said(tys: &TyInterner, t: &mut Option<Ty>, variant: Option<u32>, f: u32) -> String {
    let mut base = *t;
    while let Some(p) = base.and_then(|b| tys.pointee(b)) {
        base = Some(p);
    }
    let name = base.and_then(|b| match tys.kind(b) {
        TyKind::Adt(a) | TyKind::Shared(a) => {
            let adt = tys.adt(a);
            let v = if adt.is_enum { variant? } else { 0 };
            adt.variants
                .get(v as usize)?
                .fields
                .get(f as usize)
                .map(|(n, _)| n.clone())
        }
        _ => None,
    });
    *t = base.and_then(|b| tys.field_ty(b, variant, f));
    name.unwrap_or_else(|| f.to_string())
}

/// The place, as the source names it, its fields by their names
/// ([`place_name`] keeps their numbers, for the MIR witness).
fn place_said(body: &Body, tys: &TyInterner, p: &Place) -> String {
    let mut s = match body.locals.get(p.local.index()).map(|d| &d.kind) {
        Some(LocalKind::User { name, .. } | LocalKind::Arg { name, .. }) => name.clone(),
        _ => format!("_{}", p.local.0),
    };
    let mut env = p.local.index() == 1 && !body.capture_names.is_empty();
    let mut t = body.locals.get(p.local.index()).map(|d| d.ty);
    let mut variant = None;
    for e in &p.projection {
        match e {
            ProjElem::Field(f, _) if env => {
                env = false;
                match body.capture_names.get(f.0 as usize) {
                    Some(n) => s = n.clone(),
                    None => s.push_str(&format!(".{}", f.0)),
                }
                t = t.and_then(|b| tys.field_ty(tys.pointee(b).unwrap_or(b), None, f.0));
            }
            ProjElem::Field(f, _) => {
                s.push('.');
                s.push_str(&field_said(tys, &mut t, variant.take(), f.0));
            }
            ProjElem::ConstIndex(n) => {
                s.push_str(&format!("[{n}]"));
                t = None;
            }
            ProjElem::Subarray { from, len } => {
                s.push_str(&format!("[{from}..{}]", from + len));
                t = None;
            }
            ProjElem::Index(_) => {
                s.push_str("[_]");
                t = None;
            }
            ProjElem::Downcast(v) => variant = Some(v.0),
            ProjElem::Deref => {}
        }
    }
    s
}

/// [`place_conflict`]'s pair, as the error says it.
fn place_conflict_said(
    body: &Body,
    tys: &TyInterner,
    touched: &[Vec<PlaceAccess>],
    i: usize,
    j: usize,
    origins: &Origins,
) -> Option<(Said, Said)> {
    for (k, x) in touched[i].iter().enumerate() {
        let from = if i == j { k } else { 0 };
        for y in &touched[j][from..] {
            if (x.how != Use::Read || y.how != Use::Read)
                && places_overlap(&x.place, &y.place, origins)
            {
                let w =
                    |a: &PlaceAccess| Said::Place(a.how.verb(), place_said(body, tys, &a.place));
                return Some((w(x), w(y)));
            }
        }
    }
    None
}

/// Do branches `i` and `j` have two effects that keep their order whatever
/// the body's callers pass ([`ParConflict::definite`]): on one program-wide
/// resource (`Any` on both sides), or on one value reached through the same
/// binding. A set that calls a parameter's function value or an unknown
/// callee is left out: what it does is the caller's.
fn definite_effect_conflict(sides: &[Vec<(BasicBlock, EffectSet)>], i: usize, j: usize) -> bool {
    let same = |a: &Key, b: &Key| match (a, b) {
        (Key::Any, Key::Any) => true,
        (Key::Param(r1, p1), Key::Param(r2, p2)) | (Key::Local(r1, p1), Key::Local(r2, p2)) => {
            let n = p1.len().min(p2.len());
            r1 == r2 && p1[..n] == p2[..n]
        }
        _ => false,
    };
    sides[i].iter().enumerate().any(|(k, (_, x))| {
        let from = if i == j { k } else { 0 };
        let x = bounded(x);
        sides[j][from..].iter().any(|(_, y)| {
            let y = bounded(y);
            x.effects.iter().any(|ex| {
                y.effects.iter().any(|ey| {
                    conflicts(ex, ey, &|_: &Key, _: &Key| false) && same(&ex.key, &ey.key)
                })
            })
        })
    })
}

/// How a `par` branch uses a place of the body (core §11.2): it conflicts
/// with another branch that reads or writes the place when it writes,
/// moves, mutably borrows or drops it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Use {
    Read,
    Write,
    Move,
    MutBorrow,
    Drop,
}

impl Use {
    /// What the error says a branch does with the place.
    fn verb(self) -> &'static str {
        match self {
            Use::Read => "reads",
            Use::Write => "writes",
            Use::Move => "moves",
            Use::MutBorrow => "mutably borrows",
            Use::Drop => "drops",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Use::Read => "read",
            Use::Write => "write",
            Use::Move => "move",
            Use::MutBorrow => "mutable borrow",
            Use::Drop => "drop",
        }
    }
}

#[derive(Debug, Clone)]
struct PlaceAccess {
    block: BasicBlock,
    how: Use,
    place: Place,
}

/// The places branch `blocks` of region `r` uses, other than those of the
/// locals the branch has to itself: a local it declares (`StorageLive`) or
/// assigns only there, and for a `par for` the iteration's own binding,
/// which the loop declares just before the body. Drop flags are left out:
/// a flag changes only with a move or a drop of its place, which is itself
/// a use. So is the return place: a branch writes it only on its way out
/// of the function (a `?` in it), and which branch's error the function
/// returns is the `par`'s own rule, the source-earliest (core §11.7).
fn place_accesses(
    body: &Body,
    r: &ParRegion,
    blocks: &[BasicBlock],
    origins: &Origins,
) -> Vec<PlaceAccess> {
    let set: BTreeSet<BasicBlock> = blocks.iter().copied().collect();
    let own = own_locals(body, r, blocks, &set, origins);
    let shared = |p: &Place| {
        p.local.0 != 0
            && !own.contains(&p.local.0)
            && !matches!(
                body.locals.get(p.local.index()).map(|d| &d.kind),
                Some(LocalKind::DropFlag)
            )
    };
    let mut out = Vec::new();
    let mut add = |block: BasicBlock, how: Use, p: &Place| {
        if shared(p) {
            out.push(PlaceAccess {
                block,
                how,
                place: p.clone(),
            });
        }
        // A runtime index reads its local.
        for e in &p.projection {
            if let ProjElem::Index(l) = e {
                let ip = Place::local(*l);
                if shared(&ip) {
                    out.push(PlaceAccess {
                        block,
                        how: Use::Read,
                        place: ip,
                    });
                }
            }
        }
    };
    for (b, how, p) in branch_uses(body, &set, &r.narrowed) {
        add(b, how, &p);
    }
    out
}

/// The locals branch `blocks` (the set `set`) of region `r` has to itself:
/// those it declares (`StorageLive`) or assigns only there, and for a `par
/// for` the iteration's own binding, which the loop declares just before
/// the body.
fn own_locals(
    body: &Body,
    r: &ParRegion,
    blocks: &[BasicBlock],
    set: &BTreeSet<BasicBlock>,
    origins: &Origins,
) -> BTreeSet<u32> {
    let mut own: BTreeSet<u32> = BTreeSet::new();
    let declared_in = |bb: &BasicBlockData, own: &mut BTreeSet<u32>| {
        for st in &bb.statements {
            if let StatementKind::StorageLive(l) = st.kind {
                own.insert(l.0);
            }
        }
    };
    for b in set {
        declared_in(&body.blocks[b.index()], &mut own);
    }
    if let (ParKind::For { .. }, Some(entry)) = (&r.kind, blocks.first()) {
        for (bi, bb) in body.blocks.iter().enumerate() {
            let b = BasicBlock(bi as u32);
            if !set.contains(&b) && bb.terminator.kind.successors().contains(entry) {
                declared_in(bb, &mut own);
            }
        }
    }
    for (l, a) in origins.assigned.iter().enumerate() {
        if !a.is_empty() && a.is_subset(set) {
            own.insert(l as u32);
        }
    }
    own
}

/// The blocks of `set` on a branch's way out of the function (a `?` in it,
/// a whole arm that ends in `return`, or a cancelled task's teardown at a
/// suspension point): they return and never come back to the code after
/// the branch. Their drops of everything live and their write of the
/// result belong to leaving, and the `par` decides which branch's exit
/// counts (core §11.7, §11.9); every other use is the branch's own work,
/// which may read what a sibling writes (B-2026-10-24-34). A block that
/// can neither continue nor return (a loop with no way out) is kept whole.
fn leaving_blocks(body: &Body, set: &BTreeSet<BasicBlock>) -> BTreeSet<BasicBlock> {
    let succ = |b: BasicBlock| body.blocks[b.index()].terminator.kind.successors();
    let mut on: BTreeSet<BasicBlock> = set
        .iter()
        .copied()
        .filter(|&b| succ(b).iter().any(|s| !set.contains(s)))
        .collect();
    let mut returns: BTreeSet<BasicBlock> = set
        .iter()
        .copied()
        .filter(|b| {
            matches!(
                body.blocks[b.index()].terminator.kind,
                TerminatorKind::Return
            )
        })
        .collect();
    loop {
        let mut changed = false;
        for &b in set {
            let s = succ(b);
            if !on.contains(&b) && s.iter().any(|x| on.contains(x)) {
                on.insert(b);
                changed = true;
            }
            if !returns.contains(&b) && s.iter().any(|x| returns.contains(x)) {
                returns.insert(b);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    returns.difference(&on).copied().collect()
}

/// Every use of a place by the blocks `set`, in block order and, within a
/// block, in the order its statements and terminator make them, leaving
/// out what the blocks on the branch's way out of the function do to leave.
/// `narrowed` is the region's [`ParRegion::narrowed`]: a whole `mut`
/// borrow listed there is a read of its place and a `mut` borrow of each
/// place it writes.
fn branch_uses(
    body: &Body,
    set: &BTreeSet<BasicBlock>,
    narrowed: &[(Local, Vec<Place>)],
) -> Vec<(BasicBlock, Use, Place)> {
    let mut out = Vec::new();
    let leaves = leaving_blocks(body, set);
    let operand = |o: &Operand| match o {
        Operand::Copy(p) => Some((Use::Read, p.clone())),
        Operand::Move(p) => Some((Use::Move, p.clone())),
        Operand::Const(_) => None,
    };
    for &b in set {
        let bb = &body.blocks[b.index()];
        // Each statement's and the terminator's uses, in order.
        let mut uses: Vec<(Use, Place)> = Vec::new();
        for st in &bb.statements {
            match &st.kind {
                StatementKind::Assign(dst, rv) => {
                    match rv {
                        Rvalue::Use(o) | Rvalue::UnaryOp(_, o) | Rvalue::Cast(_, o, _) => {
                            uses.extend(operand(o))
                        }
                        Rvalue::BinaryOp(_, x, y) | Rvalue::CheckedBinaryOp(_, x, y) => {
                            uses.extend(operand(x));
                            uses.extend(operand(y));
                        }
                        Rvalue::Aggregate(_, ops) => uses.extend(ops.iter().filter_map(operand)),
                        Rvalue::Ref(BorrowKind::Mut, p) => {
                            let writes = narrowed
                                .iter()
                                .find(|(l, _)| dst.projection.is_empty() && *l == dst.local);
                            match writes {
                                Some((_, at)) => {
                                    uses.push((Use::Read, p.clone()));
                                    uses.extend(at.iter().map(|w| (Use::MutBorrow, w.clone())));
                                }
                                None => uses.push((Use::MutBorrow, p.clone())),
                            }
                        }
                        Rvalue::Ref(BorrowKind::Shared, p)
                        | Rvalue::Retain(p)
                        | Rvalue::Discriminant(p)
                        | Rvalue::Len(p) => uses.push((Use::Read, p.clone())),
                        Rvalue::NullaryOp(..) => {}
                    }
                    uses.push((Use::Write, dst.clone()));
                }
                StatementKind::SetDiscriminant(p, _) | StatementKind::FreeBox(p) => {
                    uses.push((Use::Write, p.clone()))
                }
                StatementKind::StorageLive(_)
                | StatementKind::StorageDead(_)
                | StatementKind::BorrowFlag(_)
                | StatementKind::Nop => {}
            }
        }
        match &bb.terminator.kind {
            TerminatorKind::SwitchInt { discr, .. } => uses.extend(operand(discr)),
            TerminatorKind::Call {
                func,
                args,
                destination,
                ..
            } => {
                uses.extend(operand(func));
                uses.extend(args.iter().filter_map(operand));
                uses.push((Use::Write, destination.clone()));
            }
            TerminatorKind::Drop { place, .. } => uses.push((Use::Drop, place.clone())),
            TerminatorKind::Goto { .. }
            | TerminatorKind::Return
            | TerminatorKind::Abort { .. }
            | TerminatorKind::Unreachable => {}
        }
        let leaving = |how: &Use, p: &Place| {
            leaves.contains(&b) && (*how == Use::Drop || p.local == Local::RETURN_PLACE)
        };
        out.extend(
            uses.into_iter()
                .filter(|(how, p)| !leaving(how, p))
                .map(|(how, p)| (b, how, p)),
        );
    }
    out
}

/// Can two places of one body be the same memory, or overlap? On one local,
/// unless their paths part at two different fields, variants or constant
/// indices; on two locals, when both go through a reference or handle that
/// may hold one value.
fn places_overlap(a: &Place, b: &Place, origins: &Origins) -> bool {
    if a.local != b.local {
        let deref = |p: &Place| p.projection.contains(&ProjElem::Deref);
        return deref(a)
            && deref(b)
            && origins.may_alias(
                &Key::Local(a.local.0, Vec::new()),
                &Key::Local(b.local.0, Vec::new()),
            );
    }
    for (x, y) in a.projection.iter().zip(&b.projection) {
        match crate::mir::syntax::step_overlap(x, y) {
            crate::mir::syntax::StepOverlap::Disjoint => return false,
            crate::mir::syntax::StepOverlap::Overlap => return true,
            crate::mir::syntax::StepOverlap::Continue => {}
        }
    }
    true
}

/// The place, as the source names it: the binding, or `_N` for a
/// temporary, then any field path.
fn place_name(body: &Body, p: &Place) -> String {
    let mut s = match body.locals.get(p.local.index()).map(|d| &d.kind) {
        Some(LocalKind::User { name, .. } | LocalKind::Arg { name, .. }) => name.clone(),
        _ => format!("_{}", p.local.0),
    };
    // A closure body's environment field is the capture, by the name it
    // was written with (`t.k`, not `env.0`; B-2026-11-26-11).
    let mut env = p.local.index() == 1 && !body.capture_names.is_empty();
    for e in &p.projection {
        match e {
            ProjElem::Field(f, _) if env => {
                env = false;
                match body.capture_names.get(f.0 as usize) {
                    Some(n) => s = n.clone(),
                    None => s.push_str(&format!(".{}", f.0)),
                }
            }
            ProjElem::Field(f, _) => s.push_str(&format!(".{}", f.0)),
            ProjElem::ConstIndex(n) => s.push_str(&format!("[{n}]")),
            ProjElem::Subarray { from, len } => s.push_str(&format!("[{from}..{}]", from + len)),
            ProjElem::Index(_) => s.push_str("[_]"),
            ProjElem::Deref | ProjElem::Downcast(_) => {}
        }
    }
    s
}

/// The first pair of uses of one place by branches `i` and `j` (two
/// iterations when they are equal) of which at least one is not a read.
fn place_conflict(
    body: &Body,
    touched: &[Vec<PlaceAccess>],
    i: usize,
    j: usize,
    origins: &Origins,
) -> Option<(Witness, Witness)> {
    for (k, x) in touched[i].iter().enumerate() {
        let from = if i == j { k } else { 0 };
        for y in &touched[j][from..] {
            if (x.how != Use::Read || y.how != Use::Read)
                && places_overlap(&x.place, &y.place, origins)
            {
                let w = |a: &PlaceAccess| {
                    (
                        a.block,
                        format!("{} of {}", a.how.noun(), place_name(body, &a.place)),
                    )
                };
                return Some((w(x), w(y)));
            }
        }
    }
    None
}

impl EffectReport {
    /// The instances that can suspend their task: the coroutines, before the
    /// transform makes every spawned closure's task body one too. A body
    /// whose summary is `unknown` (a call through a value, a native the
    /// table lacks) is not in it unless something known suspends; its
    /// summary's `why` says what could not be seen.
    pub fn suspending(&self) -> BTreeSet<String> {
        self.summaries
            .iter()
            .filter(|(_, s)| s.effects.iter().any(|e| e.verb == Verb::Suspends))
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// The instances that may panic: a `panics` effect, or an unknown one
    /// (core-semantics §11.12).
    pub fn panicking(&self) -> BTreeSet<String> {
        self.summaries
            .iter()
            .filter(|(_, s)| s.unknown || s.effects.iter().any(|e| e.verb == Verb::Panics))
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// `{"functions": [{"instance", "effects", "unknown_because", "sites":
    /// [{"block", "effects"}], "par_conflicts": [{"region", "line",
    /// "branches", "first": {"block", "effect"}, "second"}]}]}`, instances
    /// in name order: the output of `karac __mir-effects`.
    pub fn to_json(&self) -> serde_json::Value {
        use serde_json::json;
        let fns: Vec<_> = self
            .summaries
            .iter()
            .map(|(name, s)| {
                let sites: Vec<_> = self.sites.get(name).map_or(Vec::new(), |v| {
                    v.iter()
                        .map(|site| json!({"block": site.block.0, "effects": site.effects.display()}))
                        .collect()
                });
                let par: Vec<_> = self.par_conflicts.get(name).map_or(Vec::new(), |v| {
                    v.iter()
                        .map(|c| {
                            json!({
                                "region": c.region,
                                "line": c.line,
                                "branches": [c.branches.0, c.branches.1],
                                "first": {"block": c.first.0 .0, "effect": c.first.1},
                                "second": {"block": c.second.0 .0, "effect": c.second.1},
                            })
                        })
                        .collect()
                });
                json!({
                    "instance": name,
                    "effects": s.display(),
                    "unknown_because": s.why.iter().collect::<Vec<_>>(),
                    "sites": sites,
                    "par_conflicts": par,
                })
            })
            .collect();
        json!({ "functions": fns })
    }
}

/// Do two effects need to keep their order (D6)? `may_alias` answers
/// whether two distinct roots (parameters or locals of one body) can name
/// the same value, e.g. two `ref` parameters.
pub fn conflicts(a: &Effect, b: &Effect, may_alias: &dyn Fn(&Key, &Key) -> bool) -> bool {
    use Verb::*;
    let ordered = matches!(
        (a.verb, b.verb),
        (Reads, Writes)
            | (Writes, Reads)
            | (Writes, Writes)
            | (Sends, Sends)
            | (Receives, Receives)
    );
    ordered && a.class == b.class && keys_overlap(&a.key, &b.key, may_alias)
}

/// Do two effect sets need to keep their order? An unknown set conflicts
/// with anything that has an effect that keeps an order, and so does a set
/// that still calls a parameter's function value, whose effects only the
/// caller knows.
pub fn sets_conflict(a: &EffectSet, b: &EffectSet, may_alias: &dyn Fn(&Key, &Key) -> bool) -> bool {
    conflict_witness(a, b, may_alias).is_some()
}

/// The first pair of effects, one from each set, that must keep their
/// order, displayed.
pub fn conflict_witness(
    a: &EffectSet,
    b: &EffectSet,
    may_alias: &dyn Fn(&Key, &Key) -> bool,
) -> Option<(String, String)> {
    let (a, b) = (&*bounded(a), &*bounded(b));
    if let (Some(x), Some(y)) = (top(a), ordered_effect(b)) {
        return Some((x, y));
    }
    if let (Some(x), Some(y)) = (ordered_effect(a), top(b)) {
        return Some((x, y));
    }
    a.effects.iter().find_map(|x| {
        b.effects
            .iter()
            .find(|y| conflicts(x, y, may_alias))
            .map(|y| (x.display(), y.display()))
    })
}

/// `s` with each `dyn` call whose type declares its effects
/// ([`Slot::bound`]) replaced by those effects.
fn bounded(s: &EffectSet) -> std::borrow::Cow<'_, EffectSet> {
    if s.slots.iter().all(|x| x.bound.is_none()) {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = s.clone();
    out.slots.retain(|x| x.bound.is_none());
    for x in &s.slots {
        out.effects.extend(x.bound.iter().flatten().cloned());
    }
    std::borrow::Cow::Owned(out)
}

/// What makes a set conflict with everything: an unknown callee, or a call
/// through a parameter's function value. An unknown names its first reason,
/// so a refused `par` says which call it could not see through
/// (B-2026-10-27-2); a bare `unknown` gave a reader nothing to change.
fn top(s: &EffectSet) -> Option<String> {
    if s.unknown {
        // A reason starts with the body it arose in (`main.c0: a call
        // through a value`), a name the program never wrote.
        return Some(match s.why.iter().next() {
            Some(why) => {
                let why = match why.split_once(": ") {
                    Some((body, rest)) if !body.contains(' ') => rest,
                    _ => why,
                };
                format!("unknown ({why})")
            }
            None => "unknown".to_string(),
        });
    }
    s.calls
        .iter()
        .next()
        .map(|p| format!("calls(p{p})"))
        .or_else(|| {
            s.stored
                .iter()
                .next()
                .map(|k| format!("calls(in {})", key_text(k)))
        })
        .or_else(|| s.slots.iter().next().map(Slot::display))
}

/// An effect of `s` that an unknown effect would conflict with: one that
/// keeps an order, on a value someone else can name.
fn ordered_effect(s: &EffectSet) -> Option<String> {
    use Verb::*;
    top(s).or_else(|| {
        s.effects
            .iter()
            .find(|e| matches!(e.verb, Reads | Writes | Sends | Receives) && e.key != Key::Fresh)
            .map(Effect::display)
    })
}

fn keys_overlap(a: &Key, b: &Key, may_alias: &dyn Fn(&Key, &Key) -> bool) -> bool {
    match (a, b) {
        (Key::Fresh, _) | (_, Key::Fresh) => false,
        (Key::Any, _) | (_, Key::Any) => true,
        (Key::Param(r1, p1) | Key::Local(r1, p1), Key::Param(r2, p2) | Key::Local(r2, p2)) => {
            let same_root = r1 == r2 && std::mem::discriminant(a) == std::mem::discriminant(b);
            // One path is a prefix of the other: the same value or a part of
            // it. Two different fields can still hold clones of one handle.
            let n = p1.len().min(p2.len());
            (same_root && p1[..n] == p2[..n]) || may_alias(a, b)
        }
    }
}

/// Where each local's value may come from, in one body: what decides
/// whether two keys can name the same value (D6, "when the compiler cannot
/// tell whether two such values are the same, they conflict"), and whether
/// a value is made inside a `par` branch.
///
/// An edge `a -> b` says `b` may hold a value that `a` held, or part of
/// one: an assignment, a projection, an aggregate, a call's result from its
/// arguments, and an argument stored into another that the callee can
/// write through (a reference, a `shared` handle, a closure). When the
/// receiving local is itself such a reference, the edge also runs back,
/// since writing through it changes what it points to. Every parameter
/// comes from one origin, the caller, which may pass one value (or clones
/// of one handle) twice. Scalars and strings hold no resource and are left
/// out. The relation ignores order, so a value is assumed to hold anything
/// that ever flows into its local.
pub struct Origins {
    /// Per local, the locals it receives values from directly; the extra
    /// last entry is the caller.
    preds: Vec<Vec<u32>>,
    /// Per local, the blocks that assign it.
    assigned: Vec<BTreeSet<BasicBlock>>,
    cache: RefCell<BTreeMap<u32, Rc<BTreeSet<u32>>>>,
}

impl Origins {
    pub fn of(body: &Body, tys: &TyInterner) -> Origins {
        let tcx = tys.tcx();
        let n = body.locals.len();
        let carries: Vec<bool> = body
            .locals
            .iter()
            .map(|d| carries_value(tcx, d.ty))
            .collect();
        // A local another value can be stored into: a `ref Sender[i64]`
        // takes in nothing that holds a resource, so a `par` branch that
        // borrows two channels does not make them one (B-2026-11-15-87).
        let by_ref: Vec<bool> = body
            .locals
            .iter()
            .map(|d| writes_through(tcx, d.ty, 0))
            .collect();
        let mut preds: Vec<Vec<u32>> = vec![Vec::new(); n + 1];
        let mut assigned = vec![BTreeSet::new(); n];
        let flow = |preds: &mut Vec<Vec<u32>>, src: usize, dst: usize, back: bool| {
            if src == dst || !carries[src] || !carries[dst] {
                return;
            }
            preds[dst].push(src as u32);
            if back && by_ref[dst] {
                preds[src].push(dst as u32);
            }
        };
        // A hidden provider parameter comes from a caller of its own: each
        // resource's provider is a value its own `with_provider` moved in,
        // so two of them never hold one value, and a provider bound to two
        // resources must be `sync` to cross a task (core semantics §14.4,
        // §14.9). Every origin from `n` up is a caller (B-2026-11-16-274).
        let mut hidden = n as u32;
        for a in body.args() {
            if carries[a.index()] {
                let from = if crate::mir::providers::is_provider_param(body.local(a)) {
                    hidden += 1;
                    hidden
                } else {
                    n as u32
                };
                preds[a.index()].push(from);
            }
        }
        let root = |o: &Operand| o.place().map(|p| p.local.index());
        for (bi, bb) in body.blocks.iter().enumerate() {
            let block = BasicBlock(bi as u32);
            for st in &bb.statements {
                let StatementKind::Assign(dst, rv) = &st.kind else {
                    continue;
                };
                let d = dst.local.index();
                assigned[d].insert(block);
                let srcs: Vec<usize> = match rv {
                    Rvalue::Use(o) | Rvalue::UnaryOp(_, o) | Rvalue::Cast(_, o, _) => {
                        root(o).into_iter().collect()
                    }
                    Rvalue::Ref(_, p)
                    | Rvalue::Retain(p)
                    | Rvalue::Discriminant(p)
                    | Rvalue::Len(p) => vec![p.local.index()],
                    Rvalue::BinaryOp(_, x, y) | Rvalue::CheckedBinaryOp(_, x, y) => {
                        [x, y].into_iter().filter_map(root).collect()
                    }
                    Rvalue::Aggregate(_, ops) => ops.iter().filter_map(root).collect(),
                    Rvalue::NullaryOp(..) => Vec::new(),
                };
                for src in srcs {
                    flow(&mut preds, src, d, true);
                }
            }
            if let TerminatorKind::Call {
                func,
                args,
                destination,
                ..
            } = &bb.terminator.kind
            {
                let d = destination.local.index();
                assigned[d].insert(block);
                // A scalar or string read through a reference (a task's
                // `Copy` capture, `(*env).0`) holds no resource, whatever
                // local it is read from.
                let holds = |o: &&Operand| {
                    o.place().is_none_or(|p| {
                        p.projection.is_empty()
                            || !matches!(place_ty(body, tys, p), Ok(t) if !carries_value(tcx, t.ty))
                    })
                };
                let ins: Vec<usize> = std::iter::once(func)
                    .chain(args.iter().filter(holds))
                    .filter_map(root)
                    .collect();
                // `TaskGroup.spawn(&g, c)` stores the task's closure in the
                // group and writes nothing into the closure, so the values
                // two tasks capture stay apart (B-2026-10-21-68).
                let spawn = matches!(
                    func,
                    Operand::Const(Const { kind: ConstKind::FnDef(i), .. })
                        if i.name == "TaskGroup.spawn"
                );
                let task = args.get(1).and_then(root).filter(|_| spawn);
                for &a in &ins {
                    flow(&mut preds, a, d, true);
                    // The callee may store `a` through any argument it can
                    // write through.
                    for &b in &ins {
                        if by_ref[b] && Some(b) != task {
                            flow(&mut preds, a, b, false);
                        }
                    }
                }
            }
        }
        for p in &mut preds {
            p.sort_unstable();
            p.dedup();
        }
        Origins {
            preds,
            assigned,
            cache: RefCell::new(BTreeMap::new()),
        }
    }

    /// The caller, as an origin.
    fn caller(&self) -> u32 {
        self.assigned.len() as u32
    }

    /// Every local (and possibly the caller) whose value `l` may hold,
    /// `l` included.
    fn origins(&self, l: u32) -> Rc<BTreeSet<u32>> {
        if let Some(s) = self.cache.borrow().get(&l) {
            return s.clone();
        }
        let mut seen = BTreeSet::from([l]);
        let mut work = vec![l];
        while let Some(x) = work.pop() {
            for &p in self.preds.get(x as usize).map_or(&[][..], |v| v.as_slice()) {
                if seen.insert(p) {
                    work.push(p);
                }
            }
        }
        let s = Rc::new(seen);
        self.cache.borrow_mut().insert(l, s.clone());
        s
    }

    /// Can two keys of this body name the same value? Two distinct roots
    /// can when they share an origin; one root always can, since two of its
    /// fields may hold clones of one handle.
    pub fn may_alias(&self, a: &Key, b: &Key) -> bool {
        let root = |k: &Key| match k {
            Key::Param(r, _) | Key::Local(r, _) => Some(*r),
            _ => None,
        };
        match (a, b) {
            (Key::Fresh, _) | (_, Key::Fresh) => false,
            _ => match (root(a), root(b)) {
                (Some(x), Some(y)) if x == y => true,
                (Some(x), Some(y)) => {
                    let ox = self.origins(x);
                    self.origins(y).iter().any(|o| ox.contains(o))
                }
                _ => true,
            },
        }
    }

    /// A key as the body's callers see it: a local that may hold a value
    /// the caller passed is some value of its class; one that cannot was
    /// made inside the call.
    fn widen(&self, k: Key) -> Key {
        match k {
            Key::Local(r, _) if self.origins(r).iter().any(|&o| o >= self.caller()) => Key::Any,
            Key::Local(..) => Key::Fresh,
            k => k,
        }
    }

    /// Is every value `l` holds made inside `blocks`? It is when `l` and
    /// all its origins are assigned there and nowhere else.
    fn made_in(&self, l: u32, blocks: &BTreeSet<BasicBlock>) -> bool {
        let here = |x: u32| {
            self.assigned
                .get(x as usize)
                .is_some_and(|a| !a.is_empty() && a.is_subset(blocks))
        };
        self.origins(l).iter().all(|&x| here(x))
    }

    /// `s` with the keys on values made inside `blocks` made fresh.
    fn privatize(&self, s: &EffectSet, blocks: &BTreeSet<BasicBlock>) -> EffectSet {
        let mut out = s.clone();
        out.effects = s
            .effects
            .iter()
            .map(|e| {
                let mut e = e.clone();
                if let Key::Local(r, _) = e.key {
                    if self.made_in(r, blocks) {
                        e.key = Key::Fresh;
                    }
                }
                e
            })
            .collect();
        out
    }
}

/// Can a value of type `ty` hold a resource? Scalars and strings cannot,
/// nor can a reference to one.
fn carries_value(tcx: &TyCtxt, ty: Ty) -> bool {
    carries_at(tcx, ty, 0)
}

/// [`carries_value`] at nesting `depth`. A collection, tuple, array or
/// slice holds only its elements, so one of scalars and strings holds no
/// resource either: a byte buffer two `par` branches both read made the
/// two files they write look like one (B-2026-11-07-20).
fn carries_at(tcx: &TyCtxt, ty: Ty, depth: u32) -> bool {
    if depth > 4 {
        return true;
    }
    let mut t = ty;
    while let SK::Ref(i) | SK::MutRef(i) | SK::RawPtr { pointee: i, .. } = tcx.kind(t) {
        t = i;
    }
    match tcx.kind(t) {
        SK::Int(_)
        | SK::UInt(_)
        | SK::Float(_)
        | SK::Bool
        | SK::Char
        | SK::Str
        | SK::StaticStr
        | SK::Unit
        | SK::Never
        | SK::FnDef { .. } => false,
        SK::Tuple(l) | SK::Intrinsic { args: l, .. } => tcx
            .list(l)
            .into_iter()
            .any(|e| carries_at(tcx, e, depth + 1)),
        SK::Array { elem, .. } | SK::Slice { elem, .. } => carries_at(tcx, elem, depth + 1),
        _ => true,
    }
}

/// Can a value that holds a resource be stored through a value of type
/// `ty`? It can through a `mut ref`, a `shared` or `weak` handle, a raw
/// pointer or a function value, through a closure that captures one, and
/// through a `ref` to a value that can take one in ([`stores_behind_ref`]).
/// A `ref` is read-only otherwise, so a closure that captures `ref txa` and
/// `ref rxb` cannot put one channel where the other was (B-2026-11-15-87).
fn writes_through(tcx: &TyCtxt, ty: Ty, depth: u32) -> bool {
    if depth > 4 {
        return true;
    }
    match tcx.kind(ty) {
        SK::Ref(i) => stores_behind_ref(tcx, i, depth + 1),
        SK::Closure { captures: l, .. }
        | SK::Tuple(l)
        | SK::Adt { args: l, .. }
        | SK::Intrinsic { args: l, .. } => tcx
            .list(l)
            .into_iter()
            .any(|t| writes_through(tcx, t, depth + 1)),
        SK::Array { elem, .. } | SK::Slice { elem, .. } => writes_through(tcx, elem, depth + 1),
        _ => refers(tcx, ty, depth),
    }
}

/// Can a value that holds a resource be stored into a value of type `ty`
/// reached through a `ref`? Not into scalars, strings or collections of
/// them, nor into a struct whose fields cannot take one in. A library type
/// whose state is hidden (`Sender[T]`, `Mutex[T]`) takes in what its type
/// arguments hold, so a `Sender[i64]` takes in nothing and a
/// `Mutex[Vec[Sender[i64]]]` may take in a sender; one with no type
/// arguments (`TaskGroup`) may take in anything.
fn stores_behind_ref(tcx: &TyCtxt, ty: Ty, depth: u32) -> bool {
    if depth > 4 {
        return true;
    }
    if !carries_value(tcx, ty) {
        return false;
    }
    let any = |l: Vec<Ty>| l.into_iter().any(|t| stores_behind_ref(tcx, t, depth + 1));
    match tcx.kind(ty) {
        SK::Ref(i) => stores_behind_ref(tcx, i, depth + 1),
        SK::Tuple(l) | SK::Intrinsic { args: l, .. } => any(tcx.list(l)),
        SK::Array { elem, .. } | SK::Slice { elem, .. } => stores_behind_ref(tcx, elem, depth + 1),
        SK::Closure { captures: l, .. } => tcx
            .list(l)
            .into_iter()
            .any(|t| writes_through(tcx, t, depth + 1)),
        SK::Adt { .. } => {
            let Some((adt, args)) = tcx.adt_of(ty) else {
                return true;
            };
            if adt.variants.iter().all(|v| v.fields.is_empty()) {
                return args.is_empty() || args.iter().any(|&t| carries_value(tcx, t));
            }
            any(adt
                .variants
                .iter()
                .flat_map(|v| v.fields.iter().map(|(_, t)| tcx.subst(*t, &args, &[])))
                .collect())
        }
        _ => true,
    }
}

/// Can writing through a value of type `ty` change another value: is it,
/// or does it contain, a reference, a `shared` handle or a closure?
fn refers(tcx: &TyCtxt, ty: Ty, depth: u32) -> bool {
    if depth > 4 {
        return true;
    }
    match tcx.kind(ty) {
        SK::Ref(_)
        | SK::MutRef(_)
        | SK::RawPtr { .. }
        | SK::Shared { .. }
        | SK::Weak(_)
        | SK::Closure { .. }
        | SK::Fn { .. } => true,
        SK::Tuple(l) | SK::Adt { args: l, .. } | SK::Intrinsic { args: l, .. } => {
            tcx.list(l).into_iter().any(|t| refers(tcx, t, depth + 1))
        }
        SK::Array { elem, .. } | SK::Slice { elem, .. } => refers(tcx, elem, depth + 1),
        _ => false,
    }
}

/// The MIR table's effects for the native `(type, method)`, rendered
/// (`receives(Network)`, `suspends`): `None` for a native the table does
/// not know. For the library effects audit (`KARAC_EFFECT_AUDIT`), which
/// sets it beside each library function's `with` clause.
pub fn native_effect_names(base: &str, method: &str) -> Option<Vec<String>> {
    let table = buffered_socket_effects(base, method)?;
    Some(
        table
            .iter()
            .map(|(verb, res, _)| {
                if res.is_empty() {
                    verb.name().to_string()
                } else {
                    format!("{}({res})", verb.name())
                }
            })
            .collect(),
    )
}

/// Whether the native `name` may panic, by its own effects: it is known to,
/// or this table does not know it.
pub fn native_may_panic(name: &str) -> bool {
    let (base, method) = split_native(name);
    native_effects(base, method).is_none_or(|t| t.iter().any(|e| e.0 == Verb::Panics))
}

/// Whether `arg` of a call in `body` is a closure or function (or a
/// reference to one), which the callee may call.
pub fn is_fn_value(body: &Body, tys: &TyInterner, arg: &Operand) -> bool {
    let ty = match arg {
        Operand::Copy(p) | Operand::Move(p) => match place_ty(body, tys, p) {
            Ok(pt) => pt.ty,
            Err(_) => return true,
        },
        Operand::Const(c) => c.ty,
    };
    let tcx = tys.tcx();
    let mut t = ty;
    while let SK::Ref(i) | SK::MutRef(i) = tcx.kind(t) {
        t = i;
    }
    matches!(
        tcx.kind(t),
        SK::Closure { .. } | SK::FnDef { .. } | SK::Fn { .. }
    )
}

/// [`native_effects`] of a `BufReader`, `BufWriter` or `LinesIter` over a
/// connection: a read receives from it and a write sends to it, keyed by the
/// buffer as the connection's own calls are by the connection.
fn buffered_socket_effects(
    base: &str,
    method: &str,
) -> Option<Vec<(Verb, &'static str, Option<usize>)>> {
    use Verb::*;
    const HEAP: (Verb, &str, Option<usize>) = (Allocates, "Heap", None);
    Some(match (base, method) {
        ("BufReader", "read" | "read_line" | "read_to_string" | "fill_buf")
        | ("LinesIter", "next") => {
            vec![(Receives, "Network", Some(0)), (Suspends, "", None), HEAP]
        }
        ("BufWriter", "write" | "write_all" | "flush") => {
            vec![(Sends, "Network", Some(0)), (Suspends, "", None)]
        }
        _ => return native_effects(base, method),
    })
}

/// [`native_effects`] of a `BufReader` or `LinesIter` over a child's
/// output pipe, or a `BufWriter` over its stdin: the pipe's own effects,
/// keyed by the buffer, and the task suspends while the pipe is empty or
/// full (B-2026-11-27-76).
fn buffered_pipe_effects(
    base: &str,
    method: &str,
) -> Option<Vec<(Verb, &'static str, Option<usize>)>> {
    use Verb::*;
    const HEAP: (Verb, &str, Option<usize>) = (Allocates, "Heap", None);
    Some(match (base, method) {
        ("BufReader", "read" | "read_line" | "read_to_string" | "fill_buf")
        | ("LinesIter", "next") => {
            vec![(Receives, "ChildPipe", Some(0)), (Suspends, "", None), HEAP]
        }
        ("BufWriter", "write" | "write_all" | "flush") => {
            vec![(Sends, "ChildPipe", Some(0)), (Suspends, "", None)]
        }
        _ => return native_effects(base, method),
    })
}

/// What a library native does, by `(type, method)` with the type's
/// arguments stripped; `None` for a native this table does not know, which
/// the caller turns into an unknown effect. The `usize` is the argument
/// whose value keys the effect.
fn native_effects(base: &str, method: &str) -> Option<Vec<(Verb, &'static str, Option<usize>)>> {
    use Verb::*;
    const HEAP: (Verb, &str, Option<usize>) = (Allocates, "Heap", None);
    const PANICS: (Verb, &str, Option<usize>) = (Panics, "", None);
    Some(match (base, method) {
        ("println" | "print", "") => vec![(Writes, "Stdout", None), HEAP],
        ("eprintln" | "eprint", "") => vec![(Writes, "Stderr", None), HEAP],
        // `dbg` is transparent (design.md § dbg()): it never changes an
        // effect set or conflicts with anything, its stderr write included.
        ("dbg", "") => vec![],
        // The message a panic or a failed assertion prints on the way out
        // (core semantics §10.2). Its stderr write is the panic's own, so
        // it charges exactly what the abort after it does.
        ("panic_message", "") => vec![PANICS],
        // The kind the panic record gives the abort after it
        // (B-2026-11-05-18): a note for the report, which the abort charges.
        ("panic_kind" | "__karac_panic_kind", "") => vec![],
        // The bracket around a contract predicate only counts how deep the
        // thread is in one (B-2026-10-25-23).
        ("contract_enter" | "contract_exit", "") => vec![],
        // A `?` site's record in the error return trace, a debug aid that
        // only a diagnostic prints (design.md § Error return traces).
        (
            "error_trace_push"
            | "error_trace_clear"
            | "error_trace_mark"
            | "error_trace_clear_range",
            "",
        ) => vec![],
        // The end of a `Result` local, resolved before code generation
        // (`trace_drops`, B-2026-11-16-223).
        (crate::mir::trace_drops::MARKER | crate::mir::trace_drops::EXIT_MARKER, "") => vec![],
        // Fixing a new table's walk order where its type names a hasher.
        ("table_unkeyed", "") => vec![HEAP],
        // A `providers { FileSystem => p }` block registering `p` for its
        // files and ending that (core semantics §14.11).
        ("FileSystem", "enter") => vec![(Writes, "FileSystem", None), HEAP],
        ("FileSystem", "exit") => vec![(Writes, "FileSystem", None)],
        ("Network", "enter") => vec![(Sends, "Network", None), HEAP],
        ("Network", "exit") => vec![(Sends, "Network", None)],
        ("Stdout", "println" | "print" | "flush") => vec![(Writes, "Stdout", None), HEAP],
        ("Stderr", "println" | "print" | "flush") => vec![(Writes, "Stderr", None), HEAP],
        ("format", "") | (_, "to_string") => vec![HEAP],
        // The default providers' methods (core-semantics §14.7) are the
        // ambient resources' natives with a receiver first, a fresh value
        // that keys nothing.
        _ if super::providers::os_default(base, method).is_some() => {
            let (resource, method) = super::providers::os_default(base, method)?;
            let effects = native_effects(resource, &method)?;
            return Some(effects.into_iter().map(|(v, r, _)| (v, r, None)).collect());
        }
        ("Env", "args" | "var" | "temp_dir") => vec![(Reads, "Env", None), HEAP],
        // Fixed for the process, so reading it touches nothing.
        ("process", "id") => vec![],
        ("Env", "set" | "remove") => vec![(Writes, "Env", None), HEAP],
        ("Clock", "now" | "monotonic_ns" | "wall_ns") => vec![(Reads, "Clock", None)],
        // Drawing a number advances the source, so two draws on one source
        // keep their order (legacy called this a read).
        ("RandomSource", "next_u64" | "next_i64" | "next_f64") => {
            vec![(Writes, "RandomSource", Some(0))]
        }
        ("Atomic" | "Mutex", "new") => vec![HEAP],
        // A timer wait suspends its task (core-semantics §11.8, B-2026-11-27-72).
        ("sleep_ms" | "__sleep_ns", "") => vec![(Suspends, "", None)],
        // A `select` (core-semantics §11.11): the count of channel changes
        // touches nothing, and the wait with no arm ready suspends.
        ("__select_epoch", "") => vec![],
        // A task's teardown (core-semantics §11.9): flags of the running
        // task.
        ("__cancelled" | "__unwinding" | "__unwind" | "__cleanup", "") => vec![],
        // An `Abort` in a program with an isolating group (§11.12).
        ("__panic", "") => vec![PANICS],
        ("__select_park", "") => vec![(Suspends, "", None)],
        // The collections the MIR interpreter implements natively: they
        // allocate, and an out-of-range index or a missing key panics.
        // `Option`/`Result` combinators are here too; a closure they take is
        // charged below, with every native's closure arguments.
        // `str` is a borrowed string's natives (`str.char_at_byte`, `str.len`,
        // ...), which the library's Kāra parsers, splitters and trimmers
        // call: they read the text they are handed and nothing else
        // (B-2026-11-07-36: they were `unknown`, so two branches that
        // parsed a number conflicted).
        (
            "String" | "str" | "Vec" | "VecDeque" | "Map" | "Set" | "SortedMap" | "SortedSet"
            | "Entry" | "Slice" | "Array" | "Option" | "Result",
            _,
        ) => vec![HEAP, PANICS],
        (_, "as_slice" | "as_mut_slice" | "slice" | "slice_mut") => vec![PANICS],
        (_, "clone") => vec![HEAP],
        // Arithmetic, conversions and predicates on scalars touch no
        // resource; an overflow or a checked conversion can panic.
        (
            "bool" | "char" | "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8" | "u16"
            | "u32" | "u64" | "u128" | "usize" | "f16" | "bf16" | "f32" | "f64",
            _,
        ) => vec![PANICS],
        ("Ordering", _) => vec![],
        // A comparison native on a user type is a derived one: it reads its
        // operands and nothing else.
        (_, "cmp" | "partial_cmp" | "eq" | "ne") => vec![PANICS],
        // Atomics and locks are how concurrent branches and tasks share
        // mutable state (design.md "Locks and atomics"), so their operations
        // order nothing; taking a lock may wait, which suspends the task
        // (core-semantics §11.8, B-2026-11-27-10), as a join and a channel
        // wait do.
        ("Atomic", "load" | "store" | "swap" | "compare_exchange" | "fetch_add" | "fetch_sub") => {
            vec![]
        }
        ("Mutex", "lock" | "acquire") => vec![(Suspends, "", None)],
        // The try form never waits (B-2026-11-19-30).
        ("Mutex", "try_lock" | "try_mark" | "held_value") => vec![],
        // A group's own natives; `spawn` is charged with its task's effects
        // in `call_effects`.
        (
            "TaskGroup",
            "new" | "isolating" | "end" | "drop" | "cancel" | "__deadline_at" | "__hidden",
        ) => {
            vec![HEAP]
        }
        ("TaskHandle", "join" | "try_join") => vec![(Suspends, "", None)],
        // A spawn that waits for a slot suspends the spawner (review-thread
        // ruling 2026-12-02, B-2026-12-03-2); `call_effects` adds the
        // task's own effects.
        ("TaskGroup", "spawn") => vec![(Suspends, "", None), HEAP],
        ("Mutex", "release") => vec![],
        // D6: channels and connections key their effects by the endpoint
        // (argument 0, the receiver); files by the open file. These have no
        // MIR natives yet (M2 brings the I/O intrinsics); the entries fix
        // the keying the conflict rule relies on.
        ("Channel", "new") => vec![HEAP],
        ("Sender", "send") => vec![(Sends, "Channel", Some(0)), (Suspends, "", None)],
        ("Sender", "try_send") => vec![(Sends, "Channel", Some(0))],
        ("Receiver", "recv") => vec![(Receives, "Channel", Some(0)), (Suspends, "", None)],
        ("Receiver", "try_recv") => vec![(Receives, "Channel", Some(0))],
        ("Receiver", "__closed") => vec![(Receives, "Channel", Some(0))],
        // Building the iterator receives nothing; its `next` does. A
        // blocking receive sends nothing (review-thread ruling 2026-12-02,
        // B-2026-12-03-2). Both fell to the channels' catch-all.
        ("Receiver", "into_iter") => vec![],
        ("Receiver", "recv_blocking") => vec![(Receives, "Channel", Some(0)), (Blocks, "", None)],
        // A socket wait suspends its task (core-semantics §11.8); binding,
        // a shutdown and a UDP `connect` wait on no peer and carry no wait
        // effect (B-2026-11-27-72).
        ("TlsStream", "write") => vec![(Sends, "Network", Some(0)), (Suspends, "", None)],
        ("TlsStream", "shutdown_write") => vec![(Sends, "Network", Some(0))],
        ("TlsStream", "read") => vec![(Receives, "Network", Some(0)), (Suspends, "", None)],
        // Opening a connection or a listener sends and receives on the
        // network; accepting receives on the listener (core semantics
        // §14.12: two clients of the real network do not conflict).
        // A socket's own address, a second handle to it, and its read
        // timeout: docs/library/io.md gives them no effect clause, so they
        // order nothing; the address and the handle are allocated
        // (B-2026-11-07-27: they were `unknown`, and conflicted with any
        // branch that printed or used another socket).
        ("TcpListener" | "UdpSocket" | "TlsListener", "local_addr")
        | ("TcpStream" | "UdpSocket", "try_clone") => vec![HEAP],
        ("TcpStream" | "UdpSocket" | "TlsStream" | "WebSocket", "set_read_timeout") => vec![],
        ("TcpStream", "connect") => vec![
            (Sends, "Network", None),
            (Receives, "Network", None),
            (Suspends, "", None),
        ],
        // A UDP or TLS bind as a TCP one; a TLS accept as a TCP one, its
        // handshake running in the stream's first read or write. They fell
        // to the sockets' catch-all, which adds `blocks` (the library
        // effects audit, 2026-12-02).
        ("TcpListener", "bind") | ("UdpSocket", "bind") | ("TlsListener", "bind_tls") => {
            vec![(Sends, "Network", None), (Receives, "Network", None)]
        }
        ("TcpListener" | "TlsListener", "accept") => {
            vec![(Receives, "Network", Some(0)), (Suspends, "", None)]
        }
        ("TcpStream", "shutdown_write") => vec![(Sends, "Network", Some(0))],
        // Closing a socket sends its FIN (and a TLS stream's `close_notify`)
        // and waits for no peer; adopting a descriptor touches no peer
        // (review-thread ruling 2026-12-02, B-2026-12-03-2). Both fell to
        // the sockets' catch-all.
        ("TcpListener" | "TcpStream" | "TlsListener" | "TlsStream" | "UdpSocket", "drop") => {
            vec![(Sends, "Network", Some(0))]
        }
        ("TcpStream", "__adopt") => vec![],
        ("TcpStream", "write" | "write_all" | "flush") => {
            vec![(Sends, "Network", Some(0)), (Suspends, "", None)]
        }
        ("TcpStream", "read" | "read_line" | "read_to_string") => {
            vec![(Receives, "Network", Some(0)), (Suspends, "", None)]
        }
        ("UdpSocket", "send_to" | "send") => {
            vec![(Sends, "Network", Some(0)), (Suspends, "", None)]
        }
        ("UdpSocket", "connect") => vec![(Sends, "Network", Some(0))],
        ("UdpSocket", "recv_from" | "recv") => {
            vec![(Receives, "Network", Some(0)), (Suspends, "", None)]
        }
        ("File", "write" | "write_all" | "flush") => {
            vec![(Writes, "File", Some(0)), (Blocks, "", None)]
        }
        ("File", "read" | "read_line" | "read_to_string") => {
            vec![(Reads, "File", Some(0)), (Blocks, "", None)]
        }
        // A buffered reader or writer is keyed like the file it took; a
        // `LinesIter`'s `next` reads its reader, and a read appends to a
        // `String`. Making one, `lines()` and `consume` touch no file.
        ("BufReader" | "BufWriter", "new" | "with_capacity") => vec![HEAP],
        ("BufReader", "read" | "read_line" | "read_to_string") | ("LinesIter", "next") => {
            vec![(Reads, "File", Some(0)), (Blocks, "", None), HEAP]
        }
        ("BufReader", "lines" | "consume") => vec![],
        // A view of the buffer, refilled from the file when empty
        // (B-2026-10-14-72).
        ("BufReader", "fill_buf") => vec![(Reads, "File", Some(0)), (Blocks, "", None)],
        ("BufWriter", "write" | "write_all" | "flush") => {
            vec![(Writes, "File", Some(0)), (Blocks, "", None)]
        }
        // Starting, waiting on or killing a child sends to the process
        // table (`sends(ProcessTable)` in the library); a call on one child
        // is keyed by it, so two children's waits do not conflict. Its pipes
        // are keyed by the pipe value, like a connection.
        // A wait on a child, and a read or write of its pipes, suspends
        // the task rather than holding its worker (core-semantics §11.8,
        // B-2026-11-27-75), as a socket's does.
        // Starting a program, and polling or signalling a child, return at
        // once: no `blocks`.
        ("Command", "spawn" | "__spawn_for_output") => {
            vec![(Sends, "ProcessTable", None), HEAP]
        }
        ("Command", "output" | "status") => {
            vec![(Sends, "ProcessTable", None), (Suspends, "", None), HEAP]
        }
        ("Command", _) => vec![HEAP],
        ("Child", "wait" | "wait_with_output") => {
            vec![(Sends, "ProcessTable", Some(0)), (Suspends, "", None), HEAP]
        }
        ("Child", "try_wait" | "kill") => vec![(Sends, "ProcessTable", Some(0)), HEAP],
        ("ChildStdin", "write" | "write_all") => {
            vec![(Sends, "ChildPipe", Some(0)), (Suspends, "", None)]
        }
        ("ChildStdin", "flush") => vec![(Sends, "ChildPipe", Some(0)), (Blocks, "", None)],
        // Closing the pipe waits for nothing.
        ("ChildStdin", "close") => vec![(Sends, "ChildPipe", Some(0))],
        ("ChildStdout" | "ChildStderr", "read" | "read_to_end" | "read_to_string") => {
            vec![(Receives, "ChildPipe", Some(0)), (Suspends, "", None), HEAP]
        }
        // Taking a child's pipe hands out a handle; the I/O is on the pipe.
        // A `Stdio` is a handle built from a file or pipe, touching neither.
        ("Child", "stdin" | "stdout" | "stderr" | "id") | ("Stdio", _) => vec![HEAP],
        // An HTTP request or response is a plain value once received: its
        // accessors and builders only allocate.
        ("Request" | "Response" | "HttpError", _) => vec![HEAP],
        ("Client", "new" | "request")
        | ("RequestBuilder", "header" | "body" | "body_bytes" | "timeout") => {
            vec![HEAP]
        }
        // A client call opens its own connection, so there is no value to
        // key it by: it sends and receives on the network as a whole.
        ("Client", "get" | "post") | ("RequestBuilder", "send") => vec![
            (Sends, "Network", None),
            (Receives, "Network", None),
            (Suspends, "", None),
            HEAP,
        ],
        // Paths name files by string value, which a key cannot follow: the
        // whole file system is the resource.
        (
            "fs" | "FileSystem",
            "write" | "append" | "remove" | "create_dir" | "create_dir_all" | "remove_file"
            | "remove_dir" | "remove_dir_all" | "rename" | "write_bytes" | "symlink"
            | "set_permissions" | "set_modified",
        ) => {
            vec![(Writes, "FileSystem", None), (Blocks, "", None), HEAP]
        }
        (
            "fs" | "FileSystem",
            "read_to_string" | "read" | "read_lines" | "exists" | "metadata" | "read_dir"
            | "read_bytes" | "read_link" | "symlink_metadata",
        ) => {
            vec![(Reads, "FileSystem", None), (Blocks, "", None), HEAP]
        }
        ("fs" | "FileSystem", "copy") => vec![
            (Reads, "FileSystem", None),
            (Writes, "FileSystem", None),
            (Blocks, "", None),
            HEAP,
        ],
        ("File", "open") => vec![(Reads, "FileSystem", None), (Blocks, "", None), HEAP],
        ("File", "create") => vec![(Writes, "FileSystem", None), (Blocks, "", None), HEAP],
        // Seeking moves the open file's position as a read does, so it has
        // a read's effects (io.md: `reads(self) blocks`; review-thread
        // ruling 2026-12-02, B-2026-12-03-2).
        ("File", "seek") => vec![(Reads, "File", Some(0)), (Blocks, "", None)],
        // The options are run-time values, so opening has both effects
        // (B-2026-10-15-28).
        ("OpenOptions", "open") => vec![
            (Reads, "FileSystem", None),
            (Writes, "FileSystem", None),
            (Blocks, "", None),
            HEAP,
        ],
        ("File", "set_len") => vec![(Writes, "File", Some(0)), (Blocks, "", None)],
        // The open file's size, kind, time and mode, by fstat
        // (B-2026-11-27-99).
        ("File", "metadata") => vec![(Reads, "File", Some(0)), (Blocks, "", None)],
        // Building the options touches nothing.
        ("File", "options") | ("OpenOptions", _) => vec![],
        // A read advances the stream, so it writes (core semantics §14.10).
        ("Stdin", "read_line" | "read_to_string" | "lines") => {
            vec![(Writes, "Stdin", None), (Blocks, "", None), HEAP]
        }
        // Pure libraries over values: they allocate, and a bad index or
        // argument panics. Parsing command-line arguments reads them.
        ("Json" | "Arg" | "Stats", _) => vec![HEAP, PANICS],
        // The regex natives allocate and never panic: an offset outside the
        // text or off a character boundary finds no match, and a pattern
        // that does not compile has no groups and no matches
        // (docs/library/regex.md § Effects). `Regex` and `Match` have no
        // natives; their methods are Kāra, inferred from their bodies.
        ("RegexEngine", _) => vec![HEAP],
        ("Parser", "parse") => vec![(Reads, "Env", None), HEAP, PANICS],
        ("Parser", _) => vec![HEAP, PANICS],
        ("format_spec", "") => vec![HEAP],
        ("debug_string", "") => vec![HEAP],
        // A tracing value is built without emitting it; the stdout exporter
        // prints. `Log.*` is left out: it calls whichever exporter is
        // registered, which can be the program's own.
        ("Span" | "LogEvent", _) => vec![HEAP],
        ("StdoutExporter", "export_event" | "export_span") => {
            vec![(Writes, "Stdout", None), HEAP]
        }
        ("NoOpExporter", "export_event" | "export_span") => vec![],
        ("usleep", "") => vec![(Blocks, "", None)],
        // A fence orders memory accesses, not effects; the scheduler
        // queries read the scheduler's state.
        ("fence" | "compiler_fence", "") => vec![],
        ("list_par_blocks" | "list_tasks", "") => vec![(Reads, "Scheduler", None), HEAP],
        ("has_debug_metadata", "") => vec![],
        // `std.log`'s natives, called only from its transparent functions.
        (b, "") if b.ends_with("$std_log") => vec![],
        // Every other native the interpreter dispatches, the sweep after
        // B-2026-11-07-27 and -36 (`effects_every_interpreted_native_has_an_effect_set`
        // reads them off `fn native`). A method no arm above names gets its family's
        // whole effect set, keyed as that family keys it: wider than the
        // method needs, never `unknown`, which conflicts with everything.
        ("Arena" | "Interner", _) => vec![HEAP, PANICS],
        ("Atomic", _) | ("Mutex", "get_mut" | "into_inner") => vec![],
        ("BoundedChannel", "new") => vec![HEAP],
        ("Channel" | "BoundedChannel" | "Sender" | "Receiver", _) => vec![
            (Sends, "Channel", Some(0)),
            (Receives, "Channel", Some(0)),
            (Blocks, "", None),
            HEAP,
        ],
        ("BufReader" | "BufWriter" | "LinesIter", _) => vec![
            (Reads, "File", Some(0)),
            (Writes, "File", Some(0)),
            (Blocks, "", None),
            HEAP,
        ],
        ("Child", _) => vec![(Sends, "ProcessTable", Some(0)), (Blocks, "", None), HEAP],
        ("ChildStdin" | "ChildStdout" | "ChildStderr", _) => vec![
            (Sends, "ChildPipe", Some(0)),
            (Receives, "ChildPipe", Some(0)),
            (Blocks, "", None),
            HEAP,
        ],
        ("Client" | "RequestBuilder", _) => vec![
            (Sends, "Network", None),
            (Receives, "Network", None),
            (Blocks, "", None),
            HEAP,
        ],
        ("TcpListener" | "TcpStream" | "TlsListener" | "TlsStream" | "UdpSocket", _) => vec![
            (Sends, "Network", Some(0)),
            (Receives, "Network", Some(0)),
            (Blocks, "", None),
            HEAP,
        ],
        ("FileSystem", _) => vec![
            (Reads, "FileSystem", None),
            (Writes, "FileSystem", None),
            (Blocks, "", None),
            HEAP,
        ],
        // Pure computations over values.
        ("CryptoSha2" | "CryptoHmac" | "CryptoLegacy" | "CryptoCt", _) => vec![HEAP],
        ("Cpu", "supports") | ("Secret" | "StableHash", _) | ("mem", "replace" | "swap") => {
            vec![]
        }
        // A library hasher's digest of its bytes (B-2026-11-17-66).
        ("SipHash13BuildHasher" | "FxBuildHasher", "digest") => vec![],
        ("ref_eq" | "identity_handle_address", "") => vec![],
        ("Vector", _) => vec![PANICS],
        ("compiler", "error") => vec![PANICS],
        // Leaving a critical section and returning a pooled connection
        // release what the program held; so does a pool slot giving its
        // count back.
        ("CriticalSectionGuard", "drop") | ("PooledConnection", _) | ("PoolSlot", _) => {
            vec![]
        }
        // A closure handed to `get_or_init` is charged as every native's
        // closure argument is; the first caller may wait for it.
        ("LazyLock", "new") => vec![HEAP],
        ("OnceCell" | "OnceLock", _) => vec![(Blocks, "", None), HEAP],
        ("Pool" | "Semaphore", _) => vec![(Blocks, "", None), HEAP],
        ("RateLimiter", _) => vec![(Reads, "Clock", None), (Blocks, "", None), HEAP],
        ("Runtime", "list_par_blocks" | "list_tasks") => vec![(Reads, "Scheduler", None), HEAP],
        ("Runtime", "has_debug_metadata") => vec![],
        ("StdinLines", "next") => vec![(Writes, "Stdin", None), (Blocks, "", None), HEAP],
        ("TaskGroup", _) => vec![HEAP],
        ("TaskHandle", _) => vec![(Blocks, "", None)],
        _ => return None,
    })
}

/// `Vec[i64].push` -> (`Vec`, `push`); `println` -> (`println`, ``). The
/// split is at the last `.` outside brackets, as the interpreter does.
fn split_native(name: &str) -> (&str, &str) {
    let mut depth = 0i32;
    let mut dot = None;
    for (i, c) in name.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth -= 1,
            '.' if depth == 0 => dot = Some(i),
            _ => {}
        }
    }
    let (ty, method) = match dot {
        Some(i) => (&name[..i], &name[i + 1..]),
        None => (name, ""),
    };
    (ty.split('[').next().unwrap_or(ty), method)
}

struct Analysis<'p> {
    program: &'p Program,
    tys: &'p TyInterner,
}

/// The body whose `par` region [`Analysis::through_callers`] checks, and
/// what it needs to read every other body's effects.
struct Caller<'a> {
    name: &'a str,
    body: &'a Body,
    origins: &'a Origins,
    report: &'a EffectReport,
    all: &'a [Origins],
    index: &'a BTreeMap<&'a str, usize>,
    made: &'a BTreeMap<String, EffectSet>,
}

impl<'p> Analysis<'p> {
    /// The bodies `body` may run: direct callees, closures handed to a
    /// native, and the `Drop` bodies its drops reach.
    fn callees(&self, body: &Body) -> Vec<String> {
        body.blocks
            .iter()
            .flat_map(|bb| self.block_callees(body, bb))
            .collect()
    }

    /// The bodies one block of `body` can run: see [`Analysis::callees`].
    fn block_callees(&self, body: &Body, bb: &BasicBlockData) -> Vec<String> {
        let mut out = Vec::new();
        match &bb.terminator.kind {
            // A `dyn` method call runs the method of any table.
            TerminatorKind::Call {
                func:
                    Operand::Const(Const {
                        kind: ConstKind::DynSlot { dyn_ty, slot },
                        ..
                    }),
                ..
            } => out.extend(
                self.program
                    .vtables
                    .iter()
                    .filter(|vt| vt.dyn_ty == *dyn_ty)
                    .filter_map(|vt| vt.slots.get(*slot as usize))
                    .filter(|m| self.program.bodies.contains_key(*m))
                    .cloned(),
            ),
            TerminatorKind::Call {
                func:
                    Operand::Const(Const {
                        kind: ConstKind::FnDef(inst),
                        ..
                    }),
                args,
                ..
            } => {
                if self.program.bodies.contains_key(&inst.name) {
                    out.push(inst.name.clone());
                }
                // A call on a resource runs the method of every
                // provider bound to it.
                if let Some((_, _, impls)) = self.resource_call(&inst.name) {
                    out.extend(impls);
                }
                // A native runs the element impls of the values it holds.
                if inst.def == DefId(u32::MAX) {
                    out.extend(self.elem_impl_calls(body, &inst.name, args));
                }
                // A function value passed along may run in the callee.
                for a in args {
                    out.extend(self.fn_value_bodies(body, a));
                }
            }
            TerminatorKind::Drop { place, .. } => {
                if let Ok(pt) = place_ty(body, self.tys, place) {
                    let mut seen = Vec::new();
                    self.drop_bodies(pt.ty, &mut seen, &mut out);
                }
            }
            _ => {}
        }
        // A closure or function item made as a value captures the
        // providers its body needs (core semantics §14.3).
        for st in &bb.statements {
            if let StatementKind::Assign(_, rv) = &st.kind {
                out.extend(self.made_fn_values(rv));
            }
        }
        out
    }

    /// `name` as a call on a resource the program declares (`R.m`, core
    /// semantics §14.2): the resource, whether the method reads or writes
    /// it, and the method's instance for every provider bound to it.
    fn resource_call(&self, name: &str) -> Option<(&'p String, Access, Vec<String>)> {
        let (r, m) = name.split_once('.')?;
        let (resource, decl) = self.program.resources.get_key_value(r)?;
        let access = if *decl.methods.get(m)? {
            Access::Writes
        } else {
            Access::Reads
        };
        // A stream's `print` calls its provider's `write` (§14.10), and an
        // open its `open` (§14.11).
        let via = super::providers::via_method(r, m);
        let impls = decl
            .impls
            .values()
            .filter_map(|ms| ms.get(m).or_else(|| ms.get(via)).cloned())
            .collect();
        Some((resource, access, impls))
    }

    /// The default provider's method a call on a resource, `R.m`, runs
    /// when no override binds `R`: it runs where the call is.
    fn default_methods(&self, name: &str) -> Vec<String> {
        let Some((r, m)) = name.split_once('.') else {
            return Vec::new();
        };
        let Some(decl) = self.program.resources.get(r) else {
            return Vec::new();
        };
        let via = super::providers::via_method(r, m);
        decl.default
            .and_then(|t| decl.impls.get(&t))
            .and_then(|ms| ms.get(m).or_else(|| ms.get(via)).cloned())
            .into_iter()
            .collect()
    }

    /// Every method of the provider type `t` bound to `r`, which runs with
    /// the bindings in scope at the `with_provider` that binds it (core
    /// semantics §14.4, B-2026-11-25-50).
    fn provider_methods(&self, r: &str, t: Ty) -> Vec<String> {
        let t = self.tys.pointee(t).unwrap_or(t);
        self.program
            .resources
            .get(r)
            .and_then(|d| d.impls.get(&t))
            .map(|ms| ms.values().cloned().collect())
            .unwrap_or_default()
    }

    /// The effects `body`'s own clause declares on resources the program
    /// declares itself (design.md § User-declared resources: "It enters
    /// the effect graph where a function declares it"). Such a resource
    /// has no operation a body performs, so without these a call charged
    /// nothing for it, and two `par` branches writing it ran unrefused
    /// (B-2026-11-04-25). A resource is a class with no value to key it,
    /// so the effect overlaps every other on it.
    ///
    /// A clause on a built-in resource counts too: a caller is charged the
    /// declared contract, not only what the body happens to do today, so a
    /// library can reserve an effect and a change inside it cannot change
    /// which callers' `par` blocks compile (design.md §12, B-2026-11-04-26).
    /// Lowering leaves out what a value keys more finely than a clause can
    /// (a `Channel`, `sends(self)`), and `Network` and `FileSystem` are
    /// capabilities, not conflict keys (core §12 item 5), as in
    /// [`clause_set`]. A trait impl's method with no clause carries its
    /// trait method's.
    fn user_clause(&self, body: &Body) -> EffectSet {
        let mut out = EffectSet::default();
        let Some(clause) = self.program.clause_effects.get(&body.instance.name) else {
            return out;
        };
        for d in clause {
            let verb = match d.verb.as_str() {
                "reads" => Verb::Reads,
                "writes" => Verb::Writes,
                "sends" => Verb::Sends,
                "receives" => Verb::Receives,
                _ => continue,
            };
            if d.resource.is_empty() {
                continue;
            }
            let key = if matches!(d.resource.as_str(), "Network" | "FileSystem") {
                Key::Fresh
            } else {
                Key::Any
            };
            out.add(Effect::new(verb, &d.resource, key));
        }
        out
    }

    /// The resource `name` binds when it is `with_provider[R]` (§14.4).
    fn with_provider(&self, name: &str) -> Option<&'p String> {
        let r = name.strip_prefix("with_provider[")?.strip_suffix(']')?;
        self.program.resources.get_key_value(r).map(|(k, _)| k)
    }

    /// The bodies of the closures and function items `rv` makes as values.
    fn made_fn_values(&self, rv: &Rvalue) -> Vec<String> {
        let mut out = Vec::new();
        let ops: &[Operand] = match rv {
            Rvalue::Aggregate(kind, ops) => {
                if let AggregateKind::Closure { ty } = kind {
                    if let SK::Closure { def, .. } = self.tys.tcx().kind(*ty) {
                        out.extend(self.bodies_of(def));
                    }
                }
                ops
            }
            Rvalue::Cast(CastKind::ToDyn(idx), _, _) => {
                // A coerced value can run its type's methods.
                if let Some(vt) = self.program.vtables.get(*idx as usize) {
                    out.extend(
                        vt.slots
                            .iter()
                            .filter(|m| self.program.bodies.contains_key(*m))
                            .cloned(),
                    );
                }
                &[]
            }
            Rvalue::Use(o) | Rvalue::Cast(_, o, _) => std::slice::from_ref(o),
            _ => &[],
        };
        for o in ops {
            if let Operand::Const(Const {
                kind: ConstKind::FnDef(f),
                ..
            }) = o
            {
                if self.program.bodies.contains_key(&f.name) {
                    out.push(f.name.clone());
                }
            }
        }
        out
    }

    /// What the value `body` makes into local `dst` at `span` in `block`
    /// runs that writes `resource`: the closure, or else the function or
    /// `dyn` method.
    fn stateful_maker(
        &self,
        body: &Body,
        block: BasicBlock,
        span: crate::token::Span,
        dst: u32,
        resource: &str,
        needs: &BTreeMap<String, Needs>,
    ) -> Option<StatefulCaller> {
        let rv = body.blocks[block.index()]
            .statements
            .iter()
            .find_map(|st| match &st.kind {
                StatementKind::Assign(p, rv) if p.local.0 == dst && st.source_info.span == span => {
                    Some(rv)
                }
                _ => None,
            })?;
        let writes = |f: &String| {
            needs
                .get(f)
                .and_then(|n| n.get(resource))
                .is_some_and(|a| *a == Access::Writes)
        };
        let f = self.made_fn_values(rv).into_iter().find(writes)?;
        let closure = match rv {
            Rvalue::Aggregate(AggregateKind::Closure { ty }, _) => match self.tys.tcx().kind(*ty) {
                SK::Closure { def, .. } => self.bodies_of(def).contains(&f),
                _ => false,
            },
            _ => false,
        };
        Some(if closure {
            StatefulCaller::Closure(body.instance.name.clone())
        } else {
            StatefulCaller::Fn(f)
        })
    }

    /// The instances of the body `def` names.
    fn bodies_of(&self, def: DefId) -> Vec<String> {
        self.program
            .bodies
            .values()
            .filter(|b| b.instance.def == def)
            .map(|b| b.instance.name.clone())
            .collect()
    }

    /// The locals of `body` that hold the closure some `with_provider[R]`
    /// call is given (through single-assignment moves and copies), each
    /// with the `R` that call supplies to it.
    fn supplied(&self, body: &Body) -> BTreeMap<u32, String> {
        let defs = single_defs(body);
        let mut out = BTreeMap::new();
        for bb in &body.blocks {
            let TerminatorKind::Call {
                func:
                    Operand::Const(Const {
                        kind: ConstKind::FnDef(inst),
                        ..
                    }),
                args,
                ..
            } = &bb.terminator.kind
            else {
                continue;
            };
            let (Some(r), Some(f)) = (
                self.with_provider(&inst.name),
                args.get(1).and_then(Operand::place),
            ) else {
                continue;
            };
            let mut at = f;
            while at.projection.is_empty() && out.insert(at.local.0, r.clone()).is_none() {
                match defs.get(&at.local.0) {
                    Some(src) => at = src,
                    None => break,
                }
            }
        }
        out
    }

    /// What each block of `body` needs a provider for, given the needs of
    /// the bodies computed so far: its terminator's callee, a call on a
    /// resource and the provider methods it runs, the closures and
    /// function items its statements make as values (each captures the
    /// providers its body needs, core semantics §14.3), function items
    /// passed as arguments, and the `Drop` bodies its drops run. A
    /// `with_provider[R]` call supplies `R` to its closure, so neither the
    /// call nor the making of that closure needs `R`; a call through a
    /// function value needs nothing (§14.6).
    fn needs_sites(
        &self,
        body: &Body,
        needs: &BTreeMap<String, Needs>,
    ) -> Vec<(BasicBlock, crate::token::Span, Needs)> {
        self.needs_sites_made(body, needs)
            .into_iter()
            .map(|(block, span, n, _)| (block, span, n))
            .collect()
    }

    /// [`Self::needs_sites`], each with the local a statement's needs come
    /// from making (its destination), `None` for a terminator's.
    /// Where `main`'s call at `block` needs `r`, when `main` is `karac
    /// test`'s harness and the call runs a case: the first site in the test
    /// function's own body that needs it. A test body is a root that
    /// supplies nothing, as `main` is (core semantics §14.6), so a provider
    /// it lacks is reported at its use there, not at the harness's call
    /// (B-2026-11-17-102). The case (`__karac_case_k`) runs the test
    /// function (`__test_*`) inside the test's `with_provider`s, which have
    /// already discharged what they bind.
    fn test_site(
        &self,
        main: &Body,
        block: BasicBlock,
        r: &str,
        needs: &BTreeMap<String, Needs>,
    ) -> Option<(String, BasicBlock, crate::token::Span)> {
        let callee =
            |body: &Body, block: BasicBlock| match &body.blocks[block.index()].terminator.kind {
                TerminatorKind::Call {
                    func:
                        Operand::Const(Const {
                            kind: ConstKind::FnDef(i),
                            ..
                        }),
                    ..
                } => Some(i.name.clone()),
                _ => None,
            };
        // A REPL cell is a function of its own that the session's `main`
        // calls: the site is the cell's own call, which names the cell
        // (B-2026-11-24-30).
        if let Some(cell) = callee(main, block).filter(|n| n.starts_with("__karac_cell_")) {
            let body = self.program.bodies.get(&cell)?;
            let (block, span, _, _) = self
                .needs_sites_made(body, needs)
                .into_iter()
                .find(|(_, _, n, _)| n.contains_key(r))?;
            return Some((cell, block, span));
        }
        let case = callee(main, block).filter(|n| n.starts_with("__karac_case_"))?;
        let case = self.program.bodies.get(&case)?;
        let test = self
            .needs_sites_made(case, needs)
            .into_iter()
            .filter(|(_, _, n, _)| n.contains_key(r))
            .find_map(|(b, _, _, _)| callee(case, b).filter(|n| n.starts_with("__test_")))?;
        let body = self.program.bodies.get(&test)?;
        let (block, span, _, _) = self
            .needs_sites_made(body, needs)
            .into_iter()
            .find(|(_, _, n, _)| n.contains_key(r))?;
        Some((test, block, span))
    }

    fn needs_sites_made(
        &self,
        body: &Body,
        needs: &BTreeMap<String, Needs>,
    ) -> Vec<(BasicBlock, crate::token::Span, Needs, Option<u32>)> {
        let supplied = self.supplied(body);
        let of = |names: Vec<String>, n: &mut Needs, minus: Option<&String>| {
            for b in names {
                for (r, a) in needs.get(&b).into_iter().flatten() {
                    if Some(r) != minus {
                        need(n, r, *a);
                    }
                }
            }
        };
        let mut out = Vec::new();
        for (i, bb) in body.blocks.iter().enumerate() {
            let block = BasicBlock(i as u32);
            // A `providers` block supplies its resources to what runs in
            // it (core semantics §14.8).
            let provided = |n: &mut Needs| {
                for p in body.provided.iter().filter(|p| p.blocks.contains(&block)) {
                    n.remove(&p.resource);
                }
            };
            for st in &bb.statements {
                if let StatementKind::Assign(dst, rv) = &st.kind {
                    let minus = supplied
                        .get(&dst.local.0)
                        .filter(|_| dst.projection.is_empty());
                    let mut n = Needs::new();
                    of(self.made_fn_values(rv), &mut n, minus);
                    provided(&mut n);
                    if !n.is_empty() {
                        out.push((block, st.source_info.span, n, Some(dst.local.0)));
                    }
                }
            }
            let mut n = Needs::new();
            let mut fs_handler = None;
            match &bb.terminator.kind {
                TerminatorKind::Call {
                    func:
                        Operand::Const(Const {
                            kind: ConstKind::FnDef(inst),
                            ..
                        }),
                    args,
                    ..
                } => {
                    let binds = self.with_provider(&inst.name);
                    // A `FileSystem` provider's handle methods run while
                    // its call or block does, with the resources around it
                    // (core semantics §14.11).
                    let extent = binds.cloned().or_else(|| extent_enter(&inst.name));
                    let handlers = match &extent {
                        Some(r) => args
                            .first()
                            .and_then(Operand::place)
                            .and_then(|p| place_ty(body, self.tys, p).ok())
                            .map(|pt| self.file_handlers(r, pt.ty))
                            .unwrap_or_default(),
                        None => Vec::new(),
                    };
                    let mut h = Needs::new();
                    of(handlers, &mut h, None);
                    fs_handler = extent.and_then(|r| h.get(&r).map(|a| (r, *a)));
                    for (r, a) in h {
                        need(&mut n, &r, a);
                    }
                    // A call of the library's UDP, TLS, WebSocket or
                    // server functions, which no provider serves: the code
                    // that makes it is copied for an override of
                    // `Network`, so that the override refuses it (core
                    // semantics §14.12), check's stand-in bodies too.
                    let unserved = super::providers::net_unsupported(&inst.name)
                        && self.program.resources.contains_key("Network")
                        && self.program.bodies.get(&inst.name).is_none_or(|b| {
                            super::providers::is_library(b, self.program.user_source_len)
                        });
                    if unserved {
                        need(&mut n, "Network", Access::Reads);
                    }
                    if self.program.bodies.contains_key(&inst.name) {
                        of(vec![inst.name.clone()], &mut n, None);
                    } else if let Some((r, access, _)) = self.resource_call(&inst.name) {
                        need(&mut n, r, access);
                        // A bound provider's methods run with the bindings
                        // where it was bound, so their needs are that
                        // site's (core semantics §14.4, B-2026-11-25-50);
                        // the default's run here.
                        of(self.default_methods(&inst.name), &mut n, None);
                    } else if let Some(r) = binds {
                        if let Some(f) = args.get(1) {
                            of(self.fn_value_bodies(body, f), &mut n, Some(r));
                        }
                        // The provider's own methods, `R`'s outer binding
                        // among their needs (§14.4).
                        if let Some(Ok(pt)) = args
                            .first()
                            .and_then(Operand::place)
                            .map(|p| place_ty(body, self.tys, p))
                        {
                            of(self.provider_methods(r, pt.ty), &mut n, None);
                        }
                        // The provider drops when the call returns (§14.4).
                        if let Some(Ok(pt)) = args
                            .first()
                            .and_then(Operand::place)
                            .map(|p| place_ty(body, self.tys, p))
                        {
                            let mut drops = Vec::new();
                            self.drop_bodies(pt.ty, &mut Vec::new(), &mut drops);
                            of(drops, &mut n, None);
                        }
                    }
                    for (k, a) in args.iter().enumerate() {
                        if binds.is_some() && k == 1 {
                            continue;
                        }
                        if let Operand::Const(c) = a {
                            of(
                                self.made_fn_values(&Rvalue::Use(Operand::Const(c.clone()))),
                                &mut n,
                                None,
                            );
                        }
                    }
                }
                TerminatorKind::Drop { place, .. } => {
                    if let Ok(pt) = place_ty(body, self.tys, place) {
                        let mut drops = Vec::new();
                        self.drop_bodies(pt.ty, &mut Vec::new(), &mut drops);
                        of(drops, &mut n, None);
                    }
                }
                _ => {}
            }
            provided(&mut n);
            // The block's own `FileSystem` binding is not around its
            // provider's handle methods.
            if let Some((r, a)) = &fs_handler {
                need(&mut n, r, *a);
            }
            if !n.is_empty() {
                out.push((block, bb.terminator.source_info.span, n, None));
            }
        }
        // A `providers` block's provider runs its methods with the bindings
        // around the block, the blocks enclosing it (later in the list)
        // included (core semantics §14.4, §14.8; B-2026-11-25-50).
        for (i, p) in body.provided.iter().enumerate() {
            let Some(&first) = p.blocks.first() else {
                continue;
            };
            let t = body.local(p.local).ty;
            let mut n = Needs::new();
            of(self.provider_methods(&p.resource, t), &mut n, None);
            for q in body.provided[i + 1..]
                .iter()
                .filter(|q| q.blocks.contains(&first))
            {
                n.remove(&q.resource);
            }
            if !n.is_empty() {
                let span = body.blocks[first.index()].terminator.source_info.span;
                out.push((first, span, n, None));
            }
        }
        out
    }

    /// The effects of the handle methods of the `FileSystem` provider
    /// `p` is (or borrows), which run while its call or block does.
    fn handler_effects(
        &self,
        body: &Body,
        r: &str,
        p: Option<&Operand>,
        summaries: &BTreeMap<String, EffectSet>,
        eff: &mut EffectSet,
    ) {
        let Some(Ok(pt)) = p
            .and_then(Operand::place)
            .map(|p| place_ty(body, self.tys, p))
        else {
            return;
        };
        for m in self.file_handlers(r, pt.ty) {
            if let Some(s) = summaries.get(&m) {
                eff.union(substitute(s, &|_| Key::Any, &|_| opaque()));
            }
        }
    }

    /// The handle methods of the `FileSystem` or `Network` provider `r` of
    /// type `t` (or behind a reference of it) that its `enter` registers.
    fn file_handlers(&self, r: &str, t: Ty) -> Vec<String> {
        let t = self.tys.pointee(t).unwrap_or(t);
        let Some(ms) = self.program.resources.get(r).and_then(|d| d.impls.get(&t)) else {
            return Vec::new();
        };
        super::providers::handle_methods(r)
            .unwrap_or_default()
            .iter()
            .filter_map(|m| ms.get(*m).cloned())
            .collect()
    }

    /// The bodies of a closure or function item passed as `arg` (behind
    /// any references).
    fn fn_value_bodies(&self, body: &Body, arg: &Operand) -> Vec<String> {
        let ty = match arg {
            Operand::Copy(p) | Operand::Move(p) => match place_ty(body, self.tys, p) {
                Ok(pt) => pt.ty,
                Err(_) => return Vec::new(),
            },
            Operand::Const(c) => c.ty,
        };
        let tcx = self.tys.tcx();
        let mut t = ty;
        while let SK::Ref(i) | SK::MutRef(i) = tcx.kind(t) {
            t = i;
        }
        let def: DefId = match tcx.kind(t) {
            SK::Closure { def, .. } | SK::FnDef { def, .. } => def,
            SK::Fn { .. } => return self.erased_fn_bodies(body, arg),
            _ => return Vec::new(),
        };
        self.bodies_of(def)
    }

    /// The bodies an erased `Fn` value `arg` can name, when this body made
    /// it: a generic parameter instantiated at an erased `Fn` is passed
    /// `&f` where `f = closure as Fn (Erase)`, so its call runs that
    /// closure (core semantics §12: a generic call's effects are the
    /// instance's, B-2026-11-02-36). Traced through single-assignment
    /// copies and borrows to a local every assignment of which erases a
    /// closure or function item, and that is never lent `mut` or written
    /// by a call; empty (unresolved) otherwise.
    fn erased_fn_bodies(&self, body: &Body, arg: &Operand) -> Vec<String> {
        let Some(p) = arg.place() else {
            return Vec::new();
        };
        let defs = single_defs(body);
        let mut root = p.local.0;
        for _ in 0..32 {
            match defs.get(&root) {
                Some(src) if src.projection.iter().all(|e| *e == ProjElem::Deref) => {
                    root = src.local.0
                }
                Some(_) => return Vec::new(),
                None => break,
            }
        }
        if root as usize <= body.arg_count {
            return Vec::new();
        }
        let mut out = Vec::new();
        for bb in &body.blocks {
            for st in &bb.statements {
                let StatementKind::Assign(dst, rv) = &st.kind else {
                    continue;
                };
                if dst.local.0 == root {
                    let Rvalue::Cast(CastKind::Erase, op, _) = rv else {
                        return Vec::new();
                    };
                    if !dst.projection.is_empty() {
                        return Vec::new();
                    }
                    let ty = match op {
                        Operand::Copy(q) | Operand::Move(q) => {
                            place_ty(body, self.tys, q).ok().map(|t| t.ty)
                        }
                        Operand::Const(c) => Some(c.ty),
                    };
                    // A widened `Fn` is erased already: no further.
                    let found = match ty {
                        Some(t) if !matches!(self.tys.tcx().kind(t), SK::Fn { .. }) => {
                            self.fn_value_bodies(body, op)
                        }
                        _ => Vec::new(),
                    };
                    if found.is_empty() {
                        return Vec::new();
                    }
                    out.extend(found);
                } else if matches!(rv, Rvalue::Ref(BorrowKind::Mut, q) if q.local.0 == root) {
                    return Vec::new();
                }
            }
            if let TerminatorKind::Call { destination, .. } = &bb.terminator.kind {
                if destination.local.0 == root {
                    return Vec::new();
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// The `Drop` bodies dropping a value of type `ty` can run.
    fn drop_bodies(&self, ty: Ty, seen: &mut Vec<Ty>, out: &mut Vec<String>) {
        if seen.contains(&ty) {
            return;
        }
        seen.push(ty);
        let tcx = self.tys.tcx();
        let adt = match tcx.kind(ty) {
            SK::Adt { def, .. } | SK::Shared { def, .. } => Some(def),
            _ => None,
        };
        if let Some(def) = adt {
            if let Some(name) = self.program.drop_impls.get(&AdtId(def.0)) {
                out.push(name.clone());
            }
        }
        for part in self.parts(ty) {
            self.drop_bodies(part, seen, out);
        }
    }

    /// The types a value of type `ty` owns and drops with it.
    /// The program impl bodies the native `name` runs on the values its
    /// receiver holds: the traits the library bounds the method on
    /// ([`crate::effectchecker::elem_impls::method_traits`], the table the
    /// AST pass charges from, B-2026-11-23-15), reached through the
    /// receiver's type, or its key's for a keyed collection's key traits.
    fn elem_impl_calls(&self, body: &Body, name: &str, args: &[Operand]) -> Vec<String> {
        use crate::effectchecker::elem_impls::{method_traits, trait_methods, Family, Scope};
        let (base, method) = split_native(name);
        let family = match base {
            "Vec" | "VecDeque" | "Slice" | "Array" => Family::Seq,
            "Map" | "Set" => Family::Hashed,
            "SortedMap" | "SortedSet" | "PriorityQueue" => Family::Sorted,
            _ => Family::Other,
        };
        let traits = method_traits(family, method);
        let mut out = Vec::new();
        if traits.is_empty() {
            return out;
        }
        let Some(recv) = args.first().and_then(Operand::place) else {
            return out;
        };
        let Ok(pt) = place_ty(body, self.tys, recv) else {
            return out;
        };
        let tcx = self.tys.tcx();
        let mut whole = pt.ty;
        while let SK::Ref(t) | SK::MutRef(t) = tcx.kind(whole) {
            whole = t;
        }
        for (tr, scope) in traits {
            let ty = match (scope, tcx.kind(whole)) {
                (Scope::Key, SK::Intrinsic { args, .. }) => match tcx.list(args).first() {
                    Some(k) => *k,
                    None => continue,
                },
                _ => whole,
            };
            self.impl_bodies(
                ty,
                trait_methods(tr.trait_name()),
                &mut Vec::new(),
                &mut out,
            );
        }
        out.sort();
        out.dedup();
        out
    }

    /// The written impl bodies of `methods` that a value of `ty` reaches:
    /// its own type's, or for a type without one (a derived impl, a
    /// collection, a tuple) its parts'.
    fn impl_bodies(&self, ty: Ty, methods: &[&str], seen: &mut Vec<Ty>, out: &mut Vec<String>) {
        let tcx = self.tys.tcx();
        let mut ty = ty;
        while let SK::Ref(t) | SK::MutRef(t) = tcx.kind(ty) {
            ty = t;
        }
        if seen.contains(&ty) {
            return;
        }
        seen.push(ty);
        if matches!(tcx.kind(ty), SK::Adt { .. } | SK::Shared { .. }) {
            let adt = self.tys.adt_name(ty);
            // A method with type parameters of its own (`fn hash[H:
            // Hasher]`) has one instance per argument: `K.hash[H]`.
            let mut written = Vec::new();
            for m in methods {
                let name = format!("{adt}.{m}");
                if self.program.bodies.contains_key(&name) {
                    written.push(name.clone());
                }
                let open = format!("{name}[");
                written.extend(
                    self.program
                        .bodies
                        .range(open.clone()..)
                        .take_while(|(k, _)| k.starts_with(&open))
                        .map(|(k, _)| k.clone()),
                );
            }
            if !written.is_empty() {
                out.extend(written);
                return;
            }
        }
        for part in self.parts(ty) {
            self.impl_bodies(part, methods, seen, out);
        }
    }

    fn parts(&self, ty: Ty) -> Vec<Ty> {
        let tcx = self.tys.tcx();
        match tcx.kind(ty) {
            SK::Tuple(l) | SK::Closure { captures: l, .. } | SK::Intrinsic { args: l, .. } => {
                tcx.list(l)
            }
            SK::Array { elem, .. } | SK::Slice { elem, .. } => vec![elem],
            // A `dyn` value owns a value of whichever type was coerced into
            // it, and its drop runs that type's drop glue (core §12 default
            // 3; B-2026-11-01-39). Every type the program coerces to a `dyn`
            // of this trait has a table here, so their union covers it.
            SK::Dyn { trait_, .. } => {
                let mut out: Vec<Ty> = Vec::new();
                for vt in &self.program.vtables {
                    if matches!(tcx.kind(vt.dyn_ty), SK::Dyn { trait_: t, .. } if t == trait_)
                        && !out.contains(&vt.concrete)
                    {
                        out.push(vt.concrete);
                    }
                }
                out
            }
            SK::Adt { .. } | SK::Shared { .. } => {
                let Some((adt, args)) = tcx.adt_of(ty) else {
                    return Vec::new();
                };
                adt.variants
                    .iter()
                    .flat_map(|v| v.fields.iter().map(|(_, t)| tcx.subst(*t, &args, &[])))
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// The effects of each terminator of `body`, given the summaries of the
    /// bodies computed so far (a callee not summarised yet, in the same
    /// component, contributes nothing this round).
    fn body_sites(&self, body: &Body, summaries: &BTreeMap<String, EffectSet>) -> Vec<Site> {
        let defs = single_defs(body);
        // A block no run reaches has no effects (B-2026-11-05-5): the
        // residual drop of an enum whose variant an earlier switch decided.
        let dead = feasible::infeasible_blocks(body);
        let mut sites = Vec::new();
        for (i, bb) in body.blocks.iter().enumerate() {
            let block = BasicBlock(i as u32);
            if dead.contains(&block) {
                continue;
            }
            let mut eff = EffectSet::default();
            match &bb.terminator.kind {
                TerminatorKind::Call { func, args, .. } => {
                    self.call_effects(body, &defs, func, args, summaries, &mut eff);
                }
                TerminatorKind::Drop { place, .. } => {
                    let key = place_key(body, &defs, place);
                    match place_ty(body, self.tys, place) {
                        Ok(pt) => {
                            let mut seen = Vec::new();
                            self.drop_glue(pt.ty, key, summaries, &mut seen, &mut eff);
                        }
                        Err(e) => eff.union(EffectSet::unknown(format!("untyped drop: {e}"))),
                    }
                }
                TerminatorKind::Abort { .. } => eff.add(Effect::new(Verb::Panics, "", Key::Any)),
                _ => {}
            }
            if !eff.is_empty() {
                sites.push(Site {
                    block,
                    effects: eff,
                });
            }
        }
        sites
    }

    fn call_effects(
        &self,
        body: &Body,
        defs: &BTreeMap<u32, Place>,
        func: &Operand,
        args: &[Operand],
        summaries: &BTreeMap<String, EffectSet>,
        eff: &mut EffectSet,
    ) {
        if let Operand::Const(Const {
            kind: ConstKind::DynSlot { dyn_ty, slot },
            ..
        }) = func
        {
            self.slot_call_effects(body, defs, *dyn_ty, *slot, args.first(), summaries, eff);
            return;
        }
        let Operand::Const(Const {
            kind: ConstKind::FnDef(inst),
            ..
        }) = func
        else {
            // `Pool.acquire` calls the factory through the reference
            // `Pool.__factory(self)` hands out: a call through the function
            // values the pool holds, which its maker resolves
            // (design.md § Effect variables, `Pool[T, E, with F]`).
            if let Some(k) = pool_factory_key(body, defs, func) {
                eff.stored.insert(k);
                return;
            }
            // A call through a parameter's function value has the effects
            // of whatever each caller passes (core §12); a call through any
            // other value (a field, a local holding an escaping function)
            // has every effect.
            match func.place().map(|p| place_key(body, defs, p)) {
                Some(Key::Param(p, path)) if path.is_empty() => {
                    eff.calls.insert(p);
                }
                // A body whose clause names an effect variable calls the
                // function values that can flow into the value it calls
                // (design.md § Effect variables): a handler read out of
                // `self` is one `self`'s caller put there. So does a
                // library adaptor's call of the closure in its field
                // ([`Analysis::library_adaptor_call`]).
                Some(k @ (Key::Param(..) | Key::Local(..)))
                    if (body.clause_names_var || self.library_adaptor_call(body, &k))
                        && func
                            .place()
                            .and_then(|p| declared_fn_value_effects(body, p))
                            .is_none() =>
                {
                    eff.stored.insert(k);
                }
                // A closure calling a function value it captured: the
                // value its maker captured, which a task's effects map
                // to the maker's key ([`Analysis::task_effects`]), so a
                // `par` branch calling a parameter's function value is
                // charged what each caller passes (core §12,
                // B-2026-11-19-94).
                Some(k @ Key::Param(1, _))
                    if matches!(&k, Key::Param(_, path) if path.len() == 1)
                        && self.is_closure_body(body)
                        && func
                            .place()
                            .and_then(|p| declared_fn_value_effects(body, p))
                            .is_none() =>
                {
                    eff.stored.insert(k);
                }
                _ => match func
                    .place()
                    .and_then(|p| declared_fn_value_effects(body, p))
                {
                    Some(declared) => eff.union(declared),
                    None => eff.union(EffectSet::unknown(format!(
                        "{}: a call through a value",
                        body.instance.name
                    ))),
                },
            }
            return;
        };
        let arg_key = |i: usize| -> Key {
            match args.get(i).and_then(Operand::place) {
                Some(p) => place_key(body, defs, p),
                None => Key::Any,
            }
        };
        let stored_key = |i: usize| -> Key {
            match args.get(i).and_then(Operand::place) {
                Some(p) => place_key_in(body, defs, p, true),
                None => Key::Any,
            }
        };
        let arg_fn = |i: usize| self.fn_value_effects(body, defs, args.get(i), summaries);
        // Observability adds no effect and conflicts with nothing
        // (design.md § Observability): `std.log`'s functions.
        if self.program.is_transparent(&inst.name) {
            if inst.name.split('[').next() == Some("init") {
                eff.log_setup = true;
            } else {
                eff.logs = true;
            }
            return;
        }
        if self.program.bodies.contains_key(&inst.name) {
            if let Some(callee) = summaries.get(&inst.name) {
                // A `dyn` parameter's method called on a value coerced for
                // this call (`show(c)`): the coerced type's method.
                let here: Vec<(&Slot, u32, Key)> = callee
                    .slots
                    .iter()
                    .filter_map(|s| match &s.key {
                        Key::Param(p, path) if path.is_empty() => {
                            let a = args.get(*p as usize - 1)?.place()?;
                            let (idx, k) = self.coerced_here(body, defs, a)?;
                            Some((s, idx, k))
                        }
                        _ => None,
                    })
                    .collect();
                if here.is_empty() {
                    eff.union(substitute_stored(callee, &arg_key, &stored_key, &arg_fn));
                } else {
                    let mut rest = callee.clone();
                    for (s, idx, k) in here {
                        rest.slots.remove(s);
                        eff.union(self.slot_effects(idx, Some(s.dyn_ty), s.slot, k, summaries));
                    }
                    eff.union(substitute_stored(&rest, &arg_key, &stored_key, &arg_fn));
                }
            }
            return;
        }
        // A call on a resource reads or writes it as its method's receiver
        // says (core semantics §14.2), and has the effects of the method of
        // every provider bound to it.
        // A socket native routed through `Network` (§14.12) borrows the
        // provider as the others do, so in a program that binds `Network`
        // its reads and writes charge `Network` rather than the socket, and
        // keeps the native's own effects besides (blocking, suspending).
        let mut routed = None;
        if let Some((r, access, impls)) = self.resource_call(&inst.name) {
            eff.add(Effect::new(access.verb(), r, Key::Any));
            for m in impls {
                if let Some(s) = summaries.get(&m) {
                    eff.union(substitute(s, &|_| Key::Any, &|_| opaque()));
                }
            }
            let m = inst.name.split_once('.').map_or("", |(_, m)| m);
            routed = super::providers::file_native(r, m).filter(|_| r == "Network");
            if routed.is_none() {
                return;
            }
        }
        let name = routed.as_deref().unwrap_or(&inst.name);
        // `with_provider[R](p, f)` has `f`'s effects but `R`'s, which the
        // call supplies (§14.4), and drops `p` when it returns.
        if let Some(r) = self.with_provider(&inst.name) {
            let mut inner = self.fn_value_effects(body, defs, args.get(1), summaries);
            inner.effects.retain(|e| e.class != *r);
            eff.union(inner);
            if super::providers::handle_methods(r).is_some() {
                self.handler_effects(body, r, args.first(), summaries, eff);
            }
            if let Some(p) = args.first().and_then(Operand::place) {
                if let Ok(pt) = place_ty(body, self.tys, p) {
                    self.drop_glue(pt.ty, Key::Any, summaries, &mut Vec::new(), eff);
                }
            }
            return;
        }
        // A `par` branch runs as a task (B-2026-10-21-68): the spawn has the
        // effects of the closure it starts.
        // The task's own waits suspend the task, not the spawner; the spawn
        // suspends the spawner while it waits for a slot (review-thread
        // ruling 2026-12-02, B-2026-12-03-2).
        if inst.name == "TaskGroup.spawn" {
            eff.add(Effect::new(Verb::Allocates, "Heap", Key::Any));
            let mut task = self.task_effects(body, defs, args.get(1), summaries);
            task.effects.retain(|e| e.verb != Verb::Suspends);
            eff.union(task);
            eff.add(Effect::new(Verb::Suspends, "", Key::Any));
            return;
        }
        if let Some(r) = extent_enter(&inst.name) {
            self.handler_effects(body, &r, args.first(), summaries, eff);
        }
        let native = inst.def == DefId(u32::MAX);
        // Whether or not the table below knows the native: the list of the
        // natives the executor parks on is the coroutine transform's.
        if native && super::coroutine::suspends_native(name) {
            eff.add(Effect::new(Verb::Suspends, "", Key::Any));
        }
        let (base, method) = split_native(name);
        // A buffered reader or writer over a connection has the
        // connection's effects, not a file's (B-2026-11-10-14).
        let over_socket = name
            .rsplit_once('.')
            .is_some_and(|(ty, _)| super::coroutine::buffered_socket(ty));
        let over_pipe = name
            .rsplit_once('.')
            .is_some_and(|(ty, _)| super::coroutine::buffered_pipe(ty));
        let table = if over_socket {
            buffered_socket_effects(base, method)
        } else if over_pipe {
            buffered_pipe_effects(base, method)
        } else {
            native_effects(base, method)
        };
        match table.filter(|_| native) {
            Some(table) => {
                for (verb, class, key_arg) in table {
                    // `Network` and `FileSystem` with no value to root them
                    // are capabilities, not conflict keys (core §12 item 5).
                    let unrooted = if matches!(class, "Network" | "FileSystem") {
                        Key::Fresh
                    } else {
                        Key::Any
                    };
                    let key = key_arg.map_or(unrooted, arg_key);
                    eff.add(Effect::new(verb, class, key));
                }
                // A closure or function handed to a native runs inside it,
                // and so does each program impl the native runs on the
                // values it holds (`xs.sort()` the elements' `cmp`, a
                // `Map`'s key operations their `hash` and `eq`; design.md
                // § Trait methods and generic calls).
                let held = self.elem_impl_calls(body, name, args);
                for b in args
                    .iter()
                    .flat_map(|a| self.fn_value_bodies(body, a))
                    .chain(held)
                {
                    if let Some(s) = summaries.get(&b) {
                        eff.union(substitute(s, &|_| Key::Any, &|_| opaque()));
                    }
                }
            }
            // An `extern` function has the effects it declares, none if it
            // is `pure`, and every effect if it declares none (core §12
            // item 2, B-2026-11-04-42).
            None if native => match self
                .program
                .externs
                .get(&inst.name)
                .and_then(|x| x.effects.as_deref())
                .and_then(clause_set)
            {
                Some(declared) => eff.union(declared),
                None => eff.union(EffectSet::unknown(format!("native {}", inst.name))),
            },
            None => eff.union(EffectSet::unknown(format!("no body for {}", inst.name))),
        }
    }

    /// The effects of the function values `body` makes (each one it
    /// erases to a function type) and of the ones its callees make, which a
    /// call can hand back or store through an argument: an
    /// over-approximation of what a call can put into a value that did not
    /// come in through its arguments (design.md § Effect variables).
    fn made_effects(
        &self,
        body: &Body,
        summaries: &BTreeMap<String, EffectSet>,
        made: &BTreeMap<String, EffectSet>,
    ) -> EffectSet {
        let defs = single_defs(body);
        let mut out = EffectSet::default();
        for bb in &body.blocks {
            for st in &bb.statements {
                if let StatementKind::Assign(_, Rvalue::Cast(kind, op, _)) = &st.kind {
                    if let CastKind::ToDyn(idx) = kind {
                        // Any of a coerced value's methods may be called on
                        // what a call hands back.
                        let n = self
                            .program
                            .vtables
                            .get(*idx as usize)
                            .map_or(0, |vt| vt.slots.len());
                        for slot in 0..n as u32 {
                            out.union(self.slot_effects(*idx, None, slot, Key::Any, summaries));
                        }
                    } else if is_fn_value(body, self.tys, op) {
                        out.union(self.fn_value_effects(body, &defs, Some(op), summaries));
                    }
                }
            }
            if let TerminatorKind::Call {
                func,
                args,
                destination,
                ..
            } = &bb.terminator.kind
            {
                out.union(self.call_made(body, &defs, func, args, destination, summaries, made));
            }
        }
        out
    }

    /// The function values a call can hand back, or store through an
    /// argument it can write through, that it did not take in: those its
    /// callee makes. A
    /// native makes none, though a closure it is handed may; a function
    /// value may hand back one of its own when its result can hold one.
    #[allow(clippy::too_many_arguments)]
    fn call_made(
        &self,
        body: &Body,
        defs: &BTreeMap<u32, Place>,
        func: &Operand,
        args: &[Operand],
        destination: &Place,
        summaries: &BTreeMap<String, EffectSet>,
        made: &BTreeMap<String, EffectSet>,
    ) -> EffectSet {
        // A `dyn` method makes what the method of any table can.
        if let Operand::Const(Const {
            kind: ConstKind::DynSlot { dyn_ty, slot },
            ..
        }) = func
        {
            let mut out = EffectSet::default();
            for vt in self
                .program
                .vtables
                .iter()
                .filter(|vt| vt.dyn_ty == *dyn_ty)
            {
                match vt.slots.get(*slot as usize) {
                    Some(m) if self.program.bodies.contains_key(m) => {
                        if let Some(m) = made.get(m) {
                            out.union(substitute(m, &|_| Key::Any, &|_| opaque()));
                        }
                    }
                    _ => out.union(opaque()),
                }
            }
            return out;
        }
        let Operand::Const(Const {
            kind: ConstKind::FnDef(inst),
            ..
        }) = func
        else {
            let holds = |p: &Place| {
                place_ty(body, self.tys, p).map_or(true, |t| self.holds_fn(t.ty, &mut Vec::new()))
            };
            let writes_one = args.iter().any(|a| {
                a.place().is_some_and(|p| {
                    matches!(place_ty(body, self.tys, p), Ok(t)
                        if refers(self.tys.tcx(), t.ty, 0))
                        && holds(p)
                })
            });
            return if holds(destination) || writes_one {
                EffectSet::unknown(format!(
                    "{}: a function value a call through a value hands back",
                    body.instance.name
                ))
            } else {
                EffectSet::default()
            };
        };
        // `Pool.new` keeps its factory, and `with_health_check` its check
        // beside what the pool it takes already holds; both are builtins
        // whose bodies show neither (design.md § Effect variables).
        match pool_builtin(func) {
            Some("new") => {
                let f = args.first().map(|a| uncast(body, a));
                return self.fn_value_effects(body, defs, f.as_ref(), summaries);
            }
            Some("with_health_check") => {
                let f = args.get(1).map(|a| uncast(body, a));
                let mut out = self.fn_value_effects(body, defs, f.as_ref(), summaries);
                // What the pool it takes holds: the call that made it here,
                // or a parameter's, which the caller resolves.
                let Some(p) = args.first().and_then(Operand::place) else {
                    return opaque();
                };
                let mut root = p.local;
                for _ in 0..8 {
                    match defs.get(&root.0) {
                        Some(q) => root = q.local,
                        None => break,
                    }
                }
                let maker = body.blocks.iter().find_map(|bb| match &bb.terminator.kind {
                    TerminatorKind::Call {
                        func: f2,
                        args: a2,
                        destination: d2,
                        ..
                    } if d2.local == root => Some((f2, a2, d2)),
                    _ => None,
                });
                match (maker, place_key(body, defs, p)) {
                    (Some((f2, a2, d2)), _) => {
                        out.union(self.call_made(body, defs, f2, a2, d2, summaries, made))
                    }
                    (None, k @ Key::Param(..)) => {
                        out.stored.insert(k);
                    }
                    (None, _) => out.union(opaque()),
                }
                return out;
            }
            _ => {}
        }
        if self.program.bodies.contains_key(&inst.name) {
            let arg_key = |i: usize| -> Key {
                match args.get(i).and_then(Operand::place) {
                    Some(p) => place_key(body, defs, p),
                    None => Key::Any,
                }
            };
            let arg_fn = |i: usize| self.fn_value_effects(body, defs, args.get(i), summaries);
            return made
                .get(&inst.name)
                .map(|m| substitute(m, &arg_key, &arg_fn))
                .unwrap_or_default();
        }
        let mut out = EffectSet::default();
        for a in args {
            for b in self.fn_value_bodies(body, a) {
                if let Some(m) = made.get(&b) {
                    out.union(substitute(m, &|_| Key::Any, &|_| opaque()));
                }
            }
        }
        out
    }

    /// `found`, the conflicts of `body`'s `par` regions, with each that
    /// only a call of a `dyn` parameter's method makes ([`open_slot`])
    /// checked again with the value each caller passes, as a generic
    /// parameter's call is checked in each instance (design.md § `dyn
    /// Trait`: a parameter that does not escape has the effects of the
    /// value passed). Such a conflict stands when some caller's value
    /// conflicts, when the body is reached otherwise than by a direct call
    /// (as a function value, a closure, a `dyn` method), and when the value
    /// is passed on through more than [`MAX_CALLER_DEPTH`] parameters.
    #[allow(clippy::too_many_arguments)]
    fn through_callers(
        &self,
        name: &str,
        body: &Body,
        found: Vec<ParConflict>,
        report: &EffectReport,
        origins: &[Origins],
        index: &BTreeMap<&str, usize>,
        made: &BTreeMap<String, EffectSet>,
    ) -> Vec<ParConflict> {
        let sites = &report.sites[name];
        let fns = fn_params(body, self.tys);
        if found.is_empty() || !has_open(sites, &fns) {
            return found;
        }
        let here = &origins[index[name]];
        let public = self.program.public.contains(name);
        let plain = par_conflicts(body, self.tys, &without_open(sites, &fns, public), here);
        let same =
            |a: &ParConflict, b: &ParConflict| a.region == b.region && a.branches == b.branches;
        let mut out = Vec::new();
        for c in found {
            if plain.iter().any(|p| same(p, &c)) {
                out.push(c);
                continue;
            }
            let at = Caller {
                name,
                body,
                origins: here,
                report,
                all: origins,
                index,
                made,
            };
            if let Some(found) = self.caller_conflict(&at, sites.to_vec(), name, &c, 0) {
                out.push(found);
            }
        }
        out
    }

    /// The conflict `c` of `at`'s region, checked with the values each
    /// direct caller of `frame` passes for the [`open_slot`] calls in
    /// `sites`, which are `frame`'s parameters': the first caller's that
    /// conflicts, or none.
    fn caller_conflict(
        &self,
        at: &Caller,
        sites: Vec<Site>,
        frame: &str,
        c: &ParConflict,
        depth: usize,
    ) -> Option<ParConflict> {
        let region = |sites: &[Site]| {
            par_conflicts(at.body, self.tys, sites, at.origins)
                .into_iter()
                .find(|p| p.region == c.region && p.branches == c.branches)
        };
        let calls = match self.direct_calls(frame) {
            Some(calls) if depth < MAX_CALLER_DEPTH => calls,
            _ => return region(&sites).or_else(|| Some(c.clone())),
        };
        let frame_fns = fn_params(&self.program.bodies[frame], self.tys);
        for (caller, block) in calls {
            let cbody = &self.program.bodies[caller];
            let TerminatorKind::Call { args, .. } = &cbody.blocks[block.index()].terminator.kind
            else {
                continue;
            };
            let corigins = &at.all[at.index[caller.as_str()]];
            let defs = single_defs(cbody);
            let caller_fns = fn_params(cbody, self.tys);
            let mut solved: BTreeMap<Open, EffectSet> = BTreeMap::new();
            let passed: Vec<Site> = sites
                .iter()
                .map(|s| {
                    let mut e = s.effects.clone();
                    for x in open_parts(&e, &frame_fns) {
                        match &x {
                            Open::Slot(y) => e.slots.remove(y),
                            Open::Calls(p) => e.calls.remove(p),
                            Open::Stored(k) => e.stored.remove(k),
                        };
                        let add = solved
                            .entry(x.clone())
                            .or_insert_with(|| {
                                self.passed_open(cbody, &defs, corigins, block, args, &x, at)
                            })
                            .clone();
                        e.union(add);
                    }
                    Site {
                        block: s.block,
                        effects: e,
                    }
                })
                .collect();
            let line = cbody.blocks[block.index()].terminator.source_info.span.line;
            let via = |mut found: ParConflict| {
                if found.via.is_none() {
                    found.via = Some((at.name.to_string(), caller.clone(), line));
                }
                found
            };
            let public = self.program.public.contains(caller.as_str());
            if let Some(found) = region(&without_open(&passed, &caller_fns, public)) {
                return Some(via(found));
            }
            if has_open(&passed, &caller_fns) {
                if let Some(found) = self.caller_conflict(at, passed, caller, c, depth + 1) {
                    return Some(via(found));
                }
            }
        }
        None
    }

    /// The effects, in the body a `par` region is in, of the [`Open`] call
    /// `x` on what the call in `caller`'s `block` passes: for a `dyn`
    /// method, the coerced type's method when the value is coerced for the
    /// call; otherwise the methods or function values of what can flow
    /// into it there, with keys on the caller's values read as any value,
    /// and a parameter of the caller's left open for its own callers.
    #[allow(clippy::too_many_arguments)]
    fn passed_open(
        &self,
        caller: &Body,
        defs: &BTreeMap<u32, Place>,
        origins: &Origins,
        block: BasicBlock,
        args: &[Operand],
        x: &Open,
        at: &Caller,
    ) -> EffectSet {
        let summaries = &at.report.summaries;
        let (Open::Slot(Slot {
            key: Key::Param(p, _),
            ..
        })
        | Open::Calls(p)
        | Open::Stored(Key::Param(p, _))) = x
        else {
            return opaque();
        };
        let p = *p;
        // A function value: the bodies it can name, or the caller's own
        // parameter, left open for its callers.
        let arg = args.get(p as usize - 1);
        let fn_value = arg.is_some_and(|a| is_fn_value(caller, self.tys, a));
        let arg_key = |i: usize| -> Key {
            match args.get(i).and_then(Operand::place) {
                Some(p) => place_key(caller, defs, p),
                None => Key::Any,
            }
        };
        let arg_fn = |i: usize| self.fn_value_effects(caller, defs, args.get(i), summaries);
        let coerced = match x {
            Open::Slot(y) => args
                .get(p as usize - 1)
                .and_then(Operand::place)
                .and_then(|a| self.coerced_here(caller, defs, a))
                .map(|c| (c, y)),
            Open::Calls(_) | Open::Stored(_) => None,
        };
        let mut e = match coerced {
            Some(((idx, k), y)) => self.slot_effects(idx, Some(y.dyn_ty), y.slot, k, summaries),
            None if matches!(x, Open::Stored(_)) => {
                let Open::Stored(k) = x else { unreachable!() };
                let one = EffectSet {
                    stored: BTreeSet::from([k.clone()]),
                    ..EffectSet::default()
                };
                let mut s = [Site {
                    block,
                    effects: substitute(&one, &arg_key, &arg_fn),
                }];
                self.resolve_stored(caller, origins, &mut s, summaries, at.made);
                let [s] = s;
                s.effects
            }
            None if fn_value || matches!(x, Open::Calls(_)) => {
                self.fn_value_effects(caller, defs, arg, summaries)
            }
            None => {
                let one = match x {
                    Open::Slot(y) => EffectSet {
                        slots: BTreeSet::from([y.clone()]),
                        ..EffectSet::default()
                    },
                    Open::Calls(_) | Open::Stored(_) => opaque(),
                };
                let mut s = [Site {
                    block,
                    effects: substitute(&one, &arg_key, &arg_fn),
                }];
                self.resolve_stored(caller, origins, &mut s, summaries, at.made);
                let [s] = s;
                s.effects
            }
        };
        e.effects = e
            .effects
            .into_iter()
            .map(|mut f| {
                if matches!(f.key, Key::Param(..) | Key::Local(..)) {
                    f.key = Key::Any;
                }
                f
            })
            .collect();
        e
    }

    /// A library body calling the function value a field of one of its
    /// parameters holds, or of a local it moved one into (`IterFilter.count`
    /// takes `let mut it = self`): an iterator adaptor's closure
    /// (`IterMap.f`, `IterFilter.pred`), which the code that made the
    /// adaptor passed in.
    /// It is traced as a stored call is under a clause naming an effect
    /// variable, so `v.iter().map(f).sum()` has `f`'s effects rather than
    /// every effect (B-2026-11-23-19).
    fn library_adaptor_call(&self, body: &Body, k: &Key) -> bool {
        matches!(k, Key::Param(_, path) | Key::Local(_, path) if path.len() == 1)
            && super::providers::is_library(body, self.program.user_source_len)
    }

    /// The bodies that call `name` directly, each with the block of the
    /// call, when that is the only way it is reached: none when it is
    /// never called, or is reached as a value (a function item passed or
    /// stored, a closure, a `dyn` method), whose callers this cannot list.
    fn direct_calls(&self, name: &str) -> Option<Vec<(&'p String, BasicBlock)>> {
        if self
            .program
            .vtables
            .iter()
            .any(|vt| vt.slots.iter().any(|m| m == name))
        {
            return None;
        }
        let is = |o: &Operand| matches!(o, Operand::Const(Const { kind: ConstKind::FnDef(f), .. }) if f.name == name);
        let mut out = Vec::new();
        for (cname, b) in &self.program.bodies {
            for (i, bb) in b.blocks.iter().enumerate() {
                for st in &bb.statements {
                    if let StatementKind::Assign(_, rv) = &st.kind {
                        if self.made_fn_values(rv).iter().any(|m| m == name) {
                            return None;
                        }
                    }
                }
                if let TerminatorKind::Call { func, args, .. } = &bb.terminator.kind {
                    if args.iter().any(is) {
                        return None;
                    }
                    if is(func) {
                        out.push((cname, BasicBlock(i as u32)));
                    }
                }
            }
        }
        (!out.is_empty()).then_some(out)
    }

    /// The effects of calling the method at `slot` of `dyn_ty` on `recv`
    /// (design.md § `dyn Trait`): the coerced type's method when the
    /// receiver is coerced right here, the clause its type writes when it is
    /// a field's or untraced, a [`Slot`] for the receiver's value when it is
    /// a parameter's or a local's (resolved by [`Analysis::resolve_stored`]),
    /// and every effect otherwise.
    #[allow(clippy::too_many_arguments)]
    fn slot_call_effects(
        &self,
        body: &Body,
        defs: &BTreeMap<u32, Place>,
        dyn_ty: Ty,
        slot: u32,
        recv: Option<&Operand>,
        summaries: &BTreeMap<String, EffectSet>,
        eff: &mut EffectSet,
    ) {
        let untraced = || {
            EffectSet::unknown(format!(
                "{}: a call through a `dyn` value it cannot trace",
                body.instance.name
            ))
        };
        let Some(p) = recv.and_then(Operand::place) else {
            eff.union(untraced());
            return;
        };
        if let Some((idx, k)) = self.coerced_here(body, defs, p) {
            eff.union(self.slot_effects(idx, Some(dyn_ty), slot, k, summaries));
            return;
        }
        // A receiver whose type writes a `with` clause (recorded by the
        // builder like a function-typed field's): where nothing traces the
        // values that reach it, a field's here or in a caller, the call has
        // the clause's effects.
        let declared = declared_fn_value_effects(body, p);
        match place_key(body, defs, p) {
            Key::Param(_, ref path) | Key::Local(_, ref path)
                if !path.is_empty() && declared.is_some() =>
            {
                eff.union(declared.unwrap_or_default());
            }
            key @ (Key::Param(..) | Key::Local(..)) => {
                eff.slots.insert(Slot {
                    key,
                    dyn_ty,
                    slot,
                    name: self.slot_name(dyn_ty, slot),
                    traced: body.clause_names_var,
                    bound: declared.map(|d| d.effects.into_iter().collect()),
                });
            }
            _ => eff.union(declared.unwrap_or_else(untraced)),
        }
    }

    /// Whether `body` is a closure's, whose first parameter is its
    /// captures.
    fn is_closure_body(&self, body: &Body) -> bool {
        if body.arg_count == 0 {
            return false;
        }
        let tcx = self.tys.tcx();
        let mut t = body.locals[1].ty;
        while let SK::Ref(i) | SK::MutRef(i) = tcx.kind(t) {
            t = i;
        }
        matches!(tcx.kind(t), SK::Closure { .. })
    }

    /// The `dyn` method's name, from any table of `dyn_ty`.
    fn slot_name(&self, dyn_ty: Ty, slot: u32) -> String {
        self.program
            .vtables
            .iter()
            .filter(|vt| vt.dyn_ty == dyn_ty)
            .find_map(|vt| vt.slots.get(slot as usize))
            .and_then(|m| m.rsplit_once('.'))
            .map_or_else(|| format!("slot {slot}"), |(_, m)| m.to_string())
    }

    /// The table and the key of the value a temporary `p` coerces to a
    /// `dyn` type, when its one assignment is that coercion (`show(c)`
    /// coerces `c` into the argument).
    fn coerced_here(
        &self,
        body: &Body,
        defs: &BTreeMap<u32, Place>,
        p: &Place,
    ) -> Option<(u32, Key)> {
        let mut cur = p.clone();
        while cur.projection.is_empty() {
            match defs.get(&cur.local.0) {
                Some(src) => cur = src.clone(),
                None => break,
            }
        }
        if !cur.projection.is_empty()
            || !matches!(body.locals[cur.local.index()].kind, LocalKind::Temp)
        {
            return None;
        }
        let mut found = None;
        for bb in &body.blocks {
            for st in &bb.statements {
                if let StatementKind::Assign(d, rv) = &st.kind {
                    if d.local == cur.local {
                        match (rv, found) {
                            (Rvalue::Cast(CastKind::ToDyn(idx), op, _), None)
                                if d.projection.is_empty() =>
                            {
                                found = Some((*idx, op));
                            }
                            _ => return None,
                        }
                    }
                }
            }
            if let TerminatorKind::Call { destination, .. } = &bb.terminator.kind {
                if destination.local == cur.local {
                    return None;
                }
            }
        }
        let (idx, op) = found?;
        let key = match op.place() {
            Some(q) => place_key(body, defs, q),
            None => Key::Fresh,
        };
        Some((idx, key))
    }

    /// The effects of the method at `slot` of the table `idx` called on the
    /// value `recv`: none when `dyn_ty` names another `dyn` type, whose
    /// calls this table never answers.
    fn slot_effects(
        &self,
        idx: u32,
        dyn_ty: Option<Ty>,
        slot: u32,
        recv: Key,
        summaries: &BTreeMap<String, EffectSet>,
    ) -> EffectSet {
        let Some(vt) = self.program.vtables.get(idx as usize) else {
            return opaque();
        };
        if dyn_ty.is_some_and(|t| t != vt.dyn_ty) {
            return EffectSet::default();
        }
        let Some(m) = vt.slots.get(slot as usize) else {
            return opaque();
        };
        if !self.program.bodies.contains_key(m) {
            return EffectSet::unknown(format!("no body for {m}"));
        }
        // The method's receiver is the value; its other arguments are the
        // caller's, which a `Slot` does not keep.
        summaries
            .get(m)
            .map(|s| {
                substitute(
                    s,
                    &|i| if i == 0 { recv.clone() } else { Key::Any },
                    &|_| opaque(),
                )
            })
            .unwrap_or_default()
    }

    /// The effects of the `dyn` method `s` names called on the local `l`:
    /// the method of each table coerced into a value that can flow into it
    /// ([`Origins`]), here or by a call it is lent to, and for a `dyn`
    /// parameter's, the caller's to resolve. A value a call hands back (a
    /// return, a collection's element) or one moved out of a parameter's
    /// field has the effects its type declares (design.md § `dyn Trait`),
    /// except under a clause naming an effect variable ([`Slot::traced`]):
    /// there it has those of the values that can flow into it, as
    /// [`Analysis::stored_in`] finds a stored function value's, so a
    /// `Vec[Option[dyn Handler with E]]` in `self` is resolved against the
    /// handlers its caller adds.
    #[allow(clippy::too_many_arguments)]
    fn slot_in(
        &self,
        body: &Body,
        defs: &BTreeMap<u32, Place>,
        origins: &Origins,
        l: u32,
        s: &Slot,
        summaries: &BTreeMap<String, EffectSet>,
        made: &BTreeMap<String, EffectSet>,
    ) -> EffectSet {
        let tcx = self.tys.tcx();
        let os = origins.origins(l);
        let mut out = EffectSet::default();
        let declared = |what: &str| {
            EffectSet::unknown(format!(
                "{}: a call through a `dyn` value {what}",
                body.instance.name
            ))
        };
        for a in body.args() {
            let ty = body.local(a).ty;
            if !os.contains(&a.0) || !self.holds_fn(ty, &mut Vec::new()) {
                continue;
            }
            let mut t = ty;
            while let SK::Ref(i) | SK::MutRef(i) = tcx.kind(t) {
                t = i;
            }
            if s.traced || matches!(tcx.kind(t), SK::Dyn { .. }) {
                out.slots.insert(Slot {
                    key: Key::Param(a.0, Vec::new()),
                    ..s.clone()
                });
            } else {
                out.union(declared("taken out of a parameter"));
            }
        }
        for bb in &body.blocks {
            for st in &bb.statements {
                if let StatementKind::Assign(d, Rvalue::Cast(CastKind::ToDyn(idx), ..)) = &st.kind {
                    if os.contains(&d.local.0) {
                        out.union(self.slot_effects(
                            *idx,
                            Some(s.dyn_ty),
                            s.slot,
                            s.key.clone(),
                            summaries,
                        ));
                    }
                }
            }
            if let TerminatorKind::Call {
                func,
                args,
                destination,
                ..
            } = &bb.terminator.kind
            {
                let through = |a: &Operand| {
                    a.place().is_some_and(|p| {
                        os.contains(&p.local.0)
                            && matches!(place_ty(body, self.tys, p), Ok(t)
                                if refers(tcx, t.ty, 0))
                    })
                };
                if os.contains(&destination.local.0) && !s.traced {
                    out.union(declared("a call hands back"));
                } else if os.contains(&destination.local.0) || args.iter().any(through) {
                    out.union(self.call_made(body, defs, func, args, destination, summaries, made));
                }
            }
        }
        out
    }

    /// Can a value of type `ty` hold a function value?
    fn holds_fn(&self, ty: Ty, seen: &mut Vec<Ty>) -> bool {
        let tcx = self.tys.tcx();
        let mut t = ty;
        while let SK::Ref(i) | SK::MutRef(i) | SK::RawPtr { pointee: i, .. } | SK::Weak(i) =
            tcx.kind(t)
        {
            t = i;
        }
        if matches!(
            tcx.kind(t),
            SK::Fn { .. }
                | SK::Closure { .. }
                | SK::Dyn { .. }
                | SK::Opaque { .. }
                | SK::Param(_)
                | SK::Proj { .. }
                | SK::Error
        ) {
            return true;
        }
        if seen.contains(&t) {
            return false;
        }
        seen.push(t);
        self.parts(t).into_iter().any(|p| self.holds_fn(p, seen))
    }

    /// Resolve each call through the function values stored in a local
    /// (design.md § Effect variables): the local holds the function values
    /// that can flow into it ([`Analysis::stored_in`]). A call through
    /// those of a value this body cannot name has every effect; those of a
    /// parameter stay for the caller.
    fn resolve_stored(
        &self,
        body: &Body,
        origins: &Origins,
        sites: &mut [Site],
        summaries: &BTreeMap<String, EffectSet>,
        made: &BTreeMap<String, EffectSet>,
    ) {
        // A parameter whose type spells its effect variable's set
        // (`p: ref Pool[T, E, with writes(Db)]`) holds function values with
        // that set, which the front end checks every value passed fits
        // (design.md § Effect variables, B-2026-12-03-60).
        for s in sites.iter_mut() {
            let spelled: Vec<(Key, EffectSet)> = s
                .effects
                .stored
                .iter()
                .filter_map(|k| match k {
                    Key::Param(p, _) => declared_fn_value_effects(body, &Place::local(Local(*p)))
                        .map(|d| (k.clone(), d)),
                    _ => None,
                })
                .collect();
            for (k, d) in spelled {
                s.effects.stored.remove(&k);
                s.effects.union(d);
            }
        }
        let open = |s: &Site| {
            s.effects
                .stored
                .iter()
                .chain(s.effects.slots.iter().map(|s| &s.key))
                .any(|k| !matches!(k, Key::Param(..)))
        };
        if !sites.iter().any(open) {
            return;
        }
        let defs = single_defs(body);
        let mut solved: BTreeMap<u32, EffectSet> = BTreeMap::new();
        let mut solved_slots: BTreeMap<Slot, EffectSet> = BTreeMap::new();
        for s in sites.iter_mut() {
            let calls: Vec<Slot> = s
                .effects
                .slots
                .iter()
                .filter(|c| !matches!(c.key, Key::Param(..)))
                .cloned()
                .collect();
            for c in calls {
                s.effects.slots.remove(&c);
                let add = match c.key {
                    // A field's `dyn` value has the effects its type
                    // declares (design.md § `dyn Trait`).
                    Key::Local(_, ref path) if !path.is_empty() => EffectSet::unknown(format!(
                        "{}: a call through a `dyn` value in a field",
                        body.instance.name
                    )),
                    Key::Local(l, _) => solved_slots
                        .entry(c.clone())
                        .or_insert_with(|| {
                            self.slot_in(body, &defs, origins, l, &c, summaries, made)
                        })
                        .clone(),
                    _ => EffectSet::unknown(format!(
                        "{}: a call through a `dyn` value it cannot trace",
                        body.instance.name
                    )),
                };
                s.effects.union(add);
            }
            let keys: Vec<Key> = s
                .effects
                .stored
                .iter()
                .filter(|k| !matches!(k, Key::Param(..)))
                .cloned()
                .collect();
            for k in keys {
                s.effects.stored.remove(&k);
                let add = match k {
                    Key::Local(l, _) => solved
                        .entry(l)
                        .or_insert_with(|| self.stored_in(body, &defs, origins, l, summaries, made))
                        .clone(),
                    _ => EffectSet::unknown(format!(
                        "{}: a call through a function value stored in a value it cannot trace",
                        body.instance.name
                    )),
                };
                s.effects.union(add);
            }
        }
    }

    /// The effects of calling the function values the local `l` can hold:
    /// every one that can flow into it ([`Origins`]), whether erased here,
    /// made by a call that stores into it or hands it back, or passed in by
    /// the caller: a parameter's own function value is called (`calls`),
    /// and the ones a parameter holds are its caller's to resolve.
    fn stored_in(
        &self,
        body: &Body,
        defs: &BTreeMap<u32, Place>,
        origins: &Origins,
        l: u32,
        summaries: &BTreeMap<String, EffectSet>,
        made: &BTreeMap<String, EffectSet>,
    ) -> EffectSet {
        let tcx = self.tys.tcx();
        let os = origins.origins(l);
        let mut out = EffectSet::default();
        for a in body.args() {
            if !os.contains(&a.0) {
                continue;
            }
            let ty = body.local(a).ty;
            let mut t = ty;
            while let SK::Ref(i) | SK::MutRef(i) = tcx.kind(t) {
                t = i;
            }
            if matches!(tcx.kind(t), SK::Fn { .. } | SK::Closure { .. }) {
                out.calls.insert(a.0);
            } else if self.holds_fn(ty, &mut Vec::new()) {
                out.stored.insert(Key::Param(a.0, Vec::new()));
            }
        }
        for bb in &body.blocks {
            for st in &bb.statements {
                if let StatementKind::Assign(d, Rvalue::Cast(_, op, _)) = &st.kind {
                    if os.contains(&d.local.0) && is_fn_value(body, self.tys, op) {
                        out.union(self.fn_value_effects(body, defs, Some(op), summaries));
                    }
                }
            }
            if let TerminatorKind::Call {
                func,
                args,
                destination,
                ..
            } = &bb.terminator.kind
            {
                // An argument the callee can store through: a reference,
                // or a value holding one or a `shared` handle.
                let through = |a: &Operand| {
                    a.place().is_some_and(|p| {
                        os.contains(&p.local.0)
                            && matches!(place_ty(body, self.tys, p), Ok(t)
                                if refers(tcx, t.ty, 0))
                    })
                };
                if os.contains(&destination.local.0) || args.iter().any(through) {
                    out.union(self.call_made(body, defs, func, args, destination, summaries, made));
                }
            }
        }
        out
    }

    /// The effects of the task a `TaskGroup.spawn` starts with the closure
    /// `arg`. When this body makes that closure, what the closure's body
    /// reaches through its environment is keyed by the value the matching
    /// capture took (`Param(1, [k, ..])` is the `k`-th capture's key), so a
    /// task keeps the keys its code would have had in place. Every effect
    /// when the closure cannot be found.
    fn task_effects(
        &self,
        body: &Body,
        defs: &BTreeMap<u32, Place>,
        arg: Option<&Operand>,
        summaries: &BTreeMap<String, EffectSet>,
    ) -> EffectSet {
        let Some(arg) = arg else {
            return opaque();
        };
        let made = arg
            .place()
            .filter(|p| p.projection.is_empty())
            .and_then(|p| {
                body.blocks
                    .iter()
                    .flat_map(|b| &b.statements)
                    .find_map(|st| match &st.kind {
                        StatementKind::Assign(
                            d,
                            Rvalue::Aggregate(AggregateKind::Closure { .. }, ops),
                        ) if d.projection.is_empty() && d.local == p.local => Some(ops),
                        _ => None,
                    })
            });
        let Some(ops) = made else {
            return self.fn_value_effects(body, defs, Some(arg), summaries);
        };
        let caps: Vec<Key> = ops
            .iter()
            .map(|o| match o.place() {
                Some(p) => place_key(body, defs, p),
                None => Key::Fresh,
            })
            .collect();
        let bodies = self.fn_value_bodies(body, arg);
        if bodies.is_empty() {
            return opaque();
        }
        let fns = fn_params(body, self.tys);
        let mut out = EffectSet::default();
        for b in bodies {
            let Some(s) = summaries.get(&b) else {
                continue;
            };
            out.unknown |= s.unknown;
            out.why.extend(s.why.iter().cloned());
            if !s.calls.is_empty() {
                out.union(opaque());
            }
            let key = |k: &Key| match k {
                Key::Param(1, path) => match path.split_first() {
                    Some((k, rest)) => match caps.get(*k as usize) {
                        Some(c @ (Key::Param(..) | Key::Local(..) | Key::Fresh)) => {
                            extend_key(c.clone(), rest)
                        }
                        _ => Key::Any,
                    },
                    None => Key::Any,
                },
                Key::Param(..) => Key::Any,
                k => k.clone(),
            };
            for e in &s.effects {
                out.add(Effect {
                    verb: e.verb,
                    class: e.class.clone(),
                    key: key(&e.key),
                });
            }
            // A call of a function value the closure captured
            // ([`Analysis::call_effects`]): the maker's function-valued
            // parameter is called, which its callers resolve, and any other
            // function value it captured has every effect, unless the
            // closure's clause names an effect variable, whose stored calls
            // are traced. A value the closure's callees call into keeps its
            // key.
            let traced = self
                .program
                .bodies
                .get(&b)
                .is_some_and(|cb| cb.clause_names_var);
            for k in &s.stored {
                let captured_fn = match k {
                    Key::Param(1, path) if path.len() == 1 && !traced => ops
                        .get(path[0] as usize)
                        .is_some_and(|o| is_fn_value(body, self.tys, o)),
                    _ => false,
                };
                match key(k) {
                    Key::Param(p, path) if captured_fn && path.is_empty() && fns.contains(&p) => {
                        out.calls.insert(p);
                    }
                    _ if captured_fn => {
                        out.union(EffectSet::unknown(format!("{b}: a call through a value")))
                    }
                    k => {
                        out.stored.insert(k);
                    }
                }
            }
            out.slots.extend(s.slots.iter().map(|s| Slot {
                key: key(&s.key),
                ..s.clone()
            }));
        }
        out
    }

    /// The effects of calling the function value passed as `arg`: the
    /// bodies it can name, or the caller's own parameter, forwarded; every
    /// effect when it is neither.
    fn fn_value_effects(
        &self,
        body: &Body,
        defs: &BTreeMap<u32, Place>,
        arg: Option<&Operand>,
        summaries: &BTreeMap<String, EffectSet>,
    ) -> EffectSet {
        let Some(arg) = arg else {
            return opaque();
        };
        let bodies = self.fn_value_bodies(body, arg);
        if !bodies.is_empty() {
            let mut out = EffectSet::default();
            for b in bodies {
                if let Some(s) = summaries.get(&b) {
                    out.union(substitute(s, &|_| Key::Any, &|_| opaque()));
                }
            }
            return out;
        }
        match arg.place().map(|p| place_key(body, defs, p)) {
            Some(Key::Param(p, path)) if path.is_empty() => EffectSet {
                calls: BTreeSet::from([p]),
                ..EffectSet::default()
            },
            _ => arg
                .place()
                .and_then(|p| declared_fn_value_effects(body, p))
                .unwrap_or_else(|| {
                    EffectSet::unknown(format!(
                        "{}: a function value that cannot be resolved",
                        body.instance.name
                    ))
                }),
        }
    }

    /// The effects of dropping a value of type `ty` whose key is `key`.
    fn drop_glue(
        &self,
        ty: Ty,
        key: Key,
        summaries: &BTreeMap<String, EffectSet>,
        seen: &mut Vec<Ty>,
        eff: &mut EffectSet,
    ) {
        if seen.contains(&ty) {
            return;
        }
        seen.push(ty);
        let tcx = self.tys.tcx();
        let def = match tcx.kind(ty) {
            SK::Adt { def, .. } | SK::Shared { def, .. } => Some(def),
            _ => None,
        };
        if let Some(def) = def {
            if let Some(name) = self.program.drop_impls.get(&AdtId(def.0)) {
                if let Some(s) = summaries.get(name) {
                    // The Drop body's single parameter is the value itself.
                    let k = key.clone();
                    eff.union(substitute(
                        s,
                        &move |i| if i == 0 { k.clone() } else { Key::Any },
                        &|_| opaque(),
                    ));
                }
            }
        }
        // A part keeps the key only as "part of this value"; its own field
        // path is not tracked.
        for part in self.parts(ty) {
            self.drop_glue(part, key.clone(), summaries, seen, eff);
        }
        seen.pop();
    }
}

/// Field paths are cut to this length, so a recursion that walks deeper
/// into its parameter (`f(p.next)`) still reaches a fixpoint. A shorter path
/// names an enclosing value, which overlaps more: sound.
const MAX_PATH: usize = 4;

/// The effects of a call through the local `p` names, when its function
/// type declares them (B-2026-10-27-2): a call through an escaping function
/// value has the effects its type declares (core §12). The builder records
/// the clause in [`Body::fn_value_effects`]; no entry means no clause, which
/// is every effect. A declared resource is a class with no value to key it,
/// so it overlaps every value of the class, `Network` and `FileSystem` being
/// capabilities (core §12 item 5). `panics` and `allocates(Heap)` are
/// default-permitted and a clause need not write them, so they are always
/// charged: neither conflicts, and auto-par must see the panic.
fn declared_fn_value_effects(body: &Body, p: &Place) -> Option<EffectSet> {
    if !p.projection.is_empty() {
        return None;
    }
    let (_, declared) = body.fn_value_effects.iter().find(|(l, _)| *l == p.local)?;
    let mut out = clause_set(declared)?;
    out.add(Effect::new(Verb::Panics, "", Key::Any));
    out.add(Effect::new(Verb::Allocates, "Heap", Key::Any));
    Some(out)
}

/// The effects a written clause declares, `None` when one of its verbs is
/// not a plain one. A declared resource is a class with no value to key
/// it, so it overlaps every value of the class, `Network` and
/// `FileSystem` being capabilities (core §12 item 5).
fn clause_set(declared: &[DeclaredEffect]) -> Option<EffectSet> {
    let mut out = EffectSet::default();
    for d in declared {
        let verb = match d.verb.as_str() {
            "reads" => Verb::Reads,
            "writes" => Verb::Writes,
            "sends" => Verb::Sends,
            "receives" => Verb::Receives,
            "allocates" => Verb::Allocates,
            "panics" => Verb::Panics,
            "blocks" => Verb::Blocks,
            "suspends" => Verb::Suspends,
            _ => return None,
        };
        let key = if matches!(d.resource.as_str(), "Network" | "FileSystem") {
            Key::Fresh
        } else {
            Key::Any
        };
        out.add(Effect::new(verb, &d.resource, key));
    }
    Some(out)
}

/// A function value whose effects are not tracked: a closure's capture
/// environment, or the receiver of a Drop body.
fn opaque() -> EffectSet {
    EffectSet::unknown("a call through a value".to_string())
}

/// A callee's summary seen from a call site: parameter keys become the
/// keys of the matching arguments, and a call through a parameter becomes
/// the effects of calling the matching argument (`arg_fn`, by argument
/// index).
fn substitute(
    callee: &EffectSet,
    arg_key: &dyn Fn(usize) -> Key,
    arg_fn: &dyn Fn(usize) -> EffectSet,
) -> EffectSet {
    substitute_stored(callee, arg_key, arg_key, arg_fn)
}

/// [`substitute`], with the keys of the values a stored call is made
/// through taken from `stored_key`.
fn substitute_stored(
    callee: &EffectSet,
    arg_key: &dyn Fn(usize) -> Key,
    stored_key: &dyn Fn(usize) -> Key,
    arg_fn: &dyn Fn(usize) -> EffectSet,
) -> EffectSet {
    let mut out = EffectSet {
        unknown: callee.unknown,
        why: callee.why.clone(),
        logs: callee.logs,
        log_setup: callee.log_setup,
        ..EffectSet::default()
    };
    for p in &callee.calls {
        out.union(arg_fn(*p as usize - 1));
    }
    let key = |k: &Key| match k {
        Key::Param(p, path) => extend_key(arg_key(*p as usize - 1), path),
        k => k.clone(),
    };
    for e in &callee.effects {
        out.add(Effect {
            verb: e.verb,
            class: e.class.clone(),
            key: key(&e.key),
        });
    }
    out.stored.extend(callee.stored.iter().map(|k| match k {
        Key::Param(p, path) => extend_key(stored_key(*p as usize - 1), path),
        k => k.clone(),
    }));
    out.slots.extend(callee.slots.iter().map(|s| Slot {
        key: key(&s.key),
        ..s.clone()
    }));
    out
}

/// `base` with `path` appended, cut to [`MAX_PATH`].
fn extend_key(base: Key, path: &[u32]) -> Key {
    match base {
        Key::Param(r, mut base) => {
            base.extend(path);
            base.truncate(MAX_PATH);
            Key::Param(r, base)
        }
        Key::Local(r, mut base) => {
            base.extend(path);
            base.truncate(MAX_PATH);
            Key::Local(r, base)
        }
        k => k,
    }
}

/// Temporaries assigned exactly once from a borrow or a use of a place:
/// the place they stand for.
fn single_defs(body: &Body) -> BTreeMap<u32, Place> {
    let mut count: BTreeMap<u32, u32> = BTreeMap::new();
    let mut src: BTreeMap<u32, Place> = BTreeMap::new();
    for bb in &body.blocks {
        for s in &bb.statements {
            if let StatementKind::Assign(dst, rv) = &s.kind {
                if !dst.projection.is_empty() {
                    continue;
                }
                *count.entry(dst.local.0).or_default() += 1;
                let from = match rv {
                    Rvalue::Ref(_, p) => Some((p.clone(), true)),
                    Rvalue::Use(Operand::Copy(p) | Operand::Move(p)) => Some((p.clone(), false)),
                    _ => None,
                };
                if let Some((p, is_ref)) = from {
                    // A borrow stands for the borrowed place behind one
                    // `Deref`; a use stands for the place itself.
                    let mut p = p;
                    if is_ref {
                        p.projection.push(ProjElem::Deref);
                    }
                    src.insert(dst.local.0, p);
                }
            }
        }
        if let TerminatorKind::Call { destination, .. } = &bb.terminator.kind {
            *count.entry(destination.local.0).or_default() += 2;
        }
    }
    src.retain(|l, _| {
        count.get(l) == Some(&1) && matches!(body.locals[*l as usize].kind, LocalKind::Temp)
    });
    src
}

/// The function value `a` was cast from, when a temporary made it by one
/// cast (an argument coerced to its `escaping` parameter's type), else `a`.
fn uncast(body: &Body, a: &Operand) -> Operand {
    let Some(p) = a.place().filter(|p| p.projection.is_empty()) else {
        return a.clone();
    };
    let mut found = None;
    for bb in &body.blocks {
        for st in &bb.statements {
            if let StatementKind::Assign(d, rv) = &st.kind {
                if d.local == p.local && d.projection.is_empty() {
                    if found.is_some() {
                        return a.clone();
                    }
                    found = Some(rv);
                }
            }
        }
    }
    match found {
        Some(Rvalue::Cast(_, op, _)) => op.clone(),
        _ => a.clone(),
    }
}

/// The key of the pool whose factory `func` is, when `func` is the
/// reference `Pool.__factory` handed out.
fn pool_factory_key(body: &Body, defs: &BTreeMap<u32, Place>, func: &Operand) -> Option<Key> {
    let mut root = func.place()?.local;
    // Through the single-assignment temporaries the reference was copied
    // into on its way to the call.
    for _ in 0..8 {
        match defs.get(&root.0) {
            Some(p) => root = p.local,
            None => break,
        }
    }
    body.blocks.iter().find_map(|bb| match &bb.terminator.kind {
        TerminatorKind::Call {
            func: f,
            args,
            destination,
            ..
        } if destination.local == root && pool_builtin(f) == Some("__factory") => args
            .first()
            .and_then(Operand::place)
            .map(|p| place_key_in(body, defs, p, true)),
        _ => None,
    })
}

/// The method of `std.pool`'s `Pool` that `func` calls, when it is one.
fn pool_builtin(func: &Operand) -> Option<&str> {
    let Operand::Const(Const {
        kind: ConstKind::FnDef(inst),
        ..
    }) = func
    else {
        return None;
    };
    let rest = inst.name.strip_prefix("Pool")?;
    let method = if let Some(r) = rest.strip_prefix('[') {
        r.rsplit_once("].")?.1
    } else {
        rest.strip_prefix('.')?
    };
    Some(method)
}

/// The key of the value at `place`: its root (through single-assignment
/// temporaries) and the field path. An element of a collection or array
/// is `Any`, and so is a value reached only through a reference this body
/// cannot trace.
fn place_key(body: &Body, defs: &BTreeMap<u32, Place>, place: &Place) -> Key {
    place_key_in(body, defs, place, false)
}

/// [`place_key`], except that a temporary it cannot trace further is
/// named, as a local is, when `temps`: the value a call stores a function
/// value into is often one (`v.iter().map(f)` hands `sum` a temporary),
/// and [`Analysis::resolve_stored`] finds what flows into it.
fn place_key_in(body: &Body, defs: &BTreeMap<u32, Place>, place: &Place, temps: bool) -> Key {
    let mut cur = place.clone();
    for _ in 0..32 {
        let Some(src) = defs.get(&cur.local.0) else {
            break;
        };
        // `t = &p` and the use goes through `*t`: drop that `Deref`.
        let mut proj = src.projection.clone();
        let mut rest = cur.projection.as_slice();
        if proj.last() == Some(&ProjElem::Deref) && rest.first() == Some(&ProjElem::Deref) {
            proj.pop();
            rest = &rest[1..];
        }
        proj.extend_from_slice(rest);
        cur = Place {
            local: src.local,
            projection: proj,
        };
    }
    let mut path = Vec::new();
    for e in &cur.projection {
        match e {
            ProjElem::Field(f, _) if path.len() < MAX_PATH => path.push(f.0),
            ProjElem::Field(..) => {}
            ProjElem::Deref | ProjElem::Downcast(_) => {}
            ProjElem::Index(_) | ProjElem::ConstIndex(_) | ProjElem::Subarray { .. } => {
                return Key::Any
            }
        }
    }
    let root = cur.local.0;
    if root >= 1 && (root as usize) <= body.arg_count {
        return Key::Param(root, path);
    }
    match body.locals.get(root as usize).map(|d| &d.kind) {
        Some(LocalKind::User { .. }) => Key::Local(root, path),
        Some(LocalKind::Temp) if temps => Key::Local(root, path),
        // A temporary we could not trace, or the return place.
        _ => Key::Any,
    }
}

/// Strongly connected components of `edges`, each after every component
/// it reaches (Tarjan).
fn tarjan(edges: &[Vec<usize>]) -> Vec<Vec<usize>> {
    struct St<'e> {
        edges: &'e [Vec<usize>],
        index: Vec<Option<usize>>,
        low: Vec<usize>,
        on: Vec<bool>,
        stack: Vec<usize>,
        next: usize,
        out: Vec<Vec<usize>>,
    }
    fn visit(s: &mut St, v: usize) {
        s.index[v] = Some(s.next);
        s.low[v] = s.next;
        s.next += 1;
        s.stack.push(v);
        s.on[v] = true;
        for i in 0..s.edges[v].len() {
            let w = s.edges[v][i];
            match s.index[w] {
                None => {
                    visit(s, w);
                    s.low[v] = s.low[v].min(s.low[w]);
                }
                Some(iw) if s.on[w] => s.low[v] = s.low[v].min(iw),
                _ => {}
            }
        }
        if Some(s.low[v]) == s.index[v] {
            let mut comp = Vec::new();
            while let Some(w) = s.stack.pop() {
                s.on[w] = false;
                comp.push(w);
                if w == v {
                    break;
                }
            }
            comp.sort_unstable();
            s.out.push(comp);
        }
    }
    let n = edges.len();
    let mut s = St {
        edges,
        index: vec![None; n],
        low: vec![0; n],
        on: vec![false; n],
        stack: Vec::new(),
        next: 0,
        out: Vec::new(),
    };
    for v in 0..n {
        if s.index[v].is_none() {
            visit(&mut s, v);
        }
    }
    s.out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::parse_module;

    fn from_source(src: &str) -> EffectReport {
        let l = crate::mir::lower::build_source(src).unwrap_or_else(|e| panic!("{e}"));
        analyze(&l.program, &l.tys)
    }

    /// A parsed module, with every body-less callee except `externs`
    /// marked as a library native, as the lowering marks them.
    fn from_mir(src: &str, externs: &[&str]) -> (Program, TyInterner) {
        let m = parse_module(src).unwrap_or_else(|e| panic!("{e}"));
        let mut p = Program::from_module(&m);
        let names: BTreeSet<String> = p.bodies.keys().cloned().collect();
        for body in p.bodies.values_mut() {
            for bb in &mut body.blocks {
                if let TerminatorKind::Call {
                    func:
                        Operand::Const(Const {
                            kind: ConstKind::FnDef(inst),
                            ..
                        }),
                    ..
                } = &mut bb.terminator.kind
                {
                    if !names.contains(&inst.name) && !externs.contains(&inst.name.as_str()) {
                        inst.def = DefId(u32::MAX);
                    }
                }
            }
        }
        (p, m.tys)
    }

    fn effects(r: &EffectReport, name: &str) -> Vec<String> {
        r.summaries
            .get(name)
            .unwrap_or_else(|| panic!("no body {name}: {:?}", r.summaries.keys()))
            .display()
    }

    #[test]
    fn effects_println_writes_stdout() {
        let r = from_source("fn main() {\n    println(\"hi\");\n}\n");
        assert!(
            effects(&r, "main").contains(&"writes(Stdout)".to_string()),
            "{:?}",
            effects(&r, "main")
        );
        assert!(!r.summaries["main"].unknown);
    }

    /// `dbg` is transparent, so two `par` branches that each call it do
    /// not conflict.
    #[test]
    fn effects_dbg_is_transparent() {
        let r = from_source("fn main() {\n    let x = dbg(1);\n    println(x);\n}\n");
        assert!(!r.summaries["main"].unknown, "{:?}", effects(&r, "main"));
        assert!(
            !effects(&r, "main").iter().any(|e| e.contains("Stderr")),
            "{:?}",
            effects(&r, "main")
        );
    }

    /// A panic's message is part of the panic: it adds no unknown effect
    /// and no Stderr write, so two `par` branches that can each panic do
    /// not conflict.
    #[test]
    fn effects_panic_message_is_part_of_the_panic() {
        let r = from_source(
            "fn pick(v: Vec[i64], i: i64) -> i64 {
    if i >= v.len() {
        panic(f\"no item {i}\");
    }
    assert(i >= 0);
    v[i]
}

fn main() {
    let v = vec![1, 2];
    let (a, b) = par {
        let a = pick(v.clone(), 0);
        let b = pick(v.clone(), 1);
        (a, b)
    };
    println(a + b);
}
",
        );
        assert!(!r.summaries["pick"].unknown, "{:?}", effects(&r, "pick"));
        assert!(
            !effects(&r, "pick").iter().any(|e| e.contains("Stderr")),
            "{:?}",
            effects(&r, "pick")
        );
        assert!(
            par_conflicts_of(&r, "main").is_empty(),
            "{:?}",
            par_conflicts_of(&r, "main")
        );
    }

    /// C10: a value's Drop body is charged to the function whose scope
    /// drops it, and not to one that only moves it on.
    #[test]
    fn effects_drop_is_charged_where_the_drop_happens() {
        let r = from_source(
            "struct Logger { id: i64 }

impl Drop for Logger {
    fn drop(mut ref self) {
        println(\"drop\");
    }
}

fn make() {
    let l = Logger { id: 1 };
}

fn pass(l: own Logger) -> Logger {
    l
}

fn main() {
    make();
    let l = pass(Logger { id: 2 });
}
",
        );
        assert!(
            effects(&r, "make").contains(&"writes(Stdout)".to_string()),
            "{:?}",
            effects(&r, "make")
        );
        assert!(
            !effects(&r, "pass").contains(&"writes(Stdout)".to_string()),
            "{:?}",
            effects(&r, "pass")
        );
        assert!(effects(&r, "main").contains(&"writes(Stdout)".to_string()));
    }

    /// C10: mutually recursive functions share one fixpoint, so a function
    /// that prints only through its partner still prints.
    #[test]
    fn effects_recursion_reaches_a_fixpoint() {
        let r = from_source(
            "fn even(n: i64) -> bool {
    if n == 0 { return true; }
    odd(n - 1)
}

fn odd(n: i64) -> bool {
    if n == 0 { return false; }
    println(\"odd\");
    even(n - 1)
}

fn main() {
    let b = even(4);
}
",
        );
        for f in ["even", "odd", "main"] {
            assert!(
                effects(&r, f).contains(&"writes(Stdout)".to_string()),
                "{f}: {:?}",
                effects(&r, f)
            );
        }
    }

    /// A closure handed to a higher-order function is monomorphised into
    /// the callee's instance, so its effects reach the caller.
    #[test]
    fn effects_closure_effects_reach_through_a_higher_order_call() {
        let r = from_source(
            "fn apply(f: Fn(i64) -> i64, x: i64) -> i64 {
    f(x)
}

fn main() {
    let a = apply(|v: i64| v + 1, 1);
    let b = apply(|v: i64| { println(\"hi\"); v }, 2);
}
",
        );
        assert!(
            effects(&r, "main").contains(&"writes(Stdout)".to_string()),
            "{:?}",
            effects(&r, "main")
        );
        let quiet: Vec<_> = r
            .summaries
            .iter()
            .filter(|(n, s)| {
                n.starts_with("apply") && !s.display().contains(&"writes(Stdout)".to_string())
            })
            .collect();
        assert_eq!(
            quiet.len(),
            1,
            "one apply instance prints and one does not: {:?}",
            r.summaries
        );
    }

    /// C10: a callee the pass cannot see into has every effect: a call
    /// through a value, a function with no body (an `extern`), and a
    /// library native this pass has no entry for.
    #[test]
    fn effects_unresolved_callees_have_every_effect() {
        let (p, tys) = from_mir(
            "
fn through_value(_1: i64) -> () {
    let mut _0: ();
    let _2: i64;
    bb0: {
        _2 = copy _1;
        _2 = copy _1;
        _0 = copy _2() -> bb1;
    }
    bb1: {
        return;
    }
}

fn foreign() -> () {
    let mut _0: ();
    bb0: {
        _0 = ext() -> bb1;
    }
    bb1: {
        return;
    }
}

fn odd_native() -> () {
    let mut _0: ();
    bb0: {
        _0 = Gadget.frob() -> bb1;
    }
    bb1: {
        return;
    }
}

fn caller() -> () {
    let mut _0: ();
    bb0: {
        _0 = foreign() -> bb1;
    }
    bb1: {
        return;
    }
}
",
            &["ext"],
        );
        let r = analyze(&p, &tys);
        for (f, why) in [
            ("through_value", "through_value: a call through a value"),
            ("foreign", "no body for ext"),
            ("odd_native", "native Gadget.frob"),
            ("caller", "no body for ext"),
        ] {
            let s = &r.summaries[f];
            assert!(s.unknown, "{f}: {s:?}");
            assert!(s.why.contains(why), "{f}: {:?}", s.why);
        }
        // Unknown conflicts with anything that has an effect, and not with
        // a function that has none.
        let none = |_: &Key, _: &Key| false;
        let mut print = EffectSet::default();
        print.add(Effect::new(Verb::Writes, "Stdout", Key::Any));
        assert!(sets_conflict(&r.summaries["foreign"], &print, &none));
        assert!(!sets_conflict(
            &r.summaries["foreign"],
            &EffectSet::default(),
            &none
        ));
    }

    /// Core §12: a call through a function-typed parameter has the effects
    /// of the argument each caller passes, forwarded through any number of
    /// parameters; an argument that names no function has every effect.
    #[test]
    fn effects_calls_through_a_parameter_take_the_arguments_effects() {
        let (mut p, tys) = from_mir(
            "
fn apply(_1: i64, _2: i64) -> i64 {
    let mut _0: i64;
    bb0: {
        _0 = copy _1(copy _2) -> bb1;
    }
    bb1: {
        return;
    }
}

fn forward(_1: i64, _2: i64) -> i64 {
    let mut _0: i64;
    bb0: {
        _0 = apply(copy _1, copy _2) -> bb1;
    }
    bb1: {
        return;
    }
}

fn noisy(_1: i64) -> i64 {
    let mut _0: i64;
    let _2: ();
    bb0: {
        _2 = println(copy _1) -> bb1;
    }
    bb1: {
        _0 = copy _1;
        return;
    }
}

fn quiet(_1: i64) -> i64 {
    let mut _0: i64;
    bb0: {
        _0 = copy _1;
        return;
    }
}

fn loud_caller() -> () {
    let mut _0: ();
    let _1: i64;
    bb0: {
        _1 = forward(const 0_i64, const 5_i64) -> bb1;
    }
    bb1: {
        _0 = const ();
        return;
    }
}

fn quiet_caller() -> () {
    let mut _0: ();
    let _1: i64;
    bb0: {
        _1 = forward(const 0_i64, const 5_i64) -> bb1;
    }
    bb1: {
        _0 = const ();
        return;
    }
}

fn blind_caller() -> () {
    let mut _0: ();
    let _1: i64;
    bb0: {
        _1 = forward(const 0_i64, const 5_i64) -> bb1;
    }
    bb1: {
        _0 = const ();
        return;
    }
}
",
            &[],
        );
        // The text form has no function constants: pass `noisy` and
        // `quiet` by patching the first argument.
        let mut fn_const = |caller: &str, callee: &str| {
            let def = p.bodies[callee].instance.def;
            let op = Operand::Const(Const {
                ty: tys.intern(crate::mir::TyKind::FnDef(def)),
                kind: ConstKind::FnDef(p.bodies[callee].instance.clone()),
            });
            let body = p.bodies.get_mut(caller).unwrap();
            let TerminatorKind::Call { args, .. } = &mut body.blocks[0].terminator.kind else {
                unreachable!()
            };
            args[0] = op;
        };
        fn_const("loud_caller", "noisy");
        fn_const("quiet_caller", "quiet");
        let r = analyze(&p, &tys);
        assert_eq!(effects(&r, "apply"), ["calls(p1)"]);
        assert_eq!(effects(&r, "forward"), ["calls(p1)"]);
        assert!(!r.summaries["apply"].unknown);
        let loud = &r.summaries["loud_caller"];
        assert!(!loud.unknown && loud.calls.is_empty(), "{loud:?}");
        assert!(effects(&r, "loud_caller").contains(&"writes(Stdout)".to_string()));
        assert!(
            r.summaries["quiet_caller"].is_empty(),
            "{:?}",
            r.summaries["quiet_caller"]
        );
        assert!(r.summaries["blind_caller"].unknown);
        // A set that still calls a parameter orders against any effect.
        let none = |_: &Key, _: &Key| false;
        let mut print = EffectSet::default();
        print.add(Effect::new(Verb::Writes, "Stdout", Key::Any));
        assert!(sets_conflict(&r.summaries["apply"], &print, &none));
    }

    /// D6: a channel effect is keyed by the endpoint value. Inside a body
    /// the key is the parameter; at a call it becomes the argument's place.
    #[test]
    fn effects_channel_effects_are_keyed_by_the_endpoint() {
        let (p, tys) = from_mir(
            "
fn pipe(_1: ref Vec[i64], _2: ref Vec[i64]) -> () {
    let mut _0: ();
    let _3: ();
    bb0: {
        _3 = Sender[i64].send(copy _1, const 1_i64) -> bb1;
    }
    bb1: {
        _0 = Receiver[i64].recv(copy _2) -> bb2;
    }
    bb2: {
        return;
    }
}

fn main() -> () {
    let mut _0: ();
    let _1: Vec[i64]; // a
    let _2: Vec[i64]; // b
    let _3: ref Vec[i64];
    let _4: ref Vec[i64];
    bb0: {
        _1 = Vec[i64].new() -> bb1;
    }
    bb1: {
        _2 = Vec[i64].new() -> bb2;
    }
    bb2: {
        _3 = &_1;
        _4 = &_2;
        _0 = pipe(move _3, move _4) -> bb3;
    }
    bb3: {
        return;
    }
}
",
            &[],
        );
        let r = analyze(&p, &tys);
        assert_eq!(
            effects(&r, "pipe"),
            ["sends(Channel @ p1)", "receives(Channel @ p2)", "suspends"],
        );
        let site = r.sites["main"].iter().find(|s| s.block.0 == 2).unwrap();
        assert_eq!(
            site.effects.display(),
            ["sends(Channel @ l1)", "receives(Channel @ l2)", "suspends"],
        );
        // The summary cannot name `main`'s locals, which no caller can
        // reach: they are fresh.
        assert_eq!(
            effects(&r, "main")[..2],
            [
                "sends(Channel @ fresh)".to_string(),
                "receives(Channel @ fresh)".to_string()
            ],
        );
    }

    /// Child processes, the HTTP client and files have entries, so a
    /// program that uses them is not left with every effect. `Child.wait`
    /// suspends a task until the child exits (M4 item 2).
    #[test]
    fn effects_process_http_and_files_are_known() {
        let (p, tys) = from_mir(
            "
fn io(_1: ref Vec[i64], _2: ref Vec[i64], _3: ref Vec[i64]) -> () {
    let mut _0: ();
    let _4: ();
    let _5: ();
    bb0: {
        _4 = Child.wait(copy _1) -> bb1;
    }
    bb1: {
        _5 = Client.get(copy _2, const 1_i64) -> bb2;
    }
    bb2: {
        _0 = File.seek(copy _3, const 0_i64) -> bb3;
    }
    bb3: {
        return;
    }
}
",
            &[],
        );
        let r = analyze(&p, &tys);
        assert!(!r.summaries["io"].unknown, "{:?}", r.summaries["io"].why);
        assert_eq!(
            effects(&r, "io"),
            [
                // A seek has a read's effects (io.md, B-2026-12-03-2).
                "reads(File @ p3)",
                "sends(Network @ fresh)",
                "sends(ProcessTable @ p1)",
                "receives(Network @ fresh)",
                "allocates(Heap)",
                "blocks",
                "suspends",
            ],
        );
    }

    /// D6, the conflict rule itself.
    #[test]
    fn effects_d6_conflicts_follow_verb_class_and_key() {
        let e = |verb, class, key| Effect::new(verb, class, key);
        let a = Key::Local(1, vec![]);
        let b = Key::Local(2, vec![]);
        let distinct = |_: &Key, _: &Key| false;
        let aliased = |_: &Key, _: &Key| true;
        use Verb::*;
        // The same verb on the same connection keeps its order.
        assert!(conflicts(
            &e(Sends, "Network", a.clone()),
            &e(Sends, "Network", a.clone()),
            &distinct
        ));
        assert!(conflicts(
            &e(Receives, "Channel", a.clone()),
            &e(Receives, "Channel", a.clone()),
            &distinct
        ));
        // Two connections that cannot alias run in either order.
        assert!(!conflicts(
            &e(Sends, "Network", a.clone()),
            &e(Sends, "Network", b.clone()),
            &distinct
        ));
        assert!(conflicts(
            &e(Sends, "Network", a.clone()),
            &e(Sends, "Network", b.clone()),
            &aliased
        ));
        // Sends and receives never conflict, even on one connection.
        assert!(!conflicts(
            &e(Sends, "Network", a.clone()),
            &e(Receives, "Network", a.clone()),
            &aliased
        ));
        // An unkeyed effect overlaps every value of its class, not other classes.
        assert!(conflicts(
            &e(Sends, "Network", Key::Any),
            &e(Sends, "Network", b.clone()),
            &distinct
        ));
        assert!(!conflicts(
            &e(Sends, "Network", Key::Any),
            &e(Sends, "Channel", Key::Any),
            &distinct
        ));
        // Reads and writes: a write conflicts with a read or a write, two reads do not.
        assert!(conflicts(
            &e(Reads, "File", a.clone()),
            &e(Writes, "File", a.clone()),
            &distinct
        ));
        assert!(conflicts(
            &e(Writes, "Stdout", Key::Any),
            &e(Writes, "Stdout", Key::Any),
            &distinct
        ));
        assert!(!conflicts(
            &e(Reads, "File", a.clone()),
            &e(Reads, "File", a.clone()),
            &distinct
        ));
        // A field is part of its value; two different fields are disjoint.
        let f0 = Key::Local(1, vec![0]);
        let f1 = Key::Local(1, vec![1]);
        assert!(conflicts(
            &e(Sends, "Channel", a.clone()),
            &e(Sends, "Channel", f0.clone()),
            &distinct
        ));
        assert!(!conflicts(
            &e(Sends, "Channel", f0),
            &e(Sends, "Channel", f1),
            &distinct
        ));
        // A fresh value, or a capability no value roots, overlaps nothing.
        assert!(!conflicts(
            &e(Sends, "Network", Key::Fresh),
            &e(Sends, "Network", Key::Any),
            &aliased
        ));
        assert!(!conflicts(
            &e(Writes, "FileSystem", Key::Fresh),
            &e(Writes, "FileSystem", Key::Fresh),
            &aliased
        ));
        // An unknown set conflicts with an ordered effect, but not with a
        // fresh one or a capability verb.
        let set = |es: Vec<Effect>| EffectSet {
            effects: es.into_iter().collect(),
            ..EffectSet::default()
        };
        let unknown = EffectSet::unknown("test".to_string());
        assert!(sets_conflict(
            &unknown,
            &set(vec![e(Reads, "File", b.clone())]),
            &distinct
        ));
        assert!(!sets_conflict(
            &unknown,
            &set(vec![
                e(Sends, "Channel", Key::Fresh),
                e(Allocates, "Heap", Key::Any)
            ]),
            &distinct
        ));
        // Capability verbs never order anything.
        assert!(!conflicts(
            &e(Allocates, "Heap", Key::Any),
            &e(Allocates, "Heap", Key::Any),
            &aliased
        ));
        assert!(!conflicts(
            &e(Blocks, "", Key::Any),
            &e(Blocks, "", Key::Any),
            &aliased
        ));
    }

    fn par_conflicts_of(r: &EffectReport, name: &str) -> Vec<(usize, usize, String, String)> {
        r.par_conflicts.get(name).map_or(Vec::new(), |v| {
            v.iter()
                .map(|c| {
                    (
                        c.branches.0,
                        c.branches.1,
                        c.first.1.clone(),
                        c.second.1.clone(),
                    )
                })
                .collect()
        })
    }

    /// B-2026-11-07-27: the socket methods io.md gives no effect clause
    /// have a known, empty-of-resources effect set, so they conflict with
    /// nothing in a `par`.
    #[test]
    fn effects_every_str_native_the_text_library_reaches_is_known() {
        // B-2026-11-07-36: the `str.*` natives the library's parsers,
        // splitters and trimmers call were `unknown`, so two `par` branches
        // that each parsed a number conflicted.
        let src = concat!(
            "fn main() {\n",
            "    let t: Str = \" 1,b\\n c \";\n",
            "    println(i64.parse(t.trim()).unwrap_or(0));\n",
            "    println(u8.parse(t).unwrap_or(0));\n",
            "    println(f64.parse(t).unwrap_or(0.0));\n",
            "    println(t.split(\",\").count() + t.lines().count());\n",
            "    println(t.split_whitespace().count() + t.chars().count());\n",
            "    println(t.trim_start().len() + t.trim_end().len());\n",
            "    println(t.contains(\"b\") or t.starts_with(\"a\") or t.ends_with(\"c\"));\n",
            "    println(t.replace(\",\", \";\").to_uppercase().repeat(2));\n",
            "}\n",
        );
        let l = crate::mir::lower::build_source(src).unwrap_or_else(|e| panic!("{e}"));
        let mut reached = 0;
        for b in l.program.bodies.values() {
            for bb in &b.blocks {
                let TerminatorKind::Call {
                    func:
                        Operand::Const(Const {
                            kind: ConstKind::FnDef(i),
                            ..
                        }),
                    ..
                } = &bb.terminator.kind
                else {
                    continue;
                };
                if i.def != DefId(u32::MAX) || !i.name.starts_with("str.") {
                    continue;
                }
                reached += 1;
                let (base, method) = split_native(&i.name);
                assert!(
                    native_effects(base, method).is_some(),
                    "{} in {}",
                    i.name,
                    b.instance.name
                );
            }
        }
        assert!(reached > 0, "no `str` native reached");
    }

    #[test]
    fn effects_socket_address_clone_and_timeout_are_known() {
        for (base, method) in [
            ("TcpListener", "local_addr"),
            ("UdpSocket", "local_addr"),
            ("TlsListener", "local_addr"),
            ("TcpStream", "try_clone"),
            ("UdpSocket", "try_clone"),
            ("TcpStream", "set_read_timeout"),
            ("UdpSocket", "set_read_timeout"),
            ("TlsStream", "set_read_timeout"),
            ("WebSocket", "set_read_timeout"),
        ] {
            let e = native_effects(base, method);
            assert!(
                e.as_ref().is_some_and(|v| v
                    .iter()
                    .all(|(verb, r, _)| *verb == Verb::Allocates && *r == "Heap")),
                "{base}.{method}: {e:?}"
            );
        }
    }

    /// B-2026-11-07-20: two `par` branches that pass one read-only buffer
    /// to calls on two different channels do not conflict; the buffer holds
    /// no resource, so it does not join the two channels. On one channel
    /// they still do.
    #[test]
    fn effects_par_shared_scalar_buffer_keeps_two_channels_apart() {
        let r = from_source(
            "fn put(tx: Sender[i64], b: Slice[i64]) {
    tx.send(b.len());
}

fn two_channels() {
    let (tx1, rx1): (Sender[i64], Receiver[i64]) = Channel.new();
    let (tx2, rx2): (Sender[i64], Receiver[i64]) = Channel.new();
    let b: Vec[i64] = [1, 2];
    par { put(tx1, b.as_slice()), put(tx2, b.as_slice()) };
}

fn one_channel() {
    let (tx1, rx1): (Sender[i64], Receiver[i64]) = Channel.new();
    let b: Vec[i64] = [1, 2];
    par { put(tx1, b.as_slice()), put(tx1, b.as_slice()) };
}

fn main() {
    two_channels();
    one_channel();
}
",
        );
        assert!(
            par_conflicts_of(&r, "two_channels").is_empty(),
            "{:?}",
            par_conflicts_of(&r, "two_channels")
        );
        assert_eq!(
            par_conflicts_of(&r, "one_channel").len(),
            1,
            "{:?}",
            r.par_conflicts
        );
    }

    /// Core §11.2 with D6 keys: `par` branches that send on one channel
    /// (through a clone) conflict, two channels do not; a `par for` body
    /// conflicts with itself on a channel from outside, not on one each
    /// iteration makes; printing conflicts, and so does a `Drop` body that
    /// prints, which only the blocks drop elaboration adds reach.
    #[test]
    fn effects_par_branches_conflict_on_shared_resources() {
        let r = from_source(
            "struct Loud {
    n: i64,
}

impl Drop for Loud {
    fn drop(mut ref self) {
        println(self.n);
    }
}

fn produce(tx: Sender[i64], from: i64, to: i64) -> i64 {
    for i in from..to { tx.send(i); }
    to - from
}

fn two_channels() {
    let (tx1, rx1): (Sender[i64], Receiver[i64]) = Channel.new();
    let (tx2, rx2): (Sender[i64], Receiver[i64]) = Channel.new();
    let (r1, r2) = par { produce(tx1, 0, 4), produce(tx2, 4, 8) };
}

fn one_channel() {
    let (tx, rx): (Sender[i64], Receiver[i64]) = Channel.new();
    let tx2 = tx.clone();
    let (r1, r2) = par { produce(tx, 0, 4), produce(tx2, 4, 8) };
}

fn outer_tx() {
    let (tx, rx): (Sender[i64], Receiver[i64]) = Channel.new();
    let v = par for i in 0..3 { tx.send(i); i };
}

fn local_tx() {
    let v = par for i in 0..3 {
        let (tx, rx): (Sender[i64], Receiver[i64]) = Channel.new();
        tx.send(i);
        i
    };
}

fn prints() {
    let (a, b) = par { println(\"a\"), println(\"b\") };
}

fn drops() {
    let (a, b) = par { { let x = Loud { n: 1 }; 1 }, { let y = Loud { n: 2 }; 2 } };
}

fn quiet() {
    let (a, b) = par { 1 + 2, 3 * 4 };
}

fn main() {
    two_channels();
    one_channel();
    outer_tx();
    local_tx();
    prints();
    drops();
    quiet();
}
",
        );
        for name in ["two_channels", "local_tx", "quiet"] {
            assert_eq!(par_conflicts_of(&r, name), [], "{name}");
        }
        let one = par_conflicts_of(&r, "one_channel");
        assert_eq!(one.len(), 1, "{one:?}");
        assert_eq!((one[0].0, one[0].1), (0, 1));
        assert!(one[0].2.starts_with("sends(Channel @ l"), "{one:?}");
        let outer = par_conflicts_of(&r, "outer_tx");
        assert_eq!(outer.len(), 1, "{outer:?}");
        assert_eq!((outer[0].0, outer[0].1), (0, 0));
        for name in ["prints", "drops"] {
            assert_eq!(
                par_conflicts_of(&r, name),
                [(0, 1, "writes(Stdout)".into(), "writes(Stdout)".into())],
                "{name}"
            );
        }
    }

    /// Two client calls open two connections: the `Network` capability
    /// does not order them. Two writes on files a caller passed do conflict,
    /// since the caller can pass one file twice.
    #[test]
    fn effects_par_capabilities_do_not_conflict_but_parameters_may_alias() {
        // The handles are a struct's, which holds a resource: a `Vec[i64]`
        // holds none, so two of them never alias (B-2026-11-07-20).
        let (p, tys) = from_mir(
            "
struct File { fd: i64 }

fn fetch(_1: ref Vec[i64], _2: ref Vec[i64]) -> () {
    let mut _0: ();
    let _3: ();
    let _4: ();
    par#0 block [bb1] [bb2]
    bb0: {
        goto -> bb1;
    }
    bb1: {
        _3 = Client.get(copy _1, const 1_i64) -> bb2;
    }
    bb2: {
        _4 = Client.get(copy _2, const 2_i64) -> bb3;
    }
    bb3: {
        return;
    }
}

fn store(_1: ref File, _2: ref File) -> () {
    let mut _0: ();
    let _3: ();
    let _4: ();
    par#0 block [bb1] [bb2]
    bb0: {
        goto -> bb1;
    }
    bb1: {
        _3 = File.write(copy _1, const 1_i64) -> bb2;
    }
    bb2: {
        _4 = File.write(copy _2, const 2_i64) -> bb3;
    }
    bb3: {
        return;
    }
}
",
            &[],
        );
        let r = analyze(&p, &tys);
        assert_eq!(par_conflicts_of(&r, "fetch"), []);
        assert_eq!(
            par_conflicts_of(&r, "store"),
            [(0, 1, "writes(File @ p1)".into(), "writes(File @ p2)".into())]
        );
    }

    /// Core §11.2, the place half (B-2026-10-19-47): branches that both
    /// push to one `Vec` conflict, and so do two iterations of a `par for`
    /// that push to one from outside. Reading one place in both, writing
    /// two fields of one struct, a branch's own `let` and the iteration's
    /// own binding do not.
    #[test]
    fn effects_par_branches_conflict_on_shared_places() {
        let r = from_source(
            "struct Pair {
    a: Vec[i64],
    b: Vec[i64],
}

fn both_push() {
    let mut v: Vec[i64] = Vec.new();
    par {
        { v.push(1); },
        { v.push(2); },
    };
}

fn push_and_read() {
    let mut v: Vec[i64] = Vec.new();
    let (x, y) = par { { v.push(1); 0 }, v.len() };
}

fn iterations_push() {
    let xs: Vec[i64] = Vec.new();
    let mut out: Vec[i64] = Vec.new();
    let v = par for x in xs {
        out.push(x);
        0
    };
}

fn both_read() {
    let v: Vec[i64] = Vec.new();
    let (x, y) = par { v.len(), v.len() };
}

fn two_fields() {
    let mut p = Pair { a: Vec.new(), b: Vec.new() };
    par {
        { p.a.push(1); },
        { p.b.push(2); },
    };
}

fn own_lets() {
    let n = 3;
    let (x, y) = par {
        { let mut v: Vec[i64] = Vec.new(); v.push(n); v.len() },
        { let mut v: Vec[i64] = Vec.new(); v.push(n); v.len() },
    };
}

fn own_binding() {
    let xs: Vec[i64] = Vec.new();
    let v = par for x in xs {
        let mut acc: Vec[i64] = Vec.new();
        acc.push(x);
        acc.len()
    };
}

fn main() {
    both_push();
    push_and_read();
    iterations_push();
    both_read();
    two_fields();
    own_lets();
    own_binding();
}
",
        );
        for name in ["both_read", "two_fields", "own_lets", "own_binding"] {
            assert_eq!(par_conflicts_of(&r, name), [], "{name}");
        }
        assert_eq!(
            par_conflicts_of(&r, "both_push"),
            [(
                0,
                1,
                "mutable borrow of v".into(),
                "mutable borrow of v".into()
            )]
        );
        assert_eq!(
            par_conflicts_of(&r, "push_and_read"),
            [(0, 1, "mutable borrow of v".into(), "read of v".into())]
        );
        assert_eq!(
            par_conflicts_of(&r, "iterations_push"),
            [(
                0,
                0,
                "mutable borrow of out".into(),
                "mutable borrow of out".into()
            )]
        );
    }

    /// A conflict refuses the program before it runs; atomics, the way
    /// concurrent branches share mutable state, do not conflict.
    #[test]
    fn effects_par_conflict_refuses_the_run() {
        let printing = "fn main() {
    let (a, b) = par { println(\"a\"), println(\"b\") };
}
";
        let Err(e) = crate::mir::lower::run_source(printing) else {
            panic!("two printing branches must be refused");
        };
        assert!(
            e.starts_with("effects: in `main` at line 2, both branches have `writes(Stdout)`"),
            "{e}"
        );
        let atomic = "sync struct Counter { count: Atomic[i64] }
fn bump(c: ref Counter) { let _ = c.count.fetch_add(1, MemoryOrdering.Relaxed); }
fn main() {
    let c = Counter { count: Atomic.new(0) };
    par { bump(c); bump(c); }
    println(c.count.load(MemoryOrdering.Relaxed));
}
";
        let r = from_source(atomic);
        assert_eq!(par_conflicts_of(&r, "main"), []);
    }

    /// A recursion that walks deeper into its parameter each round still
    /// stops: keys are cut to a fixed path length.
    #[test]
    fn effects_key_paths_are_bounded() {
        let mut s = EffectSet::default();
        s.add(Effect::new(
            Verb::Sends,
            "Channel",
            Key::Param(1, vec![0; MAX_PATH]),
        ));
        let out = substitute(&s, &|_| Key::Param(1, vec![0]), &|_| opaque());
        assert_eq!(
            out.effects.iter().next().unwrap().key,
            Key::Param(1, vec![0; MAX_PATH])
        );
    }

    /// The regex natives allocate and nothing else (docs/library/regex.md
    /// § Effects), so `Regex.escape`, which is one native call, cannot
    /// panic. Methods with a loop or an index still can, as far as the
    /// analysis sees: their bodies' arithmetic and indexing are checked.
    #[test]
    fn effects_regex_natives_do_not_panic() {
        let r = from_source(
            "fn esc() -> String {
    Regex.escape(\"a.b\")
}
fn main() {
    println(esc());
}
",
        );
        assert_eq!(effects(&r, "esc"), vec!["allocates(Heap)".to_string()]);
    }

    /// Core semantics §14.3 and §14.6: which bodies take a hidden provider
    /// parameter for `Clock`, read or write, through callees, mutual
    /// recursion, closures and a provider method that prints; the
    /// `with_provider` call supplies its closure, and the uses in `main`
    /// that nothing supplies are `E_NO_PROVIDER`.
    #[test]
    fn effects_hidden_provider_parameters() {
        let src = "
struct Fake { t: i64 }
struct Loud { t: i64 }

fn Fake.now(_1: ref Fake) -> i64 {
    let mut _0: i64;
    bb0: {
        _0 = const 1_i64;
        return;
    }
}

fn Loud.now(_1: ref Loud) -> i64 {
    let mut _0: i64;
    let _2: ();
    bb0: {
        _2 = println(const \"tick\") -> bb1;
    }
    bb1: {
        _0 = const 2_i64;
        return;
    }
}

fn Fake.bump(_1: mut ref Fake) -> () {
    let mut _0: ();
    bb0: {
        _0 = const ();
        return;
    }
}

fn Loud.bump(_1: mut ref Loud) -> () {
    let mut _0: ();
    bb0: {
        _0 = const ();
        return;
    }
}

fn read_it() -> i64 {
    let mut _0: i64;
    bb0: {
        _0 = Clock.now() -> bb1;
    }
    bb1: {
        return;
    }
}

fn write_it() -> () {
    let mut _0: ();
    bb0: {
        _0 = Clock.bump() -> bb1;
    }
    bb1: {
        return;
    }
}

fn relay() -> i64 {
    let mut _0: i64;
    bb0: {
        _0 = read_it() -> bb1;
    }
    bb1: {
        return;
    }
}

fn both() -> () {
    let mut _0: ();
    let _1: i64;
    bb0: {
        _1 = relay() -> bb1;
    }
    bb1: {
        _0 = write_it() -> bb2;
    }
    bb2: {
        return;
    }
}

fn ping(_1: i64) -> i64 {
    let mut _0: i64;
    bb0: {
        _0 = pong(copy _1) -> bb1;
    }
    bb1: {
        return;
    }
}

fn pong(_1: i64) -> i64 {
    let mut _0: i64;
    let _2: i64;
    bb0: {
        _2 = ping(copy _1) -> bb1;
    }
    bb1: {
        _0 = read_it() -> bb2;
    }
    bb2: {
        return;
    }
}

fn pure() -> i64 {
    let mut _0: i64;
    bb0: {
        _0 = const 3_i64;
        return;
    }
}

fn cl_read(_1: ()) -> i64 {
    let mut _0: i64;
    bb0: {
        _0 = read_it() -> bb1;
    }
    bb1: {
        return;
    }
}

fn cl_both(_1: ()) -> () {
    let mut _0: ();
    bb0: {
        _0 = both() -> bb1;
    }
    bb1: {
        return;
    }
}

fn main() -> () {
    let mut _0: ();
    let _1: Fake;
    let _2: closure#14();
    let _3: ();
    let _4: closure#13();
    let _5: i64;
    bb0: {
        _1 = Fake { const 1_i64 };
        _2 = closure#14() [];
        _3 = with_provider[Clock](move _1, move _2) -> bb1;
    }
    bb1: {
        _4 = closure#13() [];
        goto -> bb2;
    }
    bb2: {
        _5 = relay() -> bb3;
    }
    bb3: {
        _0 = const ();
        return;
    }
}
";
        let (mut p, tys) = from_mir(src, &[]);
        assert_eq!(p.bodies["cl_read"].instance.def, DefId(13));
        assert_eq!(p.bodies["cl_both"].instance.def, DefId(14));
        let ty = |body: &str, local: usize| p.bodies[body].locals[local].ty;
        let fake = ty("main", 1);
        let loud = {
            let tcx = tys.tcx();
            match tcx.kind(ty("Loud.now", 1)) {
                SK::Ref(t) => t,
                _ => unreachable!(),
            }
        };
        let methods = |t: &str| {
            BTreeMap::from([
                ("now".to_string(), format!("{t}.now")),
                ("bump".to_string(), format!("{t}.bump")),
            ])
        };
        let mut decl = ResourceDecl {
            methods: BTreeMap::from([("now".to_string(), false), ("bump".to_string(), true)]),
            default: None,
            default_static: None,
            default_stateful: false,
            impls: BTreeMap::from([(fake, methods("Fake")), (loud, methods("Loud"))]),
        };
        p.resources.insert("Clock".to_string(), decl.clone());
        let r = analyze(&p, &tys);
        let takes = |f: &str| -> Vec<String> {
            r.providers
                .get(f)
                .map(|n| n.iter().map(|(r, a)| format!("{r} {a:?}")).collect())
                .unwrap_or_default()
        };
        for (f, want) in [
            ("read_it", vec!["Clock Reads"]),
            ("write_it", vec!["Clock Writes"]),
            ("relay", vec!["Clock Reads"]),
            ("both", vec!["Clock Writes"]),
            ("ping", vec!["Clock Reads"]),
            ("pong", vec!["Clock Reads"]),
            ("cl_read", vec!["Clock Reads"]),
            ("cl_both", vec!["Clock Writes"]),
            ("pure", vec![]),
            ("Fake.now", vec![]),
            // The closure `with_provider` is given needs no provider from
            // `main`, but the one made outside it and the call do.
            ("main", vec!["Clock Reads"]),
        ] {
            assert_eq!(takes(f), want, "{f}");
        }
        let sites: Vec<String> = r
            .no_provider
            .iter()
            .map(|n| format!("{} {:?} {}", n.instance, n.block, n.resource))
            .collect();
        assert_eq!(
            sites,
            ["main BasicBlock(1) Clock", "main BasicBlock(2) Clock"]
        );
        // A call on the resource reads or writes it, and runs every bound
        // provider's method: `Loud.now` prints.
        assert!(effects(&r, "read_it").contains(&"reads(Clock)".to_string()));
        assert!(effects(&r, "read_it").contains(&"writes(Stdout)".to_string()));
        assert!(effects(&r, "write_it").contains(&"writes(Clock)".to_string()));
        // `with_provider` supplies `Clock`, so its call has the closure's
        // other effects but none on `Clock`.
        let bb0 = r.sites["main"]
            .iter()
            .find(|s| s.block == BasicBlock(0))
            .unwrap();
        let shown = bb0.effects.display();
        assert!(shown.iter().all(|e| !e.contains("Clock")), "{shown:?}");
        assert!(shown.contains(&"writes(Stdout)".to_string()), "{shown:?}");
        // A program-rooted resource has a default provider, so nothing is
        // missing (§14.7); the hidden parameters stay as they were.
        decl.default = Some(fake);
        p.resources.insert("Clock".to_string(), decl);
        let r2 = analyze(&p, &tys);
        assert!(r2.no_provider.is_empty(), "{:?}", r2.no_provider);
        assert_eq!(r2.providers, r.providers);
    }

    /// M4 item 3: the bodies with `suspends` are the ones the coroutine
    /// detection finds over direct calls: a suspending native, every body
    /// that reaches it, and not a body that does not.
    #[test]
    fn effects_suspends_follows_direct_calls_like_the_coroutine_set() {
        let src = "
fn wait() {
    sleep_ms(1);
}

fn mid(x: i64) -> i64 {
    wait();
    x + 1
}

fn plain(x: i64) -> i64 {
    x
}

fn main() {
    let a = plain(2);
    println(mid(a));
}
";
        let l = crate::mir::lower::build_source(src).unwrap_or_else(|e| panic!("{e}"));
        let r = analyze(&l.program, &l.tys);
        let set = r.suspending();
        let names: Vec<&str> = set.iter().map(|s| s.as_str()).collect();
        assert_eq!(names, ["main", "mid", "wait"]);
        assert_eq!(
            r.suspending(),
            super::super::coroutine::coroutines(l.program.bodies.values())
        );
        assert!(!effects(&r, "plain").contains(&"suspends".to_string()));
    }

    /// A function passed to a higher-order function is monomorphised into
    /// the callee's instance, so the instance suspends when the function
    /// does, and its caller with it, as the coroutine detection also finds.
    #[test]
    fn effects_suspends_through_a_higher_order_instance() {
        let src = "
fn wait(x: i64) -> i64 {
    sleep_ms(1);
    x
}

fn apply(f: Fn(i64) -> i64, x: i64) -> i64 {
    f(x)
}

fn main() {
    println(apply(wait, 3));
}
";
        let l = crate::mir::lower::build_source(src).unwrap_or_else(|e| panic!("{e}"));
        let r = analyze(&l.program, &l.tys);
        let set = r.suspending();
        assert_eq!(set.len(), 3, "{set:?}");
        assert!(set.contains("main") && set.contains("wait"));
        assert!(set.iter().any(|n| n.starts_with("apply{")), "{set:?}");
        assert_eq!(
            set,
            super::super::coroutine::coroutines(l.program.bodies.values())
        );
    }

    /// A spawn suspends the spawner while it waits for a slot in the group
    /// (concurrency.md, review-thread ruling 2026-12-02, B-2026-12-03-2),
    /// so each spawn site carries `suspends` of its own; waiting for the
    /// tasks at the end of the `par` suspends too.
    #[test]
    fn effects_spawn_suspends_the_spawner() {
        let src = "
fn wait(x: i64) -> i64 {
    sleep_ms(1);
    x
}

fn main() {
    let (a, b) = par { wait(1), wait(2) };
    println(a + b);
}
";
        let l = crate::mir::lower::build_source(src).unwrap_or_else(|e| panic!("{e}"));
        let r = analyze(&l.program, &l.tys);
        let main = l.program.bodies.get("main").unwrap();
        let mut spawns = 0;
        for s in &r.sites["main"] {
            let TerminatorKind::Call {
                func:
                    Operand::Const(Const {
                        kind: ConstKind::FnDef(inst),
                        ..
                    }),
                ..
            } = &main.blocks[s.block.0 as usize].terminator.kind
            else {
                continue;
            };
            if inst.name == "TaskGroup.spawn" {
                spawns += 1;
                assert!(
                    s.effects.display().contains(&"suspends".to_string()),
                    "{:?}",
                    s.effects.display()
                );
            }
        }
        assert_eq!(spawns, 2);
        assert!(r.suspending().contains("main"));
    }

    /// Every native the MIR interpreter dispatches has an effect set here,
    /// the sweep after B-2026-11-07-27 and -36 (each one family missing).
    /// A native the table does not know is `unknown`, and an unknown
    /// effect conflicts with every other effect in a `par`, so a
    /// missing entry refuses correct programs (`par { i64.parse(a),
    /// i64.parse(b) }` was refused over `str.char_at_byte`). The natives
    /// are read off the interpreter's own dispatch (`fn native` in
    /// interp.rs): a `(Base, "method")` arm needs that pair here, and a
    /// `(Base, _)` arm needs every method of `Base` here. The few left
    /// unknown on purpose are listed with the reason.
    #[test]
    fn effects_every_interpreted_native_has_an_effect_set() {
        // Natives whose effects are the program's own, so `unknown` is
        // the honest answer.
        const UNKNOWN_ON_PURPOSE: &[(&str, &str)] = &[
            // It calls whichever exporter is registered, which can be the
            // program's own (see `native_effects`).
            ("Log", "*"),
            // A `LazyLock` runs its initializer at the first `get`, which
            // is a closure from wherever the lock was made.
            ("LazyLock", "get"),
            // Ending the process ends every branch and task.
            ("process", "exit"),
        ];
        let src = include_str!("interp.rs");
        let start = src
            .find("    fn native(&mut self, name: &str")
            .expect("interp.rs has `fn native`");
        let end = start + 1 + src[start + 1..].find("\n    fn ").expect("a fn after it");
        let body = &src[start..end];
        let arm = regex::Regex::new(
            r#"\(\s*((?:"[\w\[\]]+"\s*\|\s*)*"[\w\[\]]+")\s*,\s*((?:"\w+"\s*\|\s*)*"\w+"|_|[a-z]\w*)\s*,?\s*\)\s*(?:if [^=]*)?=>"#,
        )
        .unwrap();
        let lit = regex::Regex::new(r#""([^"]+)""#).unwrap();
        let free = regex::Regex::new(r#"\|\| name == "(\w+)"|\bif name == "(\w+)""#).unwrap();
        let mut asked: BTreeSet<(String, String)> = BTreeSet::new();
        for c in arm.captures_iter(body) {
            let methods: Vec<String> = lit.captures_iter(&c[2]).map(|m| m[1].to_string()).collect();
            for b in lit.captures_iter(&c[1]) {
                if methods.is_empty() {
                    asked.insert((b[1].to_string(), "*".to_string()));
                }
                for m in &methods {
                    asked.insert((b[1].to_string(), m.clone()));
                }
            }
        }
        for c in free.captures_iter(body) {
            let n = c.get(1).or_else(|| c.get(2)).unwrap().as_str();
            asked.insert((n.to_string(), String::new()));
        }
        // The interpreter forwards a `str` view's natives to `String`'s.
        asked.insert(("str".to_string(), "char_at_byte".to_string()));
        asked.insert(("str".to_string(), "is_empty".to_string()));
        assert!(
            asked.len() > 150,
            "read {} natives off interp.rs",
            asked.len()
        );
        let missing: Vec<String> = asked
            .iter()
            .filter(|(b, m)| {
                !UNKNOWN_ON_PURPOSE
                    .iter()
                    .any(|(ub, um)| ub == b && (*um == "*" || um == m))
            })
            .filter(|(b, m)| {
                // `*` asks for a method no arm names, which only a catch-all
                // for the base answers.
                let m = if m == "*" { "\u{0}any" } else { m.as_str() };
                native_effects(b, m).is_none()
            })
            .map(|(b, m)| format!("{b}.{m}"))
            .collect();
        assert!(
            missing.is_empty(),
            "natives with no effect set: {missing:?}"
        );
    }
}
