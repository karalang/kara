//! Whole-program effect-graph emission — the data behind Cartographer.
//!
//! This module is **wasm-safe** (no `std::process`, no filesystem) so the
//! same code path serves both the native CLI (`karac query effects
//! <file>` / `query concurrency <file>`) and the browser studio (the
//! `karac-playground` WASM `cartograph` export). The CLI emitters in
//! `src/cli.rs` delegate to the JSON builders here, and [`cartograph_json`]
//! drives the analysis pipeline directly — so every surface produces a
//! byte-identical graph.
//!
//! The graph itself: one node per source-defined function (free fn, impl
//! method, trait default method) carrying its inferred + declared effects,
//! the directed call-graph edges between them, and — from the concurrency
//! pass — each function's parallel bands. Node keys (`fn` / `Type.method`)
//! join 1:1 across the effect and concurrency envelopes and with
//! `karac query affected-by`. See `docs/dogfooding.md` § Cartographer.

use std::fmt::Write as _;

use crate::ast::{Block, Expr, ExprKind, Function, Program, StmtKind};
use crate::call_graph::CallGraph;
use crate::concurrency::{ConcurrencyAnalysis, FunctionConcurrency, SerializationCause};
use crate::effectchecker::{DeclaredEffects, EffectCheckResult, EffectSet};
use crate::token::Span;

// ── JSON helpers (module-local so this stays free of the CLI layer) ──────────

/// Escape and quote `s` as a JSON string literal.
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < '\x20' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// The verb→keyword spelling lives once, in `effect_render`; this wasm-safe
// JSON emitter shares it so the CLI/browser-studio graph stays byte-identical
// to every other rendering. (Kept as a module-local alias so the many call
// sites below read unchanged.)
use crate::effect_render::verb_keyword as effect_verb_str;

/// Render a source span as a `{"file","line","column"}` JSON object.
/// Mirrors `cli::span_to_json`'s field shape (kept module-local so this
/// stays free of the CLI layer and wasm-safe).
fn span_json(span: &Span, filename: &str) -> String {
    format!(
        "{{\"file\":{},\"line\":{},\"column\":{}}}",
        json_string(filename),
        span.line,
        span.column,
    )
}

/// Render a function's per-statement spans as a JSON array indexed by the
/// same ordinal used in `parallel_groups`/`serialization_points`, so the
/// concurrency surface is self-locating: `statement_spans[i]` locates the
/// statement referenced by ordinal `i`.
pub(crate) fn statement_spans_json(fc: &FunctionConcurrency, filename: &str) -> String {
    let entries: Vec<String> = fc
        .statement_spans
        .iter()
        .map(|s| span_json(s, filename))
        .collect();
    format!("[{}]", entries.join(","))
}

/// Render a [`SerializationCause`] as the structured `serialized_by`
/// object — the machine-readable counterpart to the prose `reason`.
fn serialized_by_json(cause: &SerializationCause) -> String {
    match cause {
        SerializationCause::SeqOrdering => "{\"category\":\"seq_ordering\"}".to_string(),
        SerializationCause::DataDependency { kind, vars } => {
            let vars_json: Vec<String> = vars.iter().map(|v| json_string(v)).collect();
            format!(
                "{{\"category\":\"data_dependency\",\"kind\":{},\"vars\":[{}]}}",
                json_string(kind.as_str()),
                vars_json.join(","),
            )
        }
        SerializationCause::PolymorphicEffect => {
            "{\"category\":\"polymorphic_effect\"}".to_string()
        }
        SerializationCause::EffectConflict { resource, verbs } => {
            format!(
                "{{\"category\":\"effect_conflict\",\"resource\":{},\"verbs\":[{},{}]}}",
                json_string(resource),
                json_string(effect_verb_str(&verbs.0)),
                json_string(effect_verb_str(&verbs.1)),
            )
        }
    }
}

// ── JSON builders (shared with the CLI per-function + whole-program paths) ────

/// Render an `EffectSet` as a JSON array of `{"verb","resource"}` objects.
pub(crate) fn effect_set_json(set: &EffectSet) -> String {
    effect_set_json_rooted(set, &|_| Vec::new())
}

/// [`effect_set_json`], with `"roots"` on an effect a clause named through a
/// parameter: `{"verb":"writes","resource":"FileSystem","roots":["f"]}` for
/// `with writes(f)` on an `f: ref File` (B-2026-11-25-35).
pub(crate) fn effect_set_json_rooted(
    set: &EffectSet,
    roots_of: &dyn Fn(&crate::effectchecker::Effect) -> Vec<String>,
) -> String {
    let list: Vec<String> = set
        .effects
        .iter()
        .map(|te| {
            let roots = roots_of(&te.effect);
            let roots = if roots.is_empty() {
                String::new()
            } else {
                let names: Vec<String> = roots.iter().map(|r| json_string(r)).collect();
                format!(",\"roots\":[{}]", names.join(","))
            };
            format!(
                "{{\"verb\":{},\"resource\":{}{roots}}}",
                json_string(effect_verb_str(&te.effect.verb)),
                json_string(&te.effect.resource),
            )
        })
        .collect();
    format!("[{}]", list.join(","))
}

/// The parameters a function's clause named for `effect`, when the clause
/// wrote it rooted at one (`sends(tx)`, `writes(f)`); empty otherwise. The
/// inferred set takes the same roots, since the body's effect is the one
/// the clause declares (B-2026-11-25-35).
pub(crate) fn declared_roots_of(
    effects: &EffectCheckResult,
    declared: Option<&DeclaredEffects>,
    effect: &crate::effectchecker::Effect,
) -> Vec<String> {
    let set = match declared {
        Some(DeclaredEffects::Explicit(set)) | Some(DeclaredEffects::PolymorphicWithFixed(set)) => {
            set
        }
        _ => return Vec::new(),
    };
    set.effects
        .iter()
        .filter(|te| te.effect == *effect)
        .find_map(|te| match &te.origin {
            crate::effectchecker::EffectOrigin::Direct(span) => effects
                .declared_roots
                .iter()
                .find(|((o, e), _)| *o == span.offset && e == effect)
                .map(|(_, v)| v.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// The parameters each function's own body acts on for an effect, by
/// function name and then by `(verb, resource)`: the MIR effect pass's
/// summary keys read back to the parameters' names (`sends(Channel @ p1)`
/// in `fn inner(tx: ref Sender[i64])` is `["tx"]`), present only when every
/// key of that verb and class is a parameter. Plain data the CLI fills; a
/// caller with no MIR passes an empty map (B-2026-11-25-59).
pub(crate) type InferredRoots =
    std::collections::HashMap<String, std::collections::HashMap<(String, String), Vec<String>>>;

/// A function's inferred and declared effects as JSON, each effect a clause
/// named through a parameter carrying its `"roots"`. An inferred effect no
/// clause roots takes the parameters `inferred_roots` names for it, so a
/// function with no clause shows what one with a clause does.
pub(crate) fn function_effects_json(
    effects: &EffectCheckResult,
    function: &str,
    inferred_roots: &InferredRoots,
) -> (String, String) {
    let declared = effects.declared_effects.get(function);
    let roots_of = |e: &crate::effectchecker::Effect| declared_roots_of(effects, declared, e);
    let inferred_roots_of = |e: &crate::effectchecker::Effect| {
        let named = roots_of(e);
        if !named.is_empty() {
            return named;
        }
        inferred_roots
            .get(function)
            .and_then(|m| {
                m.iter()
                    .find(|((v, r), _)| v == effect_verb_str(&e.verb) && r == &e.resource)
                    .map(|(_, v)| v)
            })
            .cloned()
            .unwrap_or_default()
    };
    // The body's own set where a clause seeded the inferred one, so a
    // clause wider than the body shows (B-2026-12-04-5).
    let inferred = effects
        .body_effects
        .get(function)
        .or_else(|| effects.inferred_effects.get(function))
        .map(|set| effect_set_json_rooted(set, &inferred_roots_of))
        .unwrap_or_else(|| "[]".to_string());
    let declared_json = match declared {
        Some(DeclaredEffects::Explicit(set)) => effect_set_json_rooted(set, &roots_of),
        Some(DeclaredEffects::PolymorphicWithFixed(set)) => format!(
            "{{\"polymorphic\":true,\"fixed\":{}}}",
            effect_set_json_rooted(set, &roots_of)
        ),
        other => declared_effects_json(other),
    };
    (inferred, declared_json)
}

/// Render a function's `declared_effects` JSON value: `null` (none /
/// absent), `"polymorphic"`, an explicit array, or the
/// polymorphic-with-fixed object.
pub(crate) fn declared_effects_json(declared: Option<&DeclaredEffects>) -> String {
    match declared {
        Some(DeclaredEffects::Explicit(set)) => effect_set_json(set),
        Some(DeclaredEffects::Polymorphic) => "\"polymorphic\"".to_string(),
        Some(DeclaredEffects::PolymorphicWithFixed(set)) => {
            format!(
                "{{\"polymorphic\":true,\"fixed\":{}}}",
                effect_set_json(set)
            )
        }
        Some(DeclaredEffects::None) | None => "null".to_string(),
    }
}

/// Render a function's `parallel_groups` as a JSON array of
/// `{"statements":[…],"reason":…}` objects.
pub(crate) fn parallel_groups_json(fc: &FunctionConcurrency) -> String {
    let group_entries: Vec<String> = fc
        .parallel_groups
        .iter()
        .map(|g| {
            let indices: Vec<String> = g.statement_indices.iter().map(|i| i.to_string()).collect();
            format!(
                "{{\"statements\":[{}],\"reason\":{}}}",
                indices.join(","),
                json_string(&g.reason),
            )
        })
        .collect();
    format!("[{}]", group_entries.join(","))
}

/// Render a function's `serialization_points` as a JSON array of
/// `{"statements":[…],"reason":…,"resource":…,"blocking_callees":[…]}`
/// objects — the inverse of `parallel_groups`. Inverting `blocking_callees`
/// across functions yields the "which callers does this function block"
/// attribution view.
pub(crate) fn serialization_points_json(fc: &FunctionConcurrency) -> String {
    let entries: Vec<String> = fc
        .serialization_points
        .iter()
        .map(|sp| {
            let indices: Vec<String> = sp.statement_indices.iter().map(|i| i.to_string()).collect();
            let callees: Vec<String> = sp.blocking_callees.iter().map(|c| json_string(c)).collect();
            format!(
                "{{\"statements\":[{}],\"reason\":{},\"resource\":{},\"blocking_callees\":[{}],\"serialized_by\":{}}}",
                indices.join(","),
                json_string(&sp.reason),
                json_string(&sp.resource),
                callees.join(","),
                serialized_by_json(&sp.cause),
            )
        })
        .collect();
    format!("[{}]", entries.join(","))
}

/// Render a function's `reorder_opportunities` as a JSON array of
/// `{"statements":[i,j],"movable_statement":m,"reason":…}` objects — the
/// deterministic "a legal reorder would expose more parallelism here"
/// advisory. `statements` are independent ordinals (index into
/// `statement_spans`); `movable_statement` is the one that can slide
/// adjacent to its partner.
pub(crate) fn reorder_opportunities_json(fc: &FunctionConcurrency) -> String {
    let entries: Vec<String> = fc
        .reorder_opportunities
        .iter()
        .map(|op| {
            let indices: Vec<String> = op.statement_indices.iter().map(|i| i.to_string()).collect();
            format!(
                "{{\"statements\":[{}],\"movable_statement\":{},\"reason\":{}}}",
                indices.join(","),
                op.movable_statement,
                json_string(&op.reason),
            )
        })
        .collect();
    format!("[{}]", entries.join(","))
}

/// Render a function's recognized `loop_reductions` as a JSON array — the
/// **Tier-2 loop fan-out** decisions (`design.md § 8876` "compute fan-out …
/// associative reductions"), which are a *separate* mechanism from the
/// statement-level `parallel_groups` above and were previously absent from
/// this surface entirely (B-2026-07-29-29).
///
/// Field contract, deliberately named so no field over-promises:
///
/// - `lowering` — what the analysis decided this loop becomes:
///   `"parallel_fanout"` (dispatched across the worker pool) or
///   `"sequential_tabulate"` (the single-threaded push→in-place-store
///   rewrite, which is *not* parallel). `LoopReduction::seq` is the
///   discriminator; conflating the two is what made a recognized-but-
///   sequential loop read as parallelized.
/// - `fanned_out` — the question a caller actually has: does this loop
///   dispatch across the worker pool in the *emitted binary*? Recognition and
///   emission are different answers, and reporting the first as the second was
///   the original defect.
/// - `cost_gate` — which gate decided. `"fanout"` when the loop dispatches, the
///   declining gate's name when it does not (`declined_memory_bound`,
///   `declined_below_cost_threshold`, `declined_variable_k_param_bound`), and
///   `"n/a"` on a sequential-tabulate entry, which has no dispatch to gate.
/// - `reason` — the same decision in prose.
/// - `collect_tabulate` — the exactly-one-unconditional-push shape that
///   licenses in-place slot writes (order-preserving).
///
/// The verdict comes from [`crate::par_cost::fanout_verdict`] — the SAME
/// function codegen calls (B-2026-07-29-33) — so the query cannot drift from
/// the binary. Before that extraction the gates lived in llvm-gated codegen
/// and this surface could only disclaim them (`"deferred_to_codegen"`).
///
/// When the enclosing function's AST is unavailable, or the loop's shape
/// cannot be recovered, `cost_gate` is `"unknown"` and `fanned_out` is `false`
/// rather than a guess.
///
/// ## `fanned_out` is a COMPILE-TIME fact, not a runtime one
///
/// It means codegen emitted a fan-out dispatch for this loop. It does **not**
/// promise the loop runs on multiple threads at runtime, and the gap is real
/// for nested reductions: the runtime caps fan-out depth per thread chain at
/// `KARAC_PAR_MAX_FORK_DEPTH` (default 1, `karac_par_reduce`), so when an
/// outer and an inner reduction both clear the gates, both report
/// `fanned_out: true` while only the OUTERMOST actually forks — every deeper
/// level runs sequentially inline. That cap is what keeps a recursive
/// backtracking search from nesting a parallel region per level and
/// exhausting the stack (B-2026-07-03-14).
///
/// So read this field as "the compiler decided to parallelize here", which is
/// the question the query is for. Whether a *given execution* forks depends on
/// the depth cap and the runtime's own cost gate, neither of which is a
/// compile-time property.
/// The lowering label and fan-out verdict for one loop reduction, as
/// `(lowering, fanned_out, cost_gate, reason)`.
///
/// ONE DEFINITION, TWO CALLERS — `karac query concurrency`
/// (`loop_reductions_json`) and the human `--concurrency-report`
/// (`concurrency_report::render_function`). Extracted for B-2026-08-20-8:
/// the query had been routed through the verdict twice already
/// (B-2026-07-29-29, B-2026-08-05-13) while the report kept printing the bare
/// pre-verdict label, so the two surfaces disagreed on the same file — the
/// report said `parallel_reduction` for a loop the query correctly reported as
/// `fanned_out: false`, and a reader who trusted the report went looking for a
/// performance bug in a loop that never fanned out.
///
/// Both `seq` and the `KARAC_AUTO_PAR=0` arm short-circuit BEFORE the cost
/// gates, because in each case no dispatch is emitted and a cost verdict would
/// describe a binary that does not exist.
pub(crate) fn reduction_verdict_parts(
    r: &crate::concurrency::LoopReduction,
    func: Option<&Function>,
    program: Option<&Program>,
    decision_key: &str,
) -> (&'static str, bool, &'static str, &'static str) {
    if !crate::par_cost::auto_par_enabled() {
        // B-2026-08-05-13 — same reason as the disjoint-write path:
        // `KARAC_AUTO_PAR=0` means no dispatch is emitted.
        return (
            "sequential",
            false,
            "declined_auto_par_disabled",
            "auto-par disabled by KARAC_AUTO_PAR=0",
        );
    }
    // A `seq` entry is the single-threaded push->in-place-store rewrite.
    if r.seq {
        return (
            "sequential_tabulate",
            false,
            "n/a",
            "lowered inline, single-threaded",
        );
    }
    let verdict = match func {
        Some(f) => reduction_loop_verdict(f, program, r, decision_key),
        None => LoopVerdict::FunctionUnavailable,
    };
    let (fanned_out, gate, reason) = verdict.render();
    ("parallel_fanout", fanned_out, gate, reason)
}

pub(crate) fn loop_reductions_json(
    fc: &FunctionConcurrency,
    func: Option<&Function>,
    program: Option<&Program>,
    decision_key: &str,
) -> String {
    let entries: Vec<String> = fc
        .loop_reductions
        .iter()
        .map(|r| {
            let (lowering, fanned_out, gate, reason) =
                reduction_verdict_parts(r, func, program, decision_key);
            format!(
                "{{\"statement\":{},\"loop_line\":{},\"accumulator\":{},\"op\":{},\"lowering\":{},\"collect_tabulate\":{},\"fanned_out\":{},\"cost_gate\":{},\"reason\":{}}}",
                r.stmt_index,
                r.loop_line,
                json_string(&r.accumulator),
                json_string(r.op.symbol()),
                json_string(lowering),
                r.collect_tabulate,
                fanned_out,
                json_string(gate),
                json_string(reason),
            )
        })
        .collect();
    format!("[{}]", entries.join(","))
}

/// Render a function's `disjoint_write_loops` as a JSON array — the **indexed
/// write** fan-out shape (`out[f(i)] = ...`), which is neither a statement-level
/// `parallel_group` nor a `loop_reduction`, and so was invisible in this
/// surface until the disjointness proof landed.
///
/// Field contract, again named so no field over-promises:
///
/// - `loop_var` — the candidate parallel dimension.
/// - `disjoint_writes` — did the per-iteration footprint proof discharge? True
///   means no two iterations of `loop_var` can write the same slot in any
///   listed target.
/// - `gate` — `"proven"`, or the machine tag of the obligation that failed
///   (`indirect_index`, `footprint_overlap`, `reads_written_target`, …). This
///   field is the point of the surface: "the compiler silently didn't
///   parallelize" is the failure mode a queryable decline replaces.
/// - `reason` — the same decision in prose. On a proof it names the interval,
///   e.g. ``iteration `dy` writes `out` only within [dy * (4 * dw), (dy + 1) *
///   (4 * dw))``. This field is the PROOF's prose on every entry, including one
///   the cost model then declined — see `cost_reason`.
/// - `targets` — per written collection, its `stride` and `base`, so a reader
///   can check the interval the compiler believes in against the one they meant.
///
/// - `fanned_out` — does the emitted binary dispatch this loop across the
///   worker pool? A proof is necessary but not sufficient: the same cost model
///   the reduction path uses still decides whether dispatch pays. Recognition
///   and emission are different questions, and reporting the first as the
///   second is the defect B-2026-07-29-29 was filed for.
/// - `cost_gate` — `"fanout"` when it dispatches, the declining gate's name
///   when the proof held but the cost model said no
///   (`declined_memory_bound`, `declined_below_cost_threshold`,
///   `declined_variable_k_param_bound`), and `"n/a"` when the proof itself
///   declined — there is no dispatch to gate.
/// - `cost_reason` — the COST decision in prose, the counterpart to
///   `cost_gate` exactly as `reason` is to `gate` (B-2026-08-15-8). It cannot
///   share `reason`: a loop can be proven disjoint AND cost-declined, and then
///   `reason` reports the proof that succeeded while nothing explains the
///   decline. Two loops differing only in `cost_gate` used to render identical
///   `reason` strings, so the reader had a tag and no prose — the same gap
///   B-2026-08-15-4 closed for the reduction path, where `reason` carries the
///   cost verdict's own words because that path has no proof to describe.
///
/// The verdict comes from [`crate::par_cost::fanout_verdict`], the SAME
/// function `codegen/disjoint_par.rs` calls, so the query cannot drift from the
/// binary.
///
/// ## `fanned_out` is a COMPILE-TIME fact
///
/// It means codegen emitted a fan-out dispatch. Whether a given execution
/// actually forks additionally depends on the runtime's own cost gate and the
/// per-thread fork-depth cap (`KARAC_PAR_MAX_FORK_DEPTH`) — neither a
/// compile-time property. Same reading as `loop_reductions`' field of the same
/// name.
/// Loops the author annotated `#[par_order_free]` that did not fan out, with the
/// obligation that stopped each (B-2026-08-15-19).
///
/// Sibling of [`disjoint_write_loops_json`] and rendered for the same reason:
/// the declined case is the point of the surface. Empty for a program with no
/// annotated loops, and empty for one whose annotated loops all fanned out.
pub(crate) fn declined_par_loops_json(fc: &FunctionConcurrency) -> String {
    let entries: Vec<String> = fc
        .declined_par_loops
        .iter()
        .map(|d| {
            format!(
                "{{\"statement\":{},\"loop_line\":{},\"annotated\":\"par_order_free\",\"fanned_out\":false,\"reason\":{}}}",
                d.stmt_index,
                d.loop_line,
                json_string(d.reason),
            )
        })
        .collect();
    format!("[{}]", entries.join(","))
}

pub(crate) fn disjoint_write_loops_json(
    fc: &FunctionConcurrency,
    func: Option<&Function>,
    program: Option<&Program>,
    decision_key: &str,
) -> String {
    let entries: Vec<String> = fc
        .disjoint_write_loops
        .iter()
        .map(|d| {
            let targets: Vec<String> = d
                .targets
                .iter()
                .map(|t| {
                    format!(
                        "{{\"name\":{},\"stride\":{},\"base\":{},\"writes\":{}}}",
                        json_string(&t.target),
                        json_string(&t.stride),
                        json_string(&t.base),
                        t.writes,
                    )
                })
                .collect();
            // A declined proof never reaches the cost model, so it reports
            // `n/a` rather than a gate name it did not run.
            //
            // B-2026-08-15-8 — every arm also yields the cost decision's own
            // PROSE. It cannot share `reason`, which on this path describes the
            // disjointness proof: a proven loop the cost model then declines
            // renders an entry whose `reason` reads as a success (it is one)
            // while `cost_gate` says no, and nothing says why. The two are
            // answers to different questions and both are worth having.
            let (fanned_out, cost_gate, cost_reason) = if !crate::par_cost::auto_par_enabled() {
                // B-2026-08-05-13 — `KARAC_AUTO_PAR=0` disables every auto-par
                // lowering, so no dispatch is emitted no matter what the proof
                // and cost model say. Reporting the cost verdict here would
                // describe a binary that does not exist.
                (
                    false,
                    "declined_auto_par_disabled",
                    "auto-par disabled by KARAC_AUTO_PAR=0",
                )
            } else if !d.proven() {
                (
                    false,
                    "n/a",
                    "the disjointness proof declined, so the cost model never ran — \
                     `gate` and `reason` carry the decision that stopped this loop",
                )
            } else {
                let verdict = match func {
                    Some(f) => disjoint_loop_verdict(f, program, d, decision_key),
                    None => LoopVerdict::FunctionUnavailable,
                };
                verdict.render()
            };
            format!(
                "{{\"statement\":{},\"loop_line\":{},\"loop_var\":{},\"disjoint_writes\":{},\"gate\":{},\"fanned_out\":{},\"cost_gate\":{},\"cost_reason\":{},\"targets\":[{}],\"reason\":{}}}",
                d.stmt_index,
                d.loop_line,
                json_string(&d.loop_var),
                d.proven(),
                json_string(d.tag()),
                fanned_out,
                json_string(cost_gate),
                json_string(cost_reason),
                targets.join(","),
                json_string(&d.reason),
            )
        })
        .collect();
    format!("[{}]", entries.join(","))
}

/// Locate the loop a `DisjointWriteLoop` came from and run the fan-out cost
/// gates over it — the same gates, through the same entry point, that
/// `codegen/disjoint_par.rs` applies.
///
/// Matched on the loop expression's **byte span**, not its line: a nested loop
/// written on its parent's line shares the parent's line and statement index,
/// and handing it the parent's tag is the miscompile
/// `DisjointWriteLoop::loop_span` documents. The query has no reason to be
/// looser than codegen about which loop a tag names.
fn disjoint_loop_verdict(
    func: &Function,
    program: Option<&Program>,
    d: &crate::concurrency::DisjointWriteLoop,
    decision_key: &str,
) -> LoopVerdict {
    let Some((parent, idx, loop_expr)) = find_loop_by_span(&func.body, &d.loop_span) else {
        return LoopVerdict::LoopNotFound;
    };
    let shape = match crate::par_cost::extract_loop_shape_explained(parent, idx, loop_expr) {
        Ok(s) => s,
        Err(decline) => return LoopVerdict::Unshapeable(decline),
    };
    let params: Vec<&str> = func.params.iter().filter_map(|p| p.name()).collect();
    let refs_param = expr_mentions_any_name(&shape.end_expr, &params)
        || shape
            .lo_expr
            .as_ref()
            .is_some_and(|e| expr_mentions_any_name(e, &params));
    LoopVerdict::Verdict(crate::par_cost::fanout_verdict(
        &shape.body,
        &shape.end_expr,
        shape.lo_expr.as_ref(),
        program,
        refs_param,
        // Indexed-write loops have no scalar accumulator; the type gate
        // does not apply (B-2026-07-31-14).
        true,
        Some(&shape.loop_var),
        Some(decision_key),
    ))
}

/// The outcome of asking a report entry's loop for its fan-out verdict.
///
/// B-2026-08-15-4: this used to be an `Option<FanoutVerdict>`, and `None`
/// covered THREE different facts that the report then rendered with one
/// opaque string, `cost_gate: "unknown"`:
///
/// 1. the enclosing function's AST could not be found for the decision key,
/// 2. the loop could not be found inside that AST, and
/// 3. the loop was found, but the cost model has no shape for it.
///
/// The first two are COMPILER BUGS — the report entry exists, so the analyzer
/// saw the loop, and a lookup that cannot then find it means the two keying
/// conventions have drifted (B-2026-08-14-33 was exactly this, and its harm
/// was that `unknown` sent people to restructure code that had in fact fanned
/// out). The third is a DOCUMENTED v1 LIMITATION with nothing to report and
/// nothing to fix. Collapsing them left that trap half-open: a reader could
/// not tell "file a bug" from "expected, ignore".
///
/// So `unknown` now means a compiler bug, every time it appears, and the
/// limitation gets its own tag and a reason that names the shape it wanted.
enum LoopVerdict {
    /// The gates ran; this is their answer.
    Verdict(crate::par_cost::FanoutVerdict),
    /// (1) The function's AST was unavailable — decision-key drift.
    FunctionUnavailable,
    /// (2) The loop was not found in the function's AST — lookup drift.
    LoopNotFound,
    /// (3) The loop was found; the cost model declined its shape.
    Unshapeable(crate::par_cost::ShapeDecline),
}

impl LoopVerdict {
    /// `(fanned_out, cost_gate, reason)` as the report renders them.
    ///
    /// Both compiler-bug arms keep `cost_gate: "unknown"` — a consumer
    /// alerting on "the compiler lost track of a loop" matches that one string
    /// — but their prose says WHICH lookup failed, because that is the first
    /// thing a bug report needs.
    fn render(&self) -> (bool, &'static str, &'static str) {
        match self {
            LoopVerdict::Verdict(v) => (v.is_fanout(), v.tag(), v.reason()),
            LoopVerdict::FunctionUnavailable => (
                false,
                "unknown",
                "internal: the enclosing function's AST was not found for this \
                 decision key (compiler bug — the report entry exists, so the \
                 analyzer saw this loop)",
            ),
            LoopVerdict::LoopNotFound => (
                false,
                "unknown",
                "internal: the loop was not found in the enclosing function's \
                 AST (compiler bug — the report entry exists, so the analyzer \
                 saw this loop)",
            ),
            LoopVerdict::Unshapeable(d) => (false, "declined_unshapeable_loop", d.reason()),
        }
    }
}

/// How a report entry names the loop it wants back out of the AST.
///
/// The two lookups differ ONLY in this predicate — the walk that finds a
/// candidate is identical, and keeping it in one place is the point of the
/// enum. Span is the exact form (a nested loop written on its parent's line
/// shares the parent's line); line is what `LoopReduction` carries.
enum LoopKey<'k> {
    Span(&'k Span),
    Line(usize),
}

impl LoopKey<'_> {
    fn matches(&self, e: &Expr) -> bool {
        match self {
            LoopKey::Span(s) => e.span.offset == s.offset && e.span.length == s.length,
            LoopKey::Line(l) => e.span.line == *l,
        }
    }
}

/// Whether `e` is a loop form the cost model knows how to shape.
///
/// `WhileLet` is deliberately absent: [`crate::par_cost::extract_loop_shape`]
/// has no arm for it, so returning one would only travel a little further
/// before failing. It is still DESCENDED INTO below — a plain `for` nested
/// inside a `while let` is an ordinary target.
fn is_shapeable_loop(e: &Expr) -> bool {
    matches!(
        e.kind,
        ExprKind::For { .. } | ExprKind::While { .. } | ExprKind::Loop { .. }
    )
}

/// Find the loop `key` names anywhere in `block`, with the block that
/// IMMEDIATELY encloses it and its index in that block's statements.
///
/// The returned block/index pair is not incidental — `extract_loop_shape`
/// hands it to `preceding_stmt_init` to find a `while` loop's `let mut i = 0;`
/// counter init, which is only correct if the block really is the loop's own
/// parent. So the walk returns the innermost enclosing block, never an outer
/// one it happened to start from.
///
/// B-2026-08-14-33: the two callers previously walked only `block.stmts`,
/// recursing into loop bodies alone — never `if`/`match` arms, nested blocks,
/// or a block's tail expression. A loop one level inside an `if` was invisible,
/// the lookup returned `None`, and the report degraded to
/// `fanned_out: false, cost_gate: "unknown"` for a loop that had in fact
/// fanned out. The report is the only surface a user has for whether auto-par
/// fired, so that sent people to restructure working code.
fn find_loop_in_block<'a>(
    block: &'a Block,
    key: &LoopKey<'_>,
) -> Option<(&'a Block, usize, &'a Expr)> {
    for (i, stmt) in block.stmts.iter().enumerate() {
        let sub = match &stmt.kind {
            StmtKind::Expr(e) => Some(e),
            StmtKind::Let { value, .. } => Some(value),
            _ => None,
        };
        if let Some(hit) = sub.and_then(|e| find_loop_in_expr(e, block, i, key)) {
            return Some(hit);
        }
    }
    // A tail loop has every statement in the block ahead of it, so its
    // statement index is `stmts.len()`. That is exactly what
    // `preceding_stmt_init` wants: it reads `stmts[index - 1]`, the last
    // statement, and never indexes the slot itself.
    if let Some(fe) = block.final_expr.as_deref() {
        if let Some(hit) = find_loop_in_expr(fe, block, block.stmts.len(), key) {
            return Some(hit);
        }
    }
    None
}

/// Match `expr` itself, then descend through every construct that can carry a
/// loop in value position. `parent`/`idx` describe the statement `expr` came
/// from and are only ever returned for a loop found at this level — anything
/// found inside a nested block is returned with THAT block as its parent.
fn find_loop_in_expr<'a>(
    expr: &'a Expr,
    parent: &'a Block,
    idx: usize,
    key: &LoopKey<'_>,
) -> Option<(&'a Block, usize, &'a Expr)> {
    if is_shapeable_loop(expr) && key.matches(expr) {
        return Some((parent, idx, expr));
    }
    match &expr.kind {
        ExprKind::For { body, .. }
        | ExprKind::While { body, .. }
        | ExprKind::WhileLet { body, .. }
        | ExprKind::Loop { body, .. }
        | ExprKind::LabeledBlock { body, .. } => find_loop_in_block(body, key),
        ExprKind::Block(b) | ExprKind::Seq(b) | ExprKind::Unsafe(b) | ExprKind::Comptime(b) => {
            find_loop_in_block(b, key)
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
        } => find_loop_in_block(then_block, key).or_else(|| {
            // An `else if` chain arrives here as a nested `If` expression, so
            // the same descent handles arbitrarily long chains.
            else_branch
                .as_deref()
                .and_then(|e| find_loop_in_expr(e, parent, idx, key))
        }),
        ExprKind::Match { arms, .. } => arms
            .iter()
            .find_map(|a| find_loop_in_expr(&a.body, parent, idx, key)),
        _ => None,
    }
}

/// Span-exact sibling of [`find_loop_by_line`].
fn find_loop_by_span<'a>(block: &'a Block, span: &Span) -> Option<(&'a Block, usize, &'a Expr)> {
    find_loop_in_block(block, &LoopKey::Span(span))
}

/// Find the AST of the function a concurrency decision is keyed under.
///
/// Mirrors `ConcurrencyChecker::collect_functions`' keying convention exactly:
/// a free function is keyed by its bare name, an impl method by
/// `Type.method`. Keeping the two in step matters — a mismatch here silently
/// degrades the query to `cost_gate: "unknown"` rather than failing loudly.
pub(crate) fn function_by_decision_key<'a>(
    program: &'a Program,
    key: &str,
) -> Option<&'a Function> {
    for item in &program.items {
        match item {
            crate::ast::Item::Function(f) if f.name == key => return Some(f),
            crate::ast::Item::ImplBlock(imp) => {
                let type_name = match &imp.target_type.kind {
                    crate::ast::TypeKind::Path(p) => p.segments.last().cloned(),
                    _ => None,
                };
                let Some(type_name) = type_name else { continue };
                for it in &imp.items {
                    if let crate::ast::ImplItem::Method(m) = it {
                        if format!("{type_name}.{}", m.name) == key {
                            return Some(m);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// Locate the loop this `LoopReduction` came from and run the real fan-out
/// gates over it.
///
/// Loops are matched by SOURCE LINE, not by `stmt_index`: the analyzer
/// recurses into nested blocks, so `stmt_index` is an index within the loop's
/// own enclosing block and equal indices recur across sibling and nested
/// blocks. `codegen` keys the same lookup on the `(stmt_index, loop_line)`
/// pair for exactly this reason.
fn reduction_loop_verdict(
    func: &Function,
    program: Option<&Program>,
    r: &crate::concurrency::LoopReduction,
    decision_key: &str,
) -> LoopVerdict {
    let Some((parent, idx, loop_expr)) = find_loop_by_line(&func.body, r.loop_line) else {
        return LoopVerdict::LoopNotFound;
    };
    let shape = match crate::par_cost::extract_loop_shape_explained(parent, idx, loop_expr) {
        Ok(s) => s,
        Err(decline) => return LoopVerdict::Unshapeable(decline),
    };
    // The variable-K floor only fires when the trip-count bound references a
    // parameter of the ENCLOSING function — the reusable-helper shape.
    let params: Vec<&str> = func.params.iter().filter_map(|p| p.name()).collect();
    let refs_param = expr_mentions_any_name(&shape.end_expr, &params)
        || shape
            .lo_expr
            .as_ref()
            .is_some_and(|e| expr_mentions_any_name(e, &params));
    LoopVerdict::Verdict(crate::par_cost::fanout_verdict(
        &shape.body,
        &shape.end_expr,
        shape.lo_expr.as_ref(),
        program,
        refs_param,
        // The accumulator TYPE gate (B-2026-07-31-14): codegen refuses
        // non-integer scalar accumulators (float reductions need an
        // #[fp_reassoc] opt-in that does not exist in v1), so the query
        // must decline them too. Collect entries record no type and pass.
        crate::par_cost::accumulator_type_fans_out(r.accumulator_type.as_deref()),
        Some(&shape.loop_var),
        Some(decision_key),
    ))
}

/// Depth-first search for a `for`/`while`/`loop` expression on `line`,
/// returning its enclosing block and index within it (what
/// `extract_loop_shape` needs to find a preceding `let mut k = lo;`).
fn find_loop_by_line(block: &Block, line: usize) -> Option<(&Block, usize, &Expr)> {
    find_loop_in_block(block, &LoopKey::Line(line))
}

/// Whether `expr` mentions any of `names` as a bare identifier.
fn expr_mentions_any_name(expr: &Expr, names: &[&str]) -> bool {
    let mut found = false;
    walk_expr_idents(expr, &mut |n| {
        if names.contains(&n) {
            found = true;
        }
    });
    found
}

fn walk_expr_idents(expr: &Expr, f: &mut impl FnMut(&str)) {
    match &expr.kind {
        ExprKind::Identifier(n) => f(n),
        ExprKind::Binary { left, right, .. } => {
            walk_expr_idents(left, f);
            walk_expr_idents(right, f);
        }
        ExprKind::Unary { operand, .. } => walk_expr_idents(operand, f),
        ExprKind::Call { callee, args } => {
            walk_expr_idents(callee, f);
            for a in args {
                walk_expr_idents(&a.value, f);
            }
        }
        ExprKind::MethodCall { object, args, .. } => {
            walk_expr_idents(object, f);
            for a in args {
                walk_expr_idents(&a.value, f);
            }
        }
        ExprKind::FieldAccess { object, .. } => walk_expr_idents(object, f),
        ExprKind::Index { object, index } => {
            walk_expr_idents(object, f);
            walk_expr_idents(index, f);
        }
        ExprKind::Cast { expr: inner, .. } => walk_expr_idents(inner, f),
        _ => {}
    }
}

/// Build the whole-program effect-graph JSON envelope: effect-annotated
/// nodes (one per source function) plus the directed call-graph edges.
pub(crate) fn build_effect_graph_json(
    effects: &EffectCheckResult,
    graph: &CallGraph,
    scope: &str,
    inferred_roots: &InferredRoots,
) -> String {
    let fn_entries: Vec<String> = graph
        .nodes
        .iter()
        .map(|(key, node)| {
            let (inferred_str, declared_str) = function_effects_json(effects, key, inferred_roots);
            format!(
                "{{\"function\":{},\"line\":{},\"is_test\":{},\"inferred_effects\":{},\"declared_effects\":{}}}",
                json_string(key),
                node.line,
                node.is_test,
                inferred_str,
                declared_str,
            )
        })
        .collect();

    let mut edges: Vec<String> = Vec::new();
    for (caller, callees) in &graph.forward {
        for callee in callees {
            edges.push(format!(
                "{{\"caller\":{},\"callee\":{}}}",
                json_string(caller),
                json_string(callee),
            ));
        }
    }

    format!(
        "{{\"scope\":{},\"functions\":[{}],\"calls\":[{}]}}",
        json_string(scope),
        fn_entries.join(","),
        edges.join(","),
    )
}

/// Build the whole-program concurrency JSON envelope: one entry per
/// analyzed function (in call-graph key order) with its statement count
/// and parallel bands.
pub(crate) fn build_concurrency_graph_json(
    analysis: &ConcurrencyAnalysis,
    graph: &CallGraph,
    scope: &str,
    program: Option<&Program>,
) -> String {
    let fn_entries: Vec<String> = graph
        .nodes
        .iter()
        .filter_map(|(key, node)| {
            analysis.function_decisions.get(key).map(|fc| {
                format!(
                    "{{\"function\":{},\"line\":{},\"total_statements\":{},\"statement_spans\":{},\"parallel_groups\":{},\"loop_reductions\":{},\"declined_par_loops\":{},\"disjoint_write_loops\":{},\"serialization_points\":{},\"reorder_opportunities\":{}}}",
                    json_string(key),
                    node.line,
                    fc.total_statements,
                    statement_spans_json(fc, scope),
                    parallel_groups_json(fc),
                    loop_reductions_json(
                        fc,
                        program.and_then(|p| function_by_decision_key(p, key)),
                        program,
                        key,
                    ),
                    declined_par_loops_json(fc),
                    disjoint_write_loops_json(
                        fc,
                        program.and_then(|p| function_by_decision_key(p, key)),
                        program,
                        key,
                    ),
                    serialization_points_json(fc),
                    reorder_opportunities_json(fc),
                )
            })
        })
        .collect();

    format!(
        "{{\"scope\":{},\"functions\":[{}]}}",
        json_string(scope),
        fn_entries.join(","),
    )
}

/// Whether MIR instance `instance` is a copy of source function `f`: `f`
/// itself, or `f` specialised to type arguments (`f[i64]`) or to providers
/// (`report{UserDB=Fixed}`).
fn instance_of(instance: &str, f: &str) -> bool {
    instance
        .strip_prefix(f)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['[', '{']))
}

/// `json` (an object) with the MIR auto-par verdicts on `src`'s
/// candidates as its `auto_par` member, those of `function` alone when
/// given: each loop or run of statements, whether a build runs it as
/// tasks, and why not. A program the MIR cannot lower gets an empty list
/// and an `auto_par_error`. `karac query concurrency` and
/// [`cartograph_json`] both write it, so the two stay byte-identical.
pub(crate) fn with_auto_par(json: &str, src: &str, function: Option<&str>) -> String {
    let Some(head) = json.strip_suffix('}') else {
        return json.to_string();
    };
    let off = !crate::par_cost::auto_par_enabled();
    let (entries, err) = match crate::mir::lower::auto_par_verdicts(src) {
        Ok(vs) => {
            let entries: Vec<String> = vs
                .iter()
                .filter(|v| function.is_none_or(|f| instance_of(&v.instance, f)))
                .map(|v| {
                    let kind = match v.kind {
                        crate::mir::effects::auto_par::VerdictKind::Loop => "loop",
                        _ => "statements",
                    };
                    let reason = match &v.verdict {
                        _ if off => json_string("auto-par disabled by KARAC_AUTO_PAR=0"),
                        Ok(_) => "null".to_string(),
                        Err(r) => json_string(&r.text()),
                    };
                    format!(
                        "{{\"function\":{},\"line\":{},\"kind\":\"{kind}\",\"tasks\":{},\"reason\":{reason}}}",
                        json_string(&v.instance),
                        v.span.line,
                        !off && v.verdict.is_ok(),
                    )
                })
                .collect();
            (entries, None)
        }
        Err(e) => (Vec::new(), Some(e)),
    };
    let err = err.map_or(String::new(), |e| {
        format!(
            ",\"auto_par_error\":{}",
            json_string(e.lines().next().unwrap_or(""))
        )
    });
    format!("{head},\"auto_par\":[{}]{err}}}", entries.join(","))
}

// ── Effect derivations (design.md §17 rule 5, B-2026-11-05-28) ───────────────

/// One link of a derivation chain: where, and why the effect is there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivationStep {
    pub file: String,
    pub line: usize,
    pub reason: String,
}

/// `verb(Resource)`, as a `with` clause writes the effect.
pub fn effect_display(effect: &crate::effectchecker::Effect) -> String {
    effect.to_string()
}

/// How a function the checker keys internally reads in a derivation: a
/// call through a bound or a `dyn` value is charged to a seeded key, and
/// the step names the trait method and how it was reached instead
/// (B-2026-11-16-216).
fn shown_callee(key: &str) -> String {
    if let Some(m) = key.strip_prefix("__bound_ceiling.") {
        return format!("{m} (through a bound: the trait's clause)");
    }
    if let Some(m) = key.strip_prefix("__dyn_every.") {
        return format!("{m} (through a `dyn` value with no clause)");
    }
    if let Some(rest) = key.strip_prefix("__dyn_clause[") {
        if let Some((clause, m)) = rest.split_once("].") {
            return format!("{m} (through a `dyn` value `with {clause}`)");
        }
    }
    if key == "__fn_every" {
        return "a function value (its type writes no clause)".to_string();
    }
    if let Some(clause) = key
        .strip_prefix("__fn_clause[")
        .and_then(|c| c.strip_suffix(']'))
    {
        return format!("a function value (its type `with {clause}`)");
    }
    if let Some(r) = key.strip_prefix("__providers_bind::") {
        return format!("the provider bound for {r}");
    }
    // `Connection.access#Writer` is `Connection.access` as written.
    crate::binding_rename::display_fn_names(key)
}

/// [`shown_callee`] without how the method was reached: the name a step
/// starting at the seeded key gives it, once the call into it said how.
fn trait_method_name(key: &str) -> String {
    let shown = shown_callee(key);
    match shown.split_once(" (through ") {
        Some((m, _)) => m.to_string(),
        None => shown,
    }
}

/// What an internal effect key stands for in the source: the construct
/// that performs the effect without a call to charge it to.
fn builtin_construct(key: &str) -> Option<&'static str> {
    match key {
        crate::effectchecker::HEAP_ALLOC_KEY => {
            Some("a collection literal or f-string that allocates")
        }
        crate::effectchecker::INT_OVERFLOW_KEY => Some("integer arithmetic that can overflow"),
        crate::fallible_alloc::TRY_ALLOC_EFFECT_KEY => Some("a fallible allocation"),
        // The `panics` atoms the checker keys by an internal name
        // (B-2026-11-17-16).
        "__builtin_index" => Some("an index that can be out of bounds"),
        "__builtin_unwrap" => Some("an `unwrap`"),
        "__builtin_expect" => Some("an `expect`"),
        "__builtin_div_rem" => Some("an integer `/` or `%` that can divide by zero"),
        "__builtin_refinement_assert" => Some("a refinement check"),
        crate::effectchecker::BORROW_FLAG_KEY => {
            Some("an access to a `shared` value's `mut` field that another handle may hold")
        }
        _ => None,
    }
}

/// Why `function` has `effect`: the chain of calls from `function` to the
/// function that performs it, each step at the line of its call, the last
/// at the line where the effect happens. The chain follows the origin the
/// effect checker recorded for the effect in each function's inferred set,
/// so it is the path inference took. Every step is placed in `file`, and
/// the chain ends at the first library function: a span at or past
/// `library_start` is the library's appended source, not a line of `file`
/// (B-2026-11-16-214), so the call into it says what the library function
/// has. Empty when `function` does not have `effect`.
pub fn derivation(
    effects: &EffectCheckResult,
    function: &str,
    effect: &crate::effectchecker::Effect,
    file: &str,
    library_start: Option<usize>,
) -> Vec<DerivationStep> {
    use crate::effectchecker::EffectOrigin;
    let in_library = |span: &crate::token::Span| {
        span.line == 0 || library_start.is_some_and(|n| span.offset >= n)
    };
    let mut steps: Vec<DerivationStep> = Vec::new();
    let mut at = function.to_string();
    let mut seen = std::collections::HashSet::new();
    while seen.insert(at.clone()) {
        let Some(traced) = effects
            .inferred_effects
            .get(&at)
            .and_then(|set| set.effects.iter().find(|te| te.effect == *effect))
        else {
            break;
        };
        match &traced.origin {
            EffectOrigin::Callee { span, .. } if in_library(span) => {
                // A library function calling another: the step into the
                // library already names the function the user called.
                if let Some(last) = steps.last_mut() {
                    last.reason
                        .push_str(&format!(", which has {}", effect_display(effect)));
                }
                break;
            }
            // The checker charges a construct with no call of its own to
            // an internal key; the step names the construct, not the key
            // (B-2026-11-16-215).
            EffectOrigin::Callee { fn_name, span } if builtin_construct(fn_name).is_some() => {
                let what = builtin_construct(fn_name).unwrap_or_default();
                steps.push(DerivationStep {
                    file: file.to_string(),
                    line: span.line,
                    reason: format!(
                        "{} has {} ({what})",
                        shown_callee(&at),
                        effect_display(effect)
                    ),
                });
                break;
            }
            EffectOrigin::Callee { fn_name, span } => {
                steps.push(DerivationStep {
                    file: file.to_string(),
                    line: span.line,
                    reason: format!("{} calls {}", trait_method_name(&at), shown_callee(fn_name)),
                });
                at = fn_name.clone();
            }
            EffectOrigin::Direct(span) => {
                // A function with a `with` clause is trusted for what it
                // declares: its set is the clause, not its body's.
                let declared = at.starts_with("__bound_ceiling.")
                    || at.starts_with("__dyn_clause[")
                    || at.starts_with("__fn_clause[")
                    || matches!(
                        effects.declared_effects.get(&at),
                        Some(DeclaredEffects::Explicit(set)) if set.effects.iter().any(|d| d.effect == *effect)
                    );
                let verb = if declared { "declares" } else { "has" };
                let what = format!("{verb} {}", effect_display(effect));
                match steps.last_mut() {
                    // A library function has no line of its own in `file`:
                    // the call names it.
                    Some(last) if in_library(span) => {
                        last.reason.push_str(&format!(", which {what}"));
                    }
                    _ => steps.push(DerivationStep {
                        file: file.to_string(),
                        line: span.line,
                        reason: format!("{} {what}", trait_method_name(&at)),
                    }),
                }
                break;
            }
        }
    }
    steps
}

/// One step of a recursive function's fixpoint chain: the atoms it added
/// and, for each distinct cause, the line and the callee or operation that
/// added them.
#[derive(Debug, Clone)]
pub struct FixpointStep {
    pub added: Vec<String>,
    pub causes: Vec<DerivationStep>,
}

/// Why a function in a recursive group has its set, as design.md §12
/// (Recursion and fixpoints, `karac explain`) promises: the group, and the
/// chain `∅ = φ₀ ⊊ φ₁ ⊊ … ⊊ φ_k`, each step with the callee or operation
/// that added atoms (B-2026-11-24-46). `None` for a function in no cycle.
pub fn fixpoint_chain(
    effects: &EffectCheckResult,
    function: &str,
    file: &str,
) -> Option<(Vec<String>, Vec<FixpointStep>)> {
    use crate::effectchecker::EffectOrigin;
    let chain = effects.fixpoint_chains.get(function)?;
    let steps = chain
        .steps
        .iter()
        .map(|added| {
            let mut by_cause: Vec<(usize, String, Vec<String>)> = Vec::new();
            for te in added {
                let (line, reason) = match &te.origin {
                    EffectOrigin::Callee { fn_name, span } => match builtin_construct(fn_name) {
                        Some(what) => (
                            span.line,
                            format!("{} has {what}", trait_method_name(function)),
                        ),
                        None => (
                            span.line,
                            format!(
                                "{} calls {}",
                                trait_method_name(function),
                                shown_callee(fn_name)
                            ),
                        ),
                    },
                    EffectOrigin::Direct(span) => (
                        span.line,
                        format!("{} performs it", trait_method_name(function)),
                    ),
                };
                // One line per cause, naming the atoms it added.
                let atom = effect_display(&te.effect);
                match by_cause
                    .iter_mut()
                    .find(|(l, r, _)| *l == line && *r == reason)
                {
                    Some((_, _, atoms)) => atoms.push(atom),
                    None => by_cause.push((line, reason, vec![atom])),
                }
            }
            let causes = by_cause
                .into_iter()
                .map(|(line, reason, atoms)| DerivationStep {
                    file: file.to_string(),
                    line,
                    reason: format!("{reason}, adding {}", atoms.join(", ")),
                })
                .collect();
            FixpointStep {
                added: added.iter().map(|te| effect_display(&te.effect)).collect(),
                causes,
            }
        })
        .collect();
    Some((chain.group.clone(), steps))
}

/// A derivation as the JSON array design.md §17 shows:
/// `[{"file", "line", "reason"}, ...]`.
pub fn derivation_json(steps: &[DerivationStep]) -> String {
    let items: Vec<String> = steps
        .iter()
        .map(|s| {
            format!(
                "{{\"file\":{},\"line\":{},\"reason\":{}}}",
                json_string(&s.file),
                s.line,
                json_string(&s.reason)
            )
        })
        .collect();
    format!("[{}]", items.join(","))
}

// ── Library / WASM entry point ────────────────────────────────────────────────

/// One diagnostic for the Cartographer live editor — same shape as
/// `PlaygroundDiagnostic`, surfaced so the browser studio can decorate
/// the editor with the type / effect errors the compiler found while the
/// user edits.
pub struct CartographDiagnostic {
    pub phase: &'static str,
    pub message: String,
    pub line: usize,
    pub column: usize,
    pub offset: usize,
    pub length: usize,
}

/// Result of [`cartograph_json`]: the two whole-program graph envelopes
/// (effects + concurrency, byte-identical to the CLI `query effects` /
/// `query concurrency` output) plus any diagnostics. On a fatal
/// parse/resolve error `ok` is false and the JSON strings are empty — the
/// caller keeps its last good graph and renders the diagnostics.
pub struct CartographResult {
    pub ok: bool,
    pub effects_json: String,
    pub concurrency_json: String,
    pub diagnostics: Vec<CartographDiagnostic>,
}

fn push_diag(
    out: &mut Vec<CartographDiagnostic>,
    phase: &'static str,
    message: &str,
    span: &crate::token::Span,
) {
    out.push(CartographDiagnostic {
        phase,
        message: message.to_string(),
        line: span.line,
        column: span.column,
        offset: span.offset,
        length: span.length,
    });
}

/// Whole-program effect + concurrency graph for `source`, as the two JSON
/// envelopes the CLI `query effects <file>` / `query concurrency <file>`
/// commands emit. This is the library entry point the `karac-playground`
/// WASM `cartograph` export wraps for the Cartographer browser studio.
///
/// The analysis mirrors the CLI query path: parse → desugar → resolve →
/// typecheck → lower → effect-check (with the typechecker's
/// `method_callee_types`, so effects propagating through method calls
/// resolve precisely) → concurrency. `concurrency_analyze` depends only
/// on `(program, effects)` — not on the codegen-oriented program tables
/// the CLI `Pipeline` also populates — so the graph is identical to the
/// CLI's (pinned by `tests/cli.rs::test_cartograph_json_matches_cli_query_output`).
///
/// `scope` is the logical file name stamped into the `scope` field and
/// used for the `_test.kara` test-node heuristic. Never panics: a fatal
/// parse/resolve error returns `ok:false` with diagnostics and empty
/// envelopes; typecheck/effect errors are non-fatal (the graph still
/// builds, mirroring the CLI query) and are surfaced in `diagnostics`.
pub fn cartograph_json(source: &str, scope: &str) -> CartographResult {
    let mut diagnostics = Vec::new();

    let mut parsed = crate::parse(source);
    if !parsed.errors.is_empty() {
        for e in &parsed.errors {
            push_diag(&mut diagnostics, "parse", &e.message, &e.span);
        }
        return CartographResult {
            ok: false,
            effects_json: String::new(),
            concurrency_json: String::new(),
            diagnostics,
        };
    }

    crate::desugar_program(&mut parsed.program);

    let resolved = crate::resolve(&parsed.program);
    if !resolved.errors.is_empty() {
        for e in &resolved.errors {
            push_diag(&mut diagnostics, "resolve", &e.message, &e.span);
        }
        return CartographResult {
            ok: false,
            effects_json: String::new(),
            concurrency_json: String::new(),
            diagnostics,
        };
    }

    let typed = crate::typecheck(&parsed.program, &resolved);
    for e in &typed.errors {
        push_diag(&mut diagnostics, "typecheck", &e.message, &e.span);
    }

    crate::lower(&mut parsed.program, &typed);

    // Thread the typechecker's method-callee resolution so effects that
    // propagate through method calls (`obj.m()`) surface — the same data
    // the CLI `Pipeline::effectcheck` threads; without it a method-routed
    // `reads(R)` would be invisible.
    let effects = crate::effectcheck_with_typecheck_data(
        &parsed.program,
        crate::effectchecker::PublicEffectsPolicy::default(),
        crate::manifest::ProfileConfig::default(),
        typed.method_callee_types.clone(),
        typed.call_type_subs.clone(),
    );
    for e in &effects.errors {
        push_diag(&mut diagnostics, "effect", &e.message, &e.span);
    }

    let analysis = crate::concurrency_analyze(&parsed.program, &effects);

    let is_test_file = scope.ends_with("_test.kara");
    let graph = crate::call_graph::build(&parsed.program, scope, is_test_file);

    CartographResult {
        ok: true,
        effects_json: build_effect_graph_json(&effects, &graph, scope, &InferredRoots::default()),
        concurrency_json: with_auto_par(
            &build_concurrency_graph_json(&analysis, &graph, scope, Some(&parsed.program)),
            source,
            None,
        ),
        diagnostics,
    }
}
