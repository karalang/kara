pub mod ast;
pub mod attribute_validator;
pub mod binding_rename;
pub mod binding_use;
pub mod build_cache;
pub mod call_graph;
pub mod catalog;
pub mod cfg;
pub mod chained_receiver_lint;
// CLI / REPL / multi-file driver surfaces are native-only — they reach
// `std::fs`, `std::process`, `rustyline`, and `ureq`, none of which have
// a wasm32 surface. The browser playground (tracker line 703) consumes
// only the in-process check pipeline + the MIR interpreter, so excluding these
// modules from the wasm32 build is a strict subset of what the playground
// needs — see `pub fn run_playground` at the bottom of this file.
pub mod backend;
pub mod block_consts;
#[cfg(not(target_arch = "wasm32"))]
pub mod cli;
pub mod clock;
pub mod closure_escape;
pub mod codegen_queries;
pub mod comptime;
pub mod concurrency;
pub mod concurrency_report;
pub mod const_patterns;
pub(crate) mod consume_class;
pub mod core_escape;
pub mod cost_summary;
pub mod crash_report;
pub mod d5_params;
pub mod def_path;
pub mod def_table;
pub mod default_args;
#[cfg(not(target_arch = "wasm32"))]
pub mod dep_diagnostic;
#[cfg(not(target_arch = "wasm32"))]
pub mod dep_graph;
#[cfg(not(target_arch = "wasm32"))]
pub mod dep_resolver;
pub mod desugar;
pub mod diagnostic_attrs_lint;
pub mod diagnostic_class;
#[cfg(not(target_arch = "wasm32"))]
pub mod doc;
#[cfg(not(target_arch = "wasm32"))]
pub mod doc_std;
pub mod dominator;
pub mod edit_distance;
pub mod effect_graph;
pub mod effect_render;
pub mod effectchecker;
pub mod escaping_closure_lint;
pub mod exhaustive;
pub mod fallible_alloc;
pub mod ffi_lint;
pub mod float_math;
pub mod fork_threshold_queries;
pub mod format_spec;
pub mod formatter;
#[cfg(not(target_arch = "wasm32"))]
pub mod git_fetch;
pub mod gpu_wgsl;
pub mod hasher_kind;
pub mod host_cpu;
pub mod http1;
// The HTTP client both backends run; the runtime compiles it by `#[path]`.
pub mod alias_paths;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod http_client;
pub mod http_proxy;
pub mod ident_case;
pub mod ids;
pub mod impl_dispatch;
pub mod import_alias;
pub mod index_disjoint;
pub mod inline_hints;
#[cfg(not(target_arch = "wasm32"))]
pub mod install_spec;
pub mod intern;
pub mod iter_local;
#[cfg(not(target_arch = "wasm32"))]
pub mod karac_toolchain;
pub mod layout_queries;
pub mod lexer;
pub mod lints;
pub mod lockfile;
pub mod log_calls;
pub mod logical_lint;
pub mod lowering;
pub mod manifest;
pub mod method_value_gen;
pub mod mir;
pub mod missing_must_use_lint;
pub mod missing_track_caller_lint;
pub mod node_ids;
pub mod node_res;
pub mod presize;
#[cfg(not(target_arch = "wasm32"))]
pub mod pubgrub_solve;
pub mod question_chain;
pub mod select_desugar;
pub mod self_paths;
pub mod struct_spread;
pub mod tls_conn;
pub mod trait_scope;
pub mod work_pool;
pub mod ws_frame;
// `module`, `walker`, `manifest` carry data types consumed by `resolver`
// and `typechecker`, so they stay always-on. The fs-reading entry points
// inside them (`build_program_tree_with`'s `fs::read_to_string`,
// `walker::walk_project`, `manifest::Manifest::load_from`) are cfg-gated
// on `not(target_arch = "wasm32")` at the function level — see those
// modules for the wasm32 surface.
pub mod cross_task_safe;
pub(crate) mod deferred_surface;
pub mod deque_head;
pub mod library_imports;
pub mod map_entry_lint;
pub mod module;
pub mod module_binding;
pub mod module_rename;
pub mod monomorphization;
pub mod moved_field_refill;
pub mod must_use_lint;
pub mod numeric_conv;
pub mod ownership;
pub mod ownership_oracle;
pub mod par_cost;
pub mod param_fate;
pub mod parser;
pub mod prelude;
pub mod provider_escape;
pub mod queries;
pub mod query_attributes;
pub mod rc_elide;
pub mod rc_fallback_queries;
pub mod rc_predicate;
pub mod reduce_kernel;
// Registry tarball extraction is native-only: it reaches `flate2`/`tar`/
// `std::fs` and builds on the wasm-gated `dep_graph` (`RegistryProvider`,
// `MaterializedDep`) + `registry_proxy` fetch surface. Its only consumer is
// the `karac` CLI (`crate::cli`, itself wasm-gated); the browser playground
// never fetches packages. Keeping it always-on made the wasm32 build fail
// with `unresolved import crate::dep_graph` (E0432).
#[cfg(not(target_arch = "wasm32"))]
pub mod registry_extract;
pub mod registry_proxy;
#[cfg(not(target_arch = "wasm32"))]
pub mod repl;
pub mod resolver;
pub mod result_escape;
pub mod scaffold;
pub mod simd_report;
pub mod span_visitor;
pub mod specialization_queries;
pub mod stack_grow;
pub mod style_lints;
pub mod target;
pub mod token;
pub mod ty;
pub mod typechecker;
pub mod typed_hir;
pub mod unsafe_lint;
pub mod use_classifier;
pub mod walker;

use crate::ast::Program;
use crate::concurrency::{ConcurrencyAnalysis, ConcurrencyChecker};
use crate::effectchecker::{EffectCheckResult, EffectChecker, PublicEffectsPolicy};
use crate::lexer::Lexer;
use crate::manifest::{CompileProfile, ProfileConfig};
use crate::ownership::{OwnershipCheckResult, OwnershipChecker};
use crate::parser::{ParseResult, Parser};
use crate::resolver::{ResolveResult, Resolver};
use crate::token::SpannedToken;
use crate::typechecker::{TypeCheckResult, TypeChecker};
use rustc_hash::FxHashMap;

/// Convert a byte offset into the source string into a (line, column)
/// pair suitable for diagnostic display. 1-indexed for both axes,
/// matching the rest of `karac`'s diagnostic output.
///
/// Originally lived in `cli.rs`; promoted here so codegen's debugger-
/// contract metadata emission (Phase 8 § Auto-Concurrency Codegen —
/// Debugger Contract slice 3) can record `(line, col)` for each `par {}`
/// site without depending on cli-private state.
pub fn byte_offset_to_line_col(source: &str, offset: usize) -> (usize, usize) {
    let mut line = 1usize;
    let mut col = 1usize;
    for (i, ch) in source.char_indices() {
        if i >= offset {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

/// The full stamped compiler version: `<base>-dev.<count>+g<sha>[.dirty]`,
/// e.g. `0.8.0-dev.4213+g07bf66e2a`, or `<base>+g<sha>` on a release
/// build (`KARAC_RELEASE_TAG=v<base>`, see `build.rs`). Base is
/// `CARGO_PKG_VERSION` (a human decision, moved on citable milestones
/// only); the suffix is
/// git-derived at build time by `build.rs` (`dev.unknown` on non-git
/// source builds). Valid semver (prerelease + build metadata), so
/// consumers that parse it — e.g. `build_cache`'s semver pin — keep
/// working. `karac --version` prints it, and the embedded short SHA
/// maps a user's version string directly onto bug-ledger `fix` SHAs.
pub fn karac_version_string() -> &'static str {
    concat!(env!("CARGO_PKG_VERSION"), env!("KARAC_VERSION_SUFFIX"))
}

/// Tokenize source code into a vector of spanned tokens.
pub fn tokenize(source: &str) -> Vec<SpannedToken> {
    let mut lexer = Lexer::new(source);
    let mut tokens = Vec::new();

    loop {
        let spanned = lexer.next_token();
        let is_eof = spanned.token == crate::token::Token::EOF;
        tokens.push(spanned);
        if is_eof {
            break;
        }
    }
    tokens
}

thread_local! {
    static SHARED_PARSE: std::cell::RefCell<Option<(String, std::rc::Rc<ParseResult>)>> =
        const { std::cell::RefCell::new(None) };
}

/// [`parse`] of `source`, shared with every other caller on this thread that
/// asks for the same text. The checks that only read the program's own AST
/// (the import, lint and target scans) take it from here rather than each
/// parsing the program again: five parses of the program were 15% of a
/// 4.9k-line check (B-2026-11-09-28). One entry, keyed by the whole text, so
/// an editor that checks buffer after buffer keeps only the latest.
pub fn parse_shared(source: &str) -> std::rc::Rc<ParseResult> {
    if let Some(hit) = SHARED_PARSE.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|(text, _)| text == source)
            .map(|(_, p)| p.clone())
    }) {
        return hit;
    }
    let parsed = std::rc::Rc::new(parse(source));
    SHARED_PARSE.with(|c| *c.borrow_mut() = Some((source.to_string(), parsed.clone())));
    parsed
}

/// Parse source code into an AST with error reporting.
pub fn parse(source: &str) -> ParseResult {
    let tokens = tokenize(source);
    Parser::new(tokens).with_source(source, 0).parse()
}

/// [`parse`], and `source` with every comment (doc comments included)
/// overwritten with spaces, from the same tokens: what
/// [`mir::library_prune::prune_code`] reads, so pruning does not lex the
/// program and its library a second time. `source` as it is when a token
/// does not lex cleanly.
pub fn parse_with_code_text(source: &str) -> (ParseResult, String) {
    let tokens = tokenize(source);
    let code = crate::mir::library_prune::code_text(source, &tokens);
    (Parser::new(tokens).with_source(source, 0).parse(), code)
}

/// Like [`parse`], with every span's offset moved up by `base`: text parsed
/// apart from the program it joins (a gated library module) keeps offsets of
/// its own, so a diagnostic in it can be told from one in the program
/// (B-2026-10-15-107). Lines and columns stay the text's own.
pub fn parse_at_offset(source: &str, base: usize) -> ParseResult {
    let mut tokens = tokenize(source);
    for t in &mut tokens {
        t.span.offset += base;
    }
    Parser::new(tokens).with_source(source, base).parse()
}

/// Like [`parse`], but for ITEM-ONLY contexts (module files loaded via
/// `mod`, comptime `ast.item` quotes): top-level statements are a parse
/// error instead of synthesizing a script-mode `fn main()`.
pub fn parse_items_only(source: &str) -> ParseResult {
    let tokens = tokenize(source);
    Parser::new(tokens)
        .with_source(source, 0)
        .items_only()
        .parse()
}

/// Resolve names in a parsed program.
pub fn resolve(program: &Program) -> ResolveResult {
    let resolver = Resolver::new(program);
    resolver.resolve()
}

/// [`resolve`] for the v2 pipelines (`karac check`, the MIR backends),
/// which admit a user impl of an arithmetic or bitwise operator trait
/// (B-2026-10-14-30).
pub fn resolve_v2(program: &Program) -> ResolveResult {
    Resolver::new(program)
        .with_user_operator_impls(true)
        .resolve()
}

/// Everything `karac build` does to the AST between [`parse`] and [`resolve`],
/// in the order it does it. Call this — not the three passes individually —
/// from any driver that hands a parse tree to a later phase.
///
/// The passes, and what skipping them costs:
///
///   1. [`prelude::expand_gated_stdlib_imports`] splices gated stdlib modules
///      (`import std.secret.{Secret};`, `std.web`, …) into real declarations;
///      without it the import binds to nothing and the first use errors.
///   2. [`target::filter_inactive_items`] strips items whose `#[target(...)]`
///      excludes the active target — their bodies may reference names that do
///      not exist here. The returned tombstones feed the resolver's
///      "not available on target X" diagnostic at reference sites.
///   3. [`desugar_program`] synthesizes `#[derive(Default)]` impls and trait
///      DEFAULT METHOD bodies into impls, elides argument-position
///      `impl Trait`, rewrites multi-assignment, expands `#[multiversion]`
///      and `#[proto_schema]`.
///
/// Pass 3 is the one that bites hardest, because the constructs it rewrites are
/// ordinary Kāra that later phases are built to never see. A driver that skips
/// it turns `a, b = b, a` into a resolver `unreachable!()` panic
/// (`StmtKind::MultiAssign is removed by the desugar pass before reaching this
/// phase`), and turns a trait default method or an `impl Trait` parameter into
/// `codegen: no handler for method '<m>' on variable '<v>' … this is a codegen
/// bug` — all three on source `karac build` compiles and runs correctly. That
/// is why this exists as one function: the sequence is a unit, and 103 of the
/// 109 codegen-invoking test harnesses had drifted off some part of it
/// (B-2026-08-11-34).
///
/// Returns the `#[target(...)]` tombstones and any `#[proto_schema]`
/// diagnostics. The CLI renders both; in-process callers ignore them.
pub fn prepare_for_resolve(
    program: &mut Program,
) -> (
    std::collections::HashMap<String, String>,
    Vec<crate::comptime::ComptimeError>,
) {
    crate::prelude::expand_gated_stdlib_imports(program);
    let tombstones = crate::target::filter_inactive_items(program, crate::target::active_target());
    let schema_diags = desugar_program(program);
    (tombstones, schema_diags)
}

/// Run every pre-resolve AST-rewriting pass over `program` in place.
/// Today this elides argument-position `impl Trait` into anonymous generic
/// parameters (slice 2 of the `impl Trait` epic). Drivers in `lib.rs` and
/// `cli.rs` call this between [`parse`] and [`resolve`]; the formatter
/// path deliberately skips it so `impl Trait` round-trips verbatim.
pub fn desugar_program(program: &mut Program) -> Vec<crate::comptime::ComptimeError> {
    crate::desugar::desugar_program(program);
    // Pre-resolve comptime item expansion: `#[proto_schema]` consts become the
    // message `struct` types their `.proto` text declares, spliced before name
    // resolution so the rest of the program can reference them (protobuf slice
    // 3). A no-op (cheap scan) when no such const is present. Returned
    // diagnostics let callers that surface comptime errors render them; the
    // in-process test/runtime cores ignore them (the generated types still
    // splice on the happy path), mirroring how the post-resolve comptime fold
    // pass's diagnostics are handled.
    let diags = crate::comptime::expand_proto_schemas(program);
    crate::node_ids::assign_node_ids(program);
    diags
}

/// Type-check a parsed and resolved program.
pub fn typecheck(program: &Program, resolve_result: &ResolveResult) -> TypeCheckResult {
    let checker = TypeChecker::new(program, resolve_result);
    checker.check()
}

/// Type-check a program the MIR pipeline built with the library's Kāra
/// sources appended ([`prelude::LIBRARY_SOURCES`]): a call of a library
/// type's method that those sources define is typed through its body.
pub fn typecheck_with_library_source(
    program: &Program,
    resolve_result: &ResolveResult,
) -> TypeCheckResult {
    let checker = TypeChecker::new(program, resolve_result).library_methods_from_source();
    checker.check()
}

/// [`typecheck_with_library_source`] for a program whose library
/// `mir::library_prune` cut down: `pruned` names the inherent methods left
/// out, by rendered impl target.
pub fn typecheck_with_pruned_library_source(
    program: &Program,
    resolve_result: &ResolveResult,
    pruned: std::collections::HashMap<String, std::collections::HashSet<String>>,
) -> TypeCheckResult {
    TypeChecker::new(program, resolve_result)
        .library_methods_from_source()
        .with_pruned_library_methods(pruned)
        .with_trait_scopes(crate::trait_scope::program())
        .check()
}

/// Type-check a baked stdlib module compiled as its own program
/// (`codegen::lower_stdlib_source`). Identical to [`typecheck`] except the
/// always-injected-stdlib collision-skip (#34) is disabled — a stdlib module's
/// own types match the injected copy, so the skip would make it skip itself.
pub fn typecheck_stdlib_module(
    program: &Program,
    resolve_result: &ResolveResult,
) -> TypeCheckResult {
    let checker = TypeChecker::new(program, resolve_result).compiling_stdlib();
    checker.check()
}

/// Type-check a baked stdlib module as its own program **with the injected
/// copy of that same module removed** from the prelude.
///
/// This is the VERIFICATION peer of [`typecheck_stdlib_module`], and the two
/// differ only in that env. [`typecheck_stdlib_module`] is what
/// `codegen::lower_stdlib_source` runs to populate the span-keyed side tables
/// codegen needs, and it registers the whole prelude — including a second copy
/// of the module being compiled. That duplicate is harmless to the tables (both
/// copies agree), but it makes the module's own `.errors` unusable as a
/// correctness signal: on current `main` it manufactures 10 errors across three
/// modules (`protobuf` 6 and `cli` 2 `AmbiguousMethod`, each listing two
/// IDENTICAL candidates; `pool` 2 `E_DROP_DUPLICATE_IMPL`) in modules whose
/// sources declare each item exactly once.
///
/// Excluding the self-copy yields the environment a USER program compiling the
/// same source would get — the module's own declarations own their names, every
/// other baked module is still in scope — so the resulting `.errors` mean what
/// they say. That is what makes a fail-closed gate possible; see
/// `tests/stdlib_typecheck.rs`, which asserts every lowered module is clean
/// under this entry point. B-2026-08-25-13.
///
/// `module` is the [`crate::prelude::STDLIB_SOURCES`] key, i.e. the file name
/// (`"cli.kara"`), not the module name (`"cli"`).
pub fn typecheck_stdlib_module_excluding_self(
    program: &Program,
    resolve_result: &ResolveResult,
    module: &str,
) -> TypeCheckResult {
    let checker = TypeChecker::new(program, resolve_result)
        .compiling_stdlib()
        .excluding_stdlib_self_copy(module);
    checker.check()
}

/// Type-check with CLI-driven build-wide lint level overrides
/// (slice 4b polish — `-A NAME` / `-W NAME` / `-D NAME` / `-F NAME`
/// / `-D warnings`). The CLI dispatch in `src/cli.rs` calls this
/// when any of the flags is set; in-process callers that don't need
/// CLI overrides keep using [`typecheck`]. The overrides feed into
/// the cascade fall-through via
/// [`crate::typechecker::TypeChecker::effective_lint_level`].
pub fn typecheck_with_lint_overrides(
    program: &Program,
    resolve_result: &ResolveResult,
    overrides: crate::lints::CliLintOverrides,
) -> TypeCheckResult {
    let checker = TypeChecker::new(program, resolve_result).with_cli_lint_overrides(overrides);
    checker.check()
}

/// Type-check with both CLI lint overrides and the manifest's `[profile]`-table
/// knob carrier (phase-8-stdlib-floor item 4). The carrier gates the
/// `panic_on_alloc_failure`-driven rejection passes (`E_PANICKING_ALLOC_REJECTED`,
/// `E_DERIVE_CLONE_ALLOCATES`). The `Pipeline` threads its `profile_config` here;
/// callers that need neither override keep using [`typecheck`].
pub fn typecheck_with_lint_overrides_and_profile(
    program: &Program,
    resolve_result: &ResolveResult,
    overrides: crate::lints::CliLintOverrides,
    profile_config: impl Into<crate::manifest::ProfileConfig>,
) -> TypeCheckResult {
    let checker = TypeChecker::new(program, resolve_result)
        .with_cli_lint_overrides(overrides)
        .with_profile_config(profile_config);
    checker.check()
}

/// [`typecheck_with_lint_overrides_and_profile`] over a program with the Kāra
/// library appended, typing library calls through its bodies as the MIR
/// pipeline does (`karac check`, B-2026-10-12-23).
pub fn typecheck_with_lint_overrides_profile_and_library(
    program: &Program,
    resolve_result: &ResolveResult,
    overrides: crate::lints::CliLintOverrides,
    profile_config: impl Into<crate::manifest::ProfileConfig>,
    pruned: Option<std::collections::HashMap<String, std::collections::HashSet<String>>>,
) -> TypeCheckResult {
    let mut checker = TypeChecker::new(program, resolve_result)
        .with_cli_lint_overrides(overrides)
        .with_profile_config(profile_config)
        .library_methods_from_source();
    if let Some(pruned) = pruned {
        checker = checker.with_pruned_library_methods(pruned);
    }
    checker.check()
}

/// Type-check with the manifest's `[profile]`-table knob carrier and no CLI lint
/// overrides — the form in-process callers and tests use to exercise the
/// `panic_on_alloc_failure`-gated rejection passes (items 4–5).
pub fn typecheck_with_profile_config(
    program: &Program,
    resolve_result: &ResolveResult,
    profile_config: impl Into<crate::manifest::ProfileConfig>,
) -> TypeCheckResult {
    let checker = TypeChecker::new(program, resolve_result).with_profile_config(profile_config);
    checker.check()
}

/// Rewrite operator expressions into trait-method calls in place.
/// Runs after typecheck (uses inferred operand types) and before
/// effectcheck / ownership / interpret / codegen.
pub fn lower(program: &mut Program, tc: &TypeCheckResult) {
    crate::lowering::lower_program(program, tc);
    crate::node_ids::assign_node_ids(program);
}

/// Evaluate every `comptime { ... }` block at compile time and splice the
/// folded constant in place. Runs after [`lower`] so the comptime evaluator
/// sees the same lowered tree the interpreter / codegen will, and so
/// downstream phases see plain constants. Returns the comptime diagnostics
/// (empty on success). Substrate 1 of the comptime feature — see
/// [`crate::comptime`].
pub fn comptime_eval(
    program: &mut Program,
    tc: &TypeCheckResult,
) -> Vec<crate::comptime::ComptimeError> {
    let diags = crate::comptime::evaluate(program, tc);
    crate::node_ids::assign_node_ids(program);
    diags
}

/// Check effects in a parsed program (default policy: `Declared`).
pub fn effectcheck(program: &Program) -> EffectCheckResult {
    let checker = EffectChecker::new(program);
    checker.check()
}

/// Check effects with an explicit [`crate::manifest::ProfileConfig`] — the
/// carrier of the active profile plus its `[profile]`-table knobs (e.g.
/// `panic = "unwind" | "abort"`). Needed by the C-unwind gate
/// (`E_EXTERN_C_UNWIND_REQUIRES_UNWIND_PROFILE`), which is only lifted under an
/// explicit `panic = "unwind"`.
pub fn effectcheck_with_profile_config(
    program: &Program,
    profile_config: impl Into<crate::manifest::ProfileConfig>,
) -> EffectCheckResult {
    let checker = EffectChecker::new(program).with_profile_config(profile_config.into());
    checker.check()
}

/// Check effects in a parsed program with an explicit public-effects policy.
/// See `effectchecker::PublicEffectsPolicy`.
pub fn effectcheck_with_policy(
    program: &Program,
    policy: PublicEffectsPolicy,
) -> EffectCheckResult {
    let checker = EffectChecker::new_with_policy(program, policy);
    checker.check()
}

/// Check effects in a parsed program with an explicit policy and compile profile.
/// The profile gates which effects are legal at `extern` declaration sites.
pub fn effectcheck_with_profile(
    program: &Program,
    policy: PublicEffectsPolicy,
    profile: CompileProfile,
) -> EffectCheckResult {
    let checker = EffectChecker::new_with_policy_and_profile(program, policy, profile);
    checker.check()
}

/// Check effects with the typechecker's method-callee resolution table threaded
/// in. Required for method-call-site analyses (`with E` unification, Fn-slot
/// subtyping, function-reference arg propagation through polymorphic methods)
/// to resolve to the precise `Type.method` instead of an over-approximation
/// over every method with a matching name. Pass the result of `typecheck`
/// (specifically `tc.method_callee_types`) before `lower`.
pub fn effectcheck_with_method_types(
    program: &Program,
    policy: PublicEffectsPolicy,
    profile: CompileProfile,
    method_callee_types: FxHashMap<crate::resolver::SpanKey, String>,
) -> EffectCheckResult {
    let checker = EffectChecker::new_with_policy_and_profile(program, policy, profile)
        .with_method_callee_types(method_callee_types);
    checker.check()
}

/// Check effects with both the method-callee resolution table and the per-call
/// type-parameter substitutions from the typechecker (Round 10.3 step 7).
/// Required for E0404 diagnostics on compound polymorphic calls to render the
/// callee's monomorphized signature.
pub fn effectcheck_with_typecheck_data(
    program: &Program,
    policy: PublicEffectsPolicy,
    profile_config: impl Into<ProfileConfig>,
    method_callee_types: FxHashMap<crate::resolver::SpanKey, String>,
    call_type_subs: rustc_hash::FxHashMap<
        crate::resolver::SpanKey,
        rustc_hash::FxHashMap<String, String>,
    >,
) -> EffectCheckResult {
    // Accepts a bare `CompileProfile` (via `From`) or the full `ProfileConfig`
    // knob carrier — the `Pipeline` threads the latter from the manifest's
    // parsed `[profile]` table.
    let checker = EffectChecker::new_with_policy_and_config(program, policy, profile_config.into())
        .with_method_callee_types(method_callee_types)
        .with_call_type_subs(call_type_subs);
    checker.check()
}

/// [`effectcheck_with_typecheck_data`] plus the tables that charge a call
/// through a generic bound to the instance it is made at (B-2026-10-15-21):
/// the typechecker's `node_call_subs` and the expressions it typed by a type
/// parameter ([`typeparam_value_nodes`]).
/// Without them such a call is charged every impl of the method.
/// `user_operator_calls` names the program impl each operator the lowering
/// leaves in place calls (`v * 2.0` on `impl Mul[f64] for V`), which is
/// charged that impl's effects (B-2026-10-29-51).
#[allow(clippy::too_many_arguments)]
pub fn effectcheck_with_typecheck_tables(
    program: &Program,
    policy: PublicEffectsPolicy,
    profile_config: impl Into<ProfileConfig>,
    method_callee_types: FxHashMap<crate::resolver::SpanKey, String>,
    call_type_subs: rustc_hash::FxHashMap<
        crate::resolver::SpanKey,
        rustc_hash::FxHashMap<String, String>,
    >,
    node_call_subs: rustc_hash::FxHashMap<
        crate::ids::NodeId,
        rustc_hash::FxHashMap<String, crate::typechecker::Type>,
    >,
    typeparam_nodes: rustc_hash::FxHashMap<crate::ids::NodeId, String>,
    user_operator_calls: rustc_hash::FxHashMap<crate::resolver::SpanKey, String>,
    dyn_tables: effectchecker::DynTables,
    node_type_facts: effectchecker::NodeTypeFacts,
) -> EffectCheckResult {
    let checker = EffectChecker::new_with_policy_and_config(program, policy, profile_config.into())
        .with_method_callee_types(method_callee_types)
        .with_call_type_subs(call_type_subs)
        .with_bound_dispatch_tables(node_call_subs, typeparam_nodes)
        .with_user_operator_calls(user_operator_calls)
        .with_dyn_tables(dyn_tables)
        .with_node_type_facts(node_type_facts);
    checker.check()
}

/// What the effect checker reads from the typechecker about `dyn` values
/// (design.md § `dyn Trait`, Effects): each coercion, with the concrete
/// type's name (`Circle` for a `Circle` or a `ref Circle`; none for a type
/// with no plain name, which the checker reads as any impl) and the target's
/// `with` clause; and each expression typed as a `dyn` value, or a view of
/// one, whose type writes a clause.
pub fn dyn_tables(typed: &crate::typechecker::TypeCheckResult) -> effectchecker::DynTables {
    use crate::typechecker::Type;
    fn peel(mut ty: &Type) -> &Type {
        while let Type::Ref(inner) | Type::MutRef(inner) = ty {
            ty = inner;
        }
        ty
    }
    fn last(name: &str) -> String {
        name.rsplit('.').next().unwrap_or(name).to_string()
    }
    let coercions = typed
        .node_dyn_coercions
        .iter()
        .filter_map(|(&node, (concrete, target))| {
            let Type::Dyn {
                trait_name, clause, ..
            } = peel(target)
            else {
                return None;
            };
            let concrete = match peel(concrete) {
                Type::Named { name, .. } | Type::Shared(name) => Some(last(name)),
                _ => None,
            };
            Some((
                node,
                effectchecker::DynCoercion {
                    trait_name: last(trait_name),
                    concrete,
                    clause: clause.0.clone(),
                },
            ))
        })
        .collect();
    let clauses = typed
        .node_types
        .iter()
        .filter_map(|(&node, (ty, _))| match peel(ty) {
            Type::Dyn {
                trait_name,
                clause: crate::typechecker::types::DynClause(Some(list)),
                ..
            } => Some((
                node,
                effectchecker::DynValue {
                    trait_name: last(trait_name),
                    clause: list.clone(),
                },
            )),
            _ => None,
        })
        .collect();
    let unclaused = typed
        .node_types
        .iter()
        .filter_map(|(&node, (ty, _))| match peel(ty) {
            Type::Dyn {
                trait_name,
                clause: crate::typechecker::types::DynClause(None),
                ..
            } => Some((node, last(trait_name))),
            _ => None,
        })
        .collect();
    effectchecker::DynTables {
        coercions,
        clauses,
        unclaused,
    }
}

/// The expressions the typechecker typed by a type parameter, or by a `ref` /
/// `mut ref` to one, keyed by `NodeId` and naming the parameter: the
/// receivers through which a call dispatches on a bound (B-2026-10-15-21).
pub fn typeparam_value_nodes(
    typed: &crate::typechecker::TypeCheckResult,
) -> rustc_hash::FxHashMap<crate::ids::NodeId, String> {
    use crate::typechecker::Type;
    typed
        .node_types
        .iter()
        .filter_map(|(&node, (ty, _))| {
            let mut ty = ty;
            while let Type::Ref(inner) | Type::MutRef(inner) = ty {
                ty = inner;
            }
            match ty {
                Type::TypeParam(name) => Some((node, name.clone())),
                _ => None,
            }
        })
        .collect()
}

/// The expressions the typechecker typed as a primitive integer, and those
/// typed as a heap collection, each seen through `ref` / `mut ref`, by
/// `NodeId`. Integer arithmetic is a `panics` atom in checked mode
/// (design.md §12), and an operator the lowering does not rewrite into a
/// call (`x += 1`) is recognised by its operand's type (B-2026-11-04-29); a
/// bare `[1, 2]` allocates when it is typed `Vec[i64]` (B-2026-11-04-28).
/// Whether cloning a value of `ty` builds a heap value the language
/// allocates (B-2026-11-25-51): a `String`, a collection or a `Box` copies
/// its buffer, and an `Option`, `Result`, tuple, array or derived-`Clone`
/// struct or enum clones its parts. A reference, a counted handle (`Rc`,
/// `Arc`, `shared`) and a type parameter do not: the parameter's clone is
/// the instance's, charged through its bound. A program `Clone` impl with
/// a body is inferred from that body. `memo` holds each named type's
/// answer, `false` while it is being asked, so a recursive type ends.
fn clone_allocates(
    ty: &crate::typechecker::Type,
    typed: &crate::typechecker::TypeCheckResult,
    memo: &mut FxHashMap<String, bool>,
) -> bool {
    use crate::typechecker::Type;
    match ty {
        // `Type::Str` is the owned `String`.
        Type::Str => true,
        Type::Tuple(parts) => parts.iter().any(|t| clone_allocates(t, typed, memo)),
        Type::Array { element, .. } => clone_allocates(element, typed, memo),
        Type::Named { name, args } => {
            match name.as_str() {
                "String" | "Vec" | "Map" | "Set" | "SortedMap" | "SortedSet" | "VecDeque"
                | "Box" => return true,
                "Option" | "Result" => {
                    return args.iter().any(|t| clone_allocates(t, typed, memo));
                }
                _ => {}
            }
            let key = format!("{ty:?}");
            if let Some(&known) = memo.get(&key) {
                return known;
            }
            memo.insert(key.clone(), false);
            let subst = |generics: &[String], t: &Type| -> Type {
                match t {
                    Type::TypeParam(p) => generics
                        .iter()
                        .position(|g| g == p)
                        .and_then(|i| args.get(i))
                        .cloned()
                        .unwrap_or_else(|| t.clone()),
                    _ => t.clone(),
                }
            };
            let answer = if let Some(info) = typed.struct_info.get(name) {
                !info.is_shared
                    && info.derived_traits.contains("Clone")
                    && info.fields.iter().any(|(_, t, _)| {
                        clone_allocates(&subst(&info.generic_params, t), typed, memo)
                    })
            } else if let Some(info) = typed.enum_info.get(name) {
                use crate::typechecker::VariantTypeInfo as V;
                !info.is_shared
                    && info.derived_traits.contains("Clone")
                    && info.variants.iter().any(|(_, v)| match v {
                        V::Unit => false,
                        V::Tuple(ts) => ts
                            .iter()
                            .any(|t| clone_allocates(&subst(&info.generic_params, t), typed, memo)),
                        V::Struct(fs) => fs.iter().any(|(_, t)| {
                            clone_allocates(&subst(&info.generic_params, t), typed, memo)
                        }),
                    })
            } else {
                false
            };
            memo.insert(key, answer);
            answer
        }
        _ => false,
    }
}

/// Whether `ty` leaves its clone to an instance the walk cannot see: a type
/// parameter, an unsolved variable or a `dyn` or opaque value.
fn clone_type_is_open(ty: &crate::typechecker::Type) -> bool {
    use crate::typechecker::Type;
    match ty {
        Type::TypeParam(_)
        | Type::TypeVar(_)
        | Type::Existential { .. }
        | Type::Dyn { .. }
        | Type::AssocProjection { .. } => true,
        Type::Tuple(parts) => parts.iter().any(clone_type_is_open),
        Type::Array { element, .. } => clone_type_is_open(element),
        Type::Named { args, .. } => args.iter().any(clone_type_is_open),
        Type::Ref(inner) | Type::MutRef(inner) => clone_type_is_open(inner),
        _ => false,
    }
}

/// Whether a value of `ty` holds no channel end, pipe or other handle: a
/// number, text, or a standard collection of them ([`effectchecker::NodeTypeFacts::plain`]).
fn type_is_plain(ty: &crate::typechecker::Type) -> bool {
    use crate::typechecker::Type;
    match ty {
        Type::Int(_)
        | Type::UInt(_)
        | Type::Float(_)
        | Type::Bool
        | Type::Char
        | Type::Str
        | Type::Unit
        | Type::Never => true,
        Type::Tuple(items) => items.iter().all(type_is_plain),
        Type::Array { element, .. }
        | Type::Vector { element, .. }
        | Type::Slice { element, .. } => type_is_plain(element),
        Type::Ref(inner) | Type::MutRef(inner) => type_is_plain(inner),
        Type::Named { name, args } => match name.as_str() {
            "String" => true,
            "Vec" | "VecDeque" | "Option" | "Result" | "Map" | "Set" | "SortedMap"
            | "SortedSet" | "Box" => args.iter().all(type_is_plain),
            _ => false,
        },
        _ => false,
    }
}

pub fn node_type_facts(
    typed: &crate::typechecker::TypeCheckResult,
) -> effectchecker::NodeTypeFacts {
    use crate::typechecker::Type;
    let mut facts = effectchecker::NodeTypeFacts {
        ufcs_calls: typed.ufcs_calls.clone(),
        operator_calls: typed.node_operator_calls.clone(),
        raw_ptr_calls: typed
            .pointer_method_receiver_pointees
            .keys()
            .copied()
            .collect(),
        ..Default::default()
    };
    if !typed.default_copy_spans.is_empty() {
        facts.default_copy_spans = typed.default_copy_spans.clone();
        facts.copy_method_callees = typed.node_method_callees.clone();
    }
    // What a built-in operation runs on the values an expression holds
    // (B-2026-11-23-15), once per distinct type.
    // The type itself too, for a library method's bounds on it
    // (B-2026-11-23-17).
    let elem_index = effectchecker::ElemImplIndex::new(typed);
    if elem_index.has_program_impls() {
        type Interned = (
            std::sync::Arc<Type>,
            Option<std::sync::Arc<effectchecker::TypeImpls>>,
        );
        let mut by_type: FxHashMap<String, Interned> = FxHashMap::default();
        for (&node, (ty, _)) in &typed.node_types {
            if !elem_index.touches(ty) {
                continue;
            }
            let (shared, impls) = by_type.entry(format!("{ty:?}")).or_insert_with(|| {
                (
                    std::sync::Arc::new(ty.clone()),
                    elem_index.of(ty).map(std::sync::Arc::new),
                )
            });
            facts.node_types.insert(node, shared.clone());
            if let Some(impls) = impls {
                facts.elem_impls.insert(node, impls.clone());
            }
        }
        facts.witness_types = typed.impl_trait_witness_types.clone();
    }
    facts.elem_index = std::sync::Arc::new(elem_index);
    // A `for` over a channel receiver charges its `next` with or without a
    // program impl (B-2026-12-02-227).
    for (&node, (ty, _)) in &typed.node_types {
        let mut t = ty;
        while let Type::Ref(inner) | Type::MutRef(inner) = t {
            t = inner;
        }
        if let Type::Named { name, .. } = t {
            if effectchecker::effectful_library_iteration(name).is_some() {
                facts
                    .node_types
                    .entry(node)
                    .or_insert_with(|| std::sync::Arc::new(ty.clone()));
            }
        }
    }
    let mut drops = DropReach::new(typed);
    // A pattern binding that takes its part by value has its type here,
    // not in `node_types` (B-2026-11-17-100).
    for (&node, ty) in &typed.by_value_bindings {
        if typed.node_types.contains_key(&node) {
            continue;
        }
        let owned = drops.of(ty);
        if !owned.is_empty() {
            facts.drops.insert(node, owned);
        }
    }
    let mut clone_memo: FxHashMap<String, bool> = FxHashMap::default();
    for (&node, (ty, _)) in &typed.node_types {
        let owned = drops.of(ty);
        if !owned.is_empty() {
            facts.drops.insert(node, owned);
        }
        let mut peeled = ty;
        while let Type::Ref(inner) | Type::MutRef(inner) = peeled {
            peeled = inner;
        }
        if clone_allocates(peeled, typed, &mut clone_memo) {
            facts.clone_allocs.insert(node);
        } else if !clone_type_is_open(peeled) {
            facts.clone_free.insert(node);
        }
        if let Type::Named { name, args } = peeled {
            if name == "Option" {
                if let [Type::Ref(inner) | Type::MutRef(inner)] = args.as_slice() {
                    if clone_allocates(inner, typed, &mut clone_memo) {
                        facts.cloned_allocs.insert(node);
                    }
                }
            }
        }
        if type_is_plain(ty) {
            facts.plain.insert(node);
        }
        let mut ty = ty;
        while let Type::Ref(inner) | Type::MutRef(inner) = ty {
            ty = inner;
        }
        match ty {
            Type::Int(_) | Type::UInt(_) => {
                facts.ints.insert(node);
            }
            Type::Named { name, .. }
                if matches!(
                    name.as_str(),
                    "Vec" | "Map" | "Set" | "SortedMap" | "SortedSet" | "VecDeque"
                ) =>
            {
                facts.heap.insert(node);
            }
            Type::Named { name, args }
                if matches!(name.as_str(), "BufReader" | "BufWriter")
                    && matches!(
                        args.as_slice(),
                        [Type::Named { name, .. }] if name == "TcpStream" || name == "TlsStream"
                    ) =>
            {
                facts.net_buffers.insert(node);
            }
            // A buffer over a child's pipe (B-2026-11-27-76).
            Type::Named { name, args }
                if matches!(
                    (name.as_str(), args.as_slice()),
                    ("BufReader", [Type::Named { name: p, .. }])
                        if p == "ChildStdout" || p == "ChildStderr"
                ) || matches!(
                    (name.as_str(), args.as_slice()),
                    ("BufWriter", [Type::Named { name: p, .. }]) if p == "ChildStdin"
                ) =>
            {
                facts.pipe_buffers.insert(node);
            }
            _ => {}
        }
    }
    let names: Vec<String> = typed
        .struct_info
        .keys()
        .chain(typed.enum_info.keys())
        .cloned()
        .collect();
    for name in names {
        let owned = drops.of_name(&name);
        if !owned.is_empty() {
            facts.drops_by_type.insert(name, owned);
        }
    }
    // A `shared` struct's `mut` fields of a type neither `Copy` nor counted
    // carry a borrow flag (core semantics §6.2, `mir::flags::takes_flag`),
    // and an access to one may panic (B-2026-11-19-21). A field typed by a
    // parameter is flagged at some instances, so it counts.
    let none = std::collections::HashSet::new();
    for (name, info) in &typed.struct_info {
        if !info.is_shared {
            continue;
        }
        let fields: rustc_hash::FxHashSet<String> = info
            .fields
            .iter()
            .filter(|(f, t, _)| {
                info.mut_fields.contains(f)
                    && !crate::ownership::is_copy_type_in_scope(t, typed, &none)
            })
            .map(|(f, _, _)| f.clone())
            .collect();
        if !fields.is_empty() {
            facts.flagged_fields.insert(name.clone(), fields);
        }
    }
    if !facts.flagged_fields.is_empty() {
        for (&node, (ty, _)) in &typed.node_types {
            let mut ty = ty;
            while let Type::Ref(inner) | Type::MutRef(inner) = ty {
                ty = inner;
            }
            if let Type::Shared(name) | Type::Named { name, .. } = ty {
                if facts.flagged_fields.contains_key(name) {
                    facts.flag_objects.insert(node, name.clone());
                }
            }
        }
    }
    // A struct with a field of function type: a call through the field has
    // the effects its declared type writes (B-2026-11-19-38).
    fn holds_fn(t: &Type) -> bool {
        match t {
            Type::Function { .. } | Type::OnceFunction { .. } => true,
            Type::Named { args, .. } => args.iter().any(holds_fn),
            Type::Tuple(ts) => ts.iter().any(holds_fn),
            Type::Array { element, .. }
            | Type::Vector { element, .. }
            | Type::Slice { element, .. } => holds_fn(element),
            Type::Ref(i) | Type::MutRef(i) | Type::Rc(i) | Type::Arc(i) => holds_fn(i),
            _ => false,
        }
    }
    let fn_structs: rustc_hash::FxHashSet<&str> = typed
        .struct_info
        .iter()
        .filter(|(_, info)| info.fields.iter().any(|(_, t, _)| holds_fn(t)))
        .map(|(n, _)| n.as_str())
        .collect();
    if !fn_structs.is_empty() {
        for (&node, (ty, _)) in &typed.node_types {
            let mut ty = ty;
            while let Type::Ref(inner) | Type::MutRef(inner) = ty {
                ty = inner;
            }
            if let Type::Shared(name) | Type::Named { name, .. } = ty {
                if fn_structs.contains(name.as_str()) {
                    let last = name.rsplit('.').next().unwrap_or(name);
                    facts.fn_field_objects.insert(node, last.to_string());
                }
            }
        }
    }
    facts
}

/// The types with a `Drop` impl whose `drop` runs when a value of a given
/// type drops: its own, its fields' and variants' and its type arguments',
/// never through a reference, a function or a type parameter
/// (B-2026-11-17-13).
struct DropReach<'t> {
    typed: &'t crate::typechecker::TypeCheckResult,
    with_drop: rustc_hash::FxHashSet<&'t str>,
    by_name: FxHashMap<String, Vec<String>>,
    in_progress: rustc_hash::FxHashSet<String>,
}

impl<'t> DropReach<'t> {
    fn new(typed: &'t crate::typechecker::TypeCheckResult) -> Self {
        let with_drop = typed
            .trait_impls
            .iter()
            .filter(|(t, _)| t == "Drop")
            .map(|(_, target)| target.as_str())
            .collect();
        DropReach {
            typed,
            with_drop,
            by_name: FxHashMap::default(),
            in_progress: rustc_hash::FxHashSet::default(),
        }
    }

    fn of(&mut self, ty: &crate::typechecker::Type) -> Vec<String> {
        let mut out = Vec::new();
        if !self.with_drop.is_empty() {
            self.collect(ty, &mut out);
            out.sort();
            out.dedup();
        }
        out
    }

    fn of_name(&mut self, name: &str) -> Vec<String> {
        if self.with_drop.is_empty() {
            return Vec::new();
        }
        if let Some(done) = self.by_name.get(name) {
            return done.clone();
        }
        if !self.in_progress.insert(name.to_string()) {
            return Vec::new();
        }
        let mut out = Vec::new();
        if self.with_drop.contains(name) {
            out.push(name.to_string());
        }
        let typed = self.typed;
        if let Some(info) = typed.struct_info.get(name) {
            for (_, t, _) in &info.fields {
                self.collect(t, &mut out);
            }
        }
        if let Some(info) = typed.enum_info.get(name) {
            for (_, v) in &info.variants {
                match v {
                    crate::typechecker::VariantTypeInfo::Unit => {}
                    crate::typechecker::VariantTypeInfo::Tuple(ts) => {
                        for t in ts {
                            self.collect(t, &mut out);
                        }
                    }
                    crate::typechecker::VariantTypeInfo::Struct(fs) => {
                        for (_, t) in fs {
                            self.collect(t, &mut out);
                        }
                    }
                }
            }
        }
        out.sort();
        out.dedup();
        self.in_progress.remove(name);
        self.by_name.insert(name.to_string(), out.clone());
        out
    }

    fn collect(&mut self, ty: &crate::typechecker::Type, out: &mut Vec<String>) {
        use crate::typechecker::Type;
        match ty {
            Type::Named { name, args } => {
                out.extend(self.of_name(name));
                for a in args {
                    self.collect(a, out);
                }
            }
            Type::Shared(name) => out.extend(self.of_name(name)),
            Type::Tuple(ts) => {
                for t in ts {
                    self.collect(t, out);
                }
            }
            Type::Array { element, .. } | Type::Rc(element) | Type::Arc(element) => {
                self.collect(element, out)
            }
            _ => {}
        }
    }
}

/// Analyze concurrency opportunities in a parsed program.
///
/// Convenience wrapper over [`concurrency_analyze_typed`] with no type info —
/// method-call network fan-out (A2b-2 Phase 2 Slice 2) is disabled (fail-closed,
/// since it needs receiver types). The full CLI pipeline calls the `_typed`
/// form; most tests use this one.
pub fn concurrency_analyze(program: &Program, effects: &EffectCheckResult) -> ConcurrencyAnalysis {
    concurrency_analyze_typed(program, effects, None)
}

/// Like [`concurrency_analyze`] but with the typecheck result, whose
/// `method_callee_types` (receiver type name per method-call span) drives the
/// method-receiver classification for A2b-2 Phase 2 Slice 2. Pass `Some(&tc)`
/// from the full pipeline; `None` disables method-call fan-out.
pub fn concurrency_analyze_typed(
    program: &Program,
    effects: &EffectCheckResult,
    types: Option<&TypeCheckResult>,
) -> ConcurrencyAnalysis {
    let checker = ConcurrencyChecker::new(program, effects, types);
    checker.analyze()
}

/// Check ownership and move semantics.
pub fn ownershipcheck(
    program: &Program,
    typecheck_result: &TypeCheckResult,
) -> OwnershipCheckResult {
    let checker = OwnershipChecker::new(program, typecheck_result);
    checker.check()
}

/// Check ownership with the manifest's `[profile]`-table knob carrier
/// (phase-8-stdlib-floor item 6). Under `panic_on_alloc_failure = false`, every
/// auto-RC fallback site becomes a hard
/// `E_RC_FALLBACK_ALLOCATES_UNDER_FALLIBLE_PROFILE` error. The `Pipeline` threads
/// its `profile_config` here; in-process callers that don't need it keep using
/// [`ownershipcheck`].
pub fn ownershipcheck_with_profile_config(
    program: &Program,
    typecheck_result: &TypeCheckResult,
    profile_config: impl Into<crate::manifest::ProfileConfig>,
) -> OwnershipCheckResult {
    let checker =
        OwnershipChecker::new(program, typecheck_result).with_profile_config(profile_config);
    checker.check()
}

/// Run the formal RC predicate pipeline (use classifier → CFG →
/// dominator tree → predicate) over every function in `program`.
/// Returns `function_key → binding → witness`, mirroring the shape
/// of `OwnershipCheckResult::rc_values`. Round 12.10 parity scaffold.
///
/// This driver does NOT replace `ownershipcheck`'s live diagnostics —
/// it only catches the trigger-1 (branch-divergent re-use after
/// consume) flavor today. Closure-capture (trigger 2) and container-store
/// (trigger 3) classification stay in `OwnershipChecker` until later
/// rounds wire them into the use classifier.
pub fn predicate_rc_candidates(
    program: &Program,
    typecheck_result: &TypeCheckResult,
) -> std::collections::HashMap<String, std::collections::HashMap<String, rc_predicate::RcWitness>> {
    rc_predicate::predicate_rc_candidates_for_program(program, typecheck_result)
}

/// Round 12.15: companion driver for direct use-after-move. Returns
/// the witnesses where a Consume site of a binding strictly precedes
/// another use (same-block source order or cross-block dominance) —
/// the error case the formal RC predicate explicitly excludes. Same
/// shape as `predicate_rc_candidates`; consumed by the parity matrix
/// in `tests/rc_predicate_parity.rs` and the eventual in-place
/// integration into `OwnershipChecker::check_function_body`.
pub fn predicate_uam_candidates(
    program: &Program,
    typecheck_result: &TypeCheckResult,
) -> std::collections::HashMap<String, std::collections::HashMap<String, rc_predicate::UamWitness>>
{
    rc_predicate::predicate_uam_candidates_for_program(program, typecheck_result)
}

/// Check for closures that capture a provider-rooted resource and escape
/// their `with_provider` / `providers { }` scope. See design.md §
/// Provider-Rooted Resources and `src/provider_escape.rs` for scope.
///
/// When `types` is `Some`, instance-method calls are resolved against
/// the typechecker's `expr_types` map; pass `None` when typecheck info
/// is unavailable (the checker still catches every other escape path).
pub fn provider_escape_check(
    program: &Program,
    types: Option<&TypeCheckResult>,
) -> Vec<provider_escape::EscapeError> {
    provider_escape::check_provider_escape(program, types)
}

// ── Browser playground entry point ──────────────────────────────────
//
// Tracker line 703 — `play.kara-lang.org`. Single source string in,
// structured envelope out: captured stdout + compile / runtime
// diagnostics + an overall `ok` flag. The wasm-bindgen wrapper in the
// `playground/` workspace member serializes this verbatim to JS-side
// JSON. Native unit tests pin the contract independent of any wasm
// machinery so the entrypoint stays observable in plain `cargo test`.

/// Single normalized diagnostic emitted by any compiler phase or by the
/// interpreter. `phase` is one of `"parse"`, `"resolve"`, `"typecheck"`,
/// `"effect"`, `"ownership"`, `"runtime"` — the playground UI keys severity /
/// color off this field. Span fields are 1-indexed line/column matching the
/// rest of `karac`'s diagnostic surface plus the raw byte offset/length so
/// the editor can move the cursor with no recomputation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaygroundDiagnostic {
    pub phase: &'static str,
    /// `error`, `warning` or `note`, as `karac check --output=json` labels it.
    pub severity: &'static str,
    pub message: String,
    /// The catalogue code (`E0500`), as `karac check --output=json` gives it
    /// and `karac explain` takes it; `None` where the producing path carries
    /// none (B-2026-11-07-46).
    pub code: Option<String>,
    /// The `help:` lines `karac check` prints under the message, the JSON's
    /// `hints[].description`, in order.
    pub help: Vec<String>,
    pub line: usize,
    pub column: usize,
    pub offset: usize,
    pub length: usize,
    /// Machine-applicable edits that resolve this diagnostic, in the same
    /// form `karac fix` applies.
    ///
    /// Empty for a diagnostic with no fix — most of them. A non-empty vector
    /// is the WHOLE fix: multi-edit migrations (a rename touching use sites,
    /// the `sync struct` migration's keyword insert plus per-field `Mutex[T]`
    /// wraps) arrive as several entries that must be applied together, which
    /// is why this is a `Vec` rather than an `Option`. Applying a subset can
    /// leave a half-renamed program behind.
    pub fixes: Vec<SourceFix>,
}

/// One machine-applicable edit: replace `length` bytes at `offset` with
/// `replacement`.
///
/// Byte offsets into the analyzed source, matching `PlaygroundDiagnostic`'s
/// `offset`/`length`, so a caller with a line index can convert without
/// re-deriving positions. `karac fix` sorts by descending offset before
/// applying so earlier edits do not invalidate later ones; a caller applying
/// several must do the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFix {
    pub offset: usize,
    pub length: usize,
    pub replacement: String,
}

/// Structured result of one playground run.
///
/// - `stdout`: captured `println` / `print` output lines (no trailing `\n`).
/// - `diagnostics`: every error / warning produced across the pipeline,
///   plus any runtime errors recorded by the interpreter. Empty on a fully
///   clean run.
/// - `ok`: true iff every phase ran cleanly AND the interpreter recorded
///   no runtime errors. A type / effect / ownership warning marks `ok = false`
///   even though the interpreter still ran — the UI uses this to switch
///   the run-button indicator from green to amber.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaygroundResult {
    pub stdout: Vec<String>,
    pub diagnostics: Vec<PlaygroundDiagnostic>,
    pub ok: bool,
}

fn push_diag(
    out: &mut Vec<PlaygroundDiagnostic>,
    phase: &'static str,
    message: String,
    span: &crate::token::Span,
) {
    push_diag_fixed(out, phase, message, span, Vec::new());
}

/// [`push_diag`] with machine-applicable edits attached.
fn push_diag_fixed(
    out: &mut Vec<PlaygroundDiagnostic>,
    phase: &'static str,
    message: String,
    span: &crate::token::Span,
    fixes: Vec<SourceFix>,
) {
    out.push(PlaygroundDiagnostic {
        phase,
        severity: "error",
        message,
        code: None,
        help: Vec::new(),
        line: span.line,
        column: span.column,
        offset: span.offset,
        length: span.length,
        fixes,
    });
}

/// A `resolver::TextEdit` in the public [`SourceFix`] form.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn fix_of(edit: &crate::resolver::TextEdit) -> SourceFix {
    SourceFix {
        offset: edit.offset,
        length: edit.length,
        replacement: edit.replacement.clone(),
    }
}

/// Run `source` through the full check pipeline and (when possible) the
/// interpreter, returning a [`PlaygroundResult`] envelope suitable for
/// rendering in a browser playground.
///
/// Every phase's diagnostics are collected, and the program runs on the MIR
/// interpreter only when there are none. Parse and resolve errors are hard
/// stops: the downstream phases would surface noise rooted in unresolved
/// names, so we return early with just the parse / resolve diagnostics.
pub fn run_playground(source: &str) -> PlaygroundResult {
    // The checks `check_source` runs (on a native build, `karac check`'s and
    // the editor's: the core-semantics rules and the library's signatures,
    // B-2026-10-31-19), so the playground runs exactly the programs they
    // accept. It ran the older static checks, which let a bare `for` move
    // its elements out and required a `MemoryOrdering` on every atomic
    // operation (B-2026-11-08-40). Their errors stop the run; warnings are
    // the editor's to show.
    let mut diagnostics: Vec<PlaygroundDiagnostic> = check_source(source)
        .into_iter()
        .filter(|d| d.severity == "error")
        .collect();

    // The program runs on the MIR interpreter, as `karac run --interp` runs
    // it. MIR refuses a program its checks reject, so a program that already
    // has diagnostics does not run.
    let pre_run_diag_count = diagnostics.len();
    let mut stdout = Vec::new();
    let mut runtime_ok = true;
    if pre_run_diag_count == 0 {
        let none = crate::token::Span::default();
        match crate::mir::lower::run_source(source) {
            Ok(r) => {
                stdout = r.output.split_inclusive('\n').map(str::to_string).collect();
                match &r.outcome {
                    crate::mir::interp::Outcome::Returned(_) => {}
                    crate::mir::interp::Outcome::Exited(code) => {
                        runtime_ok = false;
                        push_diag(
                            &mut diagnostics,
                            "runtime",
                            format!("{}exited with code {code}", r.stderr),
                            &none,
                        );
                    }
                    crate::mir::interp::Outcome::Aborted(_) => {
                        runtime_ok = false;
                        push_diag(&mut diagnostics, "runtime", r.stderr.clone(), &none);
                    }
                    crate::mir::interp::Outcome::Error(e) => {
                        runtime_ok = false;
                        push_diag(&mut diagnostics, "runtime", e.clone(), &none);
                    }
                }
            }
            Err(e) => {
                runtime_ok = false;
                push_diag(&mut diagnostics, "build", e, &none);
            }
        }
    }

    let ok = pre_run_diag_count == 0 && runtime_ok;
    PlaygroundResult {
        stdout,
        diagnostics,
        ok,
    }
}

/// The static-check pipeline [`check_source`] (and so [`run_playground`])
/// runs on a wasm build, which has no `cli::editor`; a native build runs the
/// editor's pipeline instead (B-2026-11-08-40). It holds the phase ordering
/// and the parse/resolve hard-stop posture. Runs parse → desugar → resolve → typecheck → lower →
/// effect → ownership, pushing a normalized [`PlaygroundDiagnostic`] per error.
/// Returns the collected diagnostics plus, when parse + resolve both succeeded
/// (so execution is *possible*), the lowered program and its typecheck result
/// for a caller that wants to go on and interpret. Parse and resolve errors are
/// hard stops (downstream phases would surface noise rooted in unresolved
/// names), signalled by a `None` artifact.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn run_static_checks(
    source: &str,
) -> (
    Vec<PlaygroundDiagnostic>,
    Option<(Program, TypeCheckResult)>,
) {
    let mut diagnostics = Vec::new();

    let mut parsed = parse(source);
    if !parsed.errors.is_empty() {
        for e in &parsed.errors {
            // Parse recovery edits are keyed by the error's span, so each
            // error claims only its own (a stray-comma delete attaches to the
            // comma that caused it, not to every parse error in the file).
            let mut fixes: Vec<SourceFix> = parsed
                .fix_edits
                .get(&crate::resolver::SpanKey::from_span(&e.span))
                .map(|edit| vec![fix_of(edit)])
                .unwrap_or_default();
            // …plus the multi-edit envelope, which a two-sided repair (the
            // brace-wrap for a bare assignment arm body) lands in *instead of*
            // the single slot. Reading only one channel is how a fix gets
            // applied half-way.
            if let Some(diff) = parsed
                .fix_diffs
                .get(&crate::resolver::SpanKey::from_span(&e.span))
            {
                fixes.extend(diff.iter().map(fix_of));
            }
            push_diag_fixed(&mut diagnostics, "parse", e.message.clone(), &e.span, fixes);
        }
        return (diagnostics, None);
    }

    desugar_program(&mut parsed.program);

    // Splice gated stdlib modules (`import std.secret.{Secret};`,
    // `import std.autograd.{Tape};`, …) into the program before resolve, matching
    // the CLI single-file pipeline (`run_program_full` / `cli.rs`). A no-op for
    // programs with no gated import. Without this, `check_source` resolves the
    // import against baked signatures but `run_playground` has no spliced method
    // *bodies*, so the web playground (and this fn's interpreter caller) errors
    // at the first gated call (`Secret.new` etc.) — a divergence from
    // `karac run`. Runs after desugar, before resolve, exactly as the CLI does.
    crate::prelude::expand_gated_stdlib_imports(&mut parsed.program);

    let resolved = resolve(&parsed.program);
    if !resolved.errors.is_empty() {
        for e in &resolved.errors {
            // Single-edit `replacement`, or a multi-edit envelope keyed by the
            // diagnostic's span — a rename touching use sites cannot fit the
            // single slot and lands ONLY in the envelope, so reading both is
            // what keeps a fix from being applied half-way.
            let mut fixes: Vec<SourceFix> =
                e.replacement.as_deref().map(fix_of).into_iter().collect();
            if let Some(diff) = resolved
                .error_fix_diffs
                .get(&crate::resolver::SpanKey::from_span(&e.span))
            {
                fixes.extend(diff.iter().map(fix_of));
            }
            push_diag_fixed(
                &mut diagnostics,
                "resolve",
                e.message.clone(),
                &e.span,
                fixes,
            );
        }
        return (diagnostics, None);
    }

    let typed = typecheck(&parsed.program, &resolved);
    for e in &typed.errors {
        let fixes = e
            .fix_it
            .as_ref()
            .map(|f| {
                vec![SourceFix {
                    offset: f.span.offset,
                    length: f.span.length,
                    replacement: f.replacement.clone(),
                }]
            })
            .unwrap_or_default();
        push_diag_fixed(
            &mut diagnostics,
            "typecheck",
            e.message.clone(),
            &e.span,
            fixes,
        );
    }

    lower(&mut parsed.program, &typed);

    let effects = effectcheck(&parsed.program);
    for e in &effects.errors {
        let fixes: Vec<SourceFix> = e.replacement.as_deref().map(fix_of).into_iter().collect();
        push_diag_fixed(
            &mut diagnostics,
            "effect",
            e.message.clone(),
            &e.span,
            fixes,
        );
    }

    let ownership = ownershipcheck(&parsed.program, &typed);
    for e in &ownership.errors {
        let mut fixes: Vec<SourceFix> = e.replacement.as_deref().map(fix_of).into_iter().collect();
        // The `sync struct` / `ConcurrentSharedStruct` migrations carry their
        // whole fix here (keyword insert + per-mut-field `Mutex[T]` wraps),
        // never in `replacement`.
        if let Some(diff) = ownership
            .error_fix_diffs
            .get(&crate::resolver::SpanKey::from_span(&e.span))
        {
            fixes.extend(diff.iter().map(fix_of));
        }
        push_diag_fixed(
            &mut diagnostics,
            "ownership",
            e.message.clone(),
            &e.span,
            fixes,
        );
    }

    (diagnostics, Some((parsed.program, typed)))
}

/// Run `source` through the full **static-check** pipeline (parse → desugar →
/// resolve → typecheck → effect → ownership) and return every diagnostic in the
/// normalized [`PlaygroundDiagnostic`] form, WITHOUT executing the program. The
/// interpreter-free sibling of [`run_playground`]: identical phase order and
/// parse/resolve hard-stop posture (both delegate to [`run_static_checks`]), but
/// no side effects. This is the entry point editor tooling — the `kara-lsp`
/// language server — drives on every edit: static feedback only, never running
/// user code.
///
/// Natively it runs exactly what `karac check <file>` runs, the v2 core rules
/// and the Kāra library included, so an editor shows what the command line
/// shows (B-2026-10-31-19). The wasm build, which has no CLI, keeps the
/// in-process sequence above.
pub fn check_source(source: &str) -> Vec<PlaygroundDiagnostic> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        cli::editor::check_source(source)
    }
    #[cfg(target_arch = "wasm32")]
    {
        run_static_checks(source).0
    }
}

/// [`check_source`] for the buffer of the file at `path`: a file inside a
/// `kara.toml` package is checked with the rest of its package, as `karac
/// check <file>` checks it, so imports of sibling modules resolve
/// (B-2026-11-05-15). The wasm build has no file system and checks the buffer
/// alone.
pub fn check_source_at(source: &str, path: &std::path::Path) -> Vec<PlaygroundDiagnostic> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        cli::editor::check_source_at(source, path)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = path;
        run_static_checks(source).0
    }
}

/// The text `karac fix` would leave the buffer of the file at `path` as,
/// with nothing written: the same passes, fixes and last step (an import a
/// fix left unused is dropped) as the CLI, so the editor's `source.fixAll`
/// action and `karac fix` agree by construction (B-2026-12-03-97). The wasm
/// build has no `karac fix` and returns the buffer unchanged.
pub fn fix_source_at(source: &str, path: &std::path::Path) -> String {
    #[cfg(not(target_arch = "wasm32"))]
    {
        cli::fix_source_text(source, path)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = path;
        source.to_string()
    }
}

/// A resolved editor-hover result: the display form of the inferred type of the
/// innermost expression at a byte offset, plus that expression's span so the
/// editor can underline exactly what was described. The normalized,
/// compiler-internal-type-free surface editor tooling (`kara-lsp`) consumes —
/// the hover sibling of [`PlaygroundDiagnostic`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverInfo {
    /// Human-readable type, e.g. `i32`, `Vec[String]`, `String`.
    pub type_display: String,
    /// Effect signature of the function under the cursor, when the hovered
    /// expression resolves to one, in the shared **compact** form
    /// (`reads(Network) + writes(Db)`), `"_"` for a purely-polymorphic
    /// `with _`, or `"pure"` for a function with no effects. `None` when the
    /// cursor is not on a function reference (Kāra's effect system is the
    /// flagship surface, so a function's effects belong right next to its type
    /// in hover).
    pub effect_signature: Option<String>,
    /// The same effect signature in the shared **grouped** form — one bucket
    /// per line (`Resource: … / Execution: … / Panic: …`), empty buckets
    /// omitted, `(pure)` when empty. This is the IDE-hover rendering
    /// (design.md § Effect-set rendering library › Grouped); the LSP displays
    /// it, the compact form above stays available for inline uses.
    pub effect_signature_grouped: Option<String>,
    /// The effects the function's body has, in the grouped form, when its
    /// `with` clause declares a wider set (a public function's ceiling):
    /// hover shows the clause as [`Self::effect_signature_grouped`] and this
    /// below it, as `karac query effects` lists `declared_effects` and
    /// `inferred_effects` (B-2026-12-04-5). `None` when the function has no
    /// clause (its inferred set is the signature), or the body has the
    /// declared set exactly.
    pub body_effects_grouped: Option<String>,
    /// Byte offset of the described expression.
    pub span_offset: usize,
    /// Byte length of the described expression.
    pub span_length: usize,
}

/// Type-of-expression query for editor hover: run the static-check pipeline and
/// return the inferred type of the **innermost** expression whose span contains
/// `byte_offset` (the smallest containing span wins, so hovering inside `a + b`
/// reports the operand under the cursor, not the whole sum). Returns `None` when
/// the offset is not inside any typed expression, or when parse/resolve
/// hard-stopped so no types were inferred. Never executes the program.
///
/// A half-typed buffer that still parses + resolves yields hovers for the parts
/// that type-checked even if other parts error — `run_static_checks` collects
/// typecheck errors but keeps going, so `expr_types` is populated regardless.
pub fn hover_at(source: &str, byte_offset: usize) -> Option<HoverInfo> {
    hover_at_here(source, byte_offset).or_else(|| library_import_hover(source, byte_offset))
}

/// A library type's name in an `import` (`Mutex` in `import
/// std.sync.Mutex;`), which no expression's type describes: its declaration
/// header in the library source.
fn library_import_hover(source: &str, byte_offset: usize) -> Option<HoverInfo> {
    let at = byte_offset.min(source.len());
    let line_start = source[..at].rfind('\n').map_or(0, |i| i + 1);
    if !source[line_start..].trim_start().starts_with("import ") {
        return None;
    }
    let word = ident_around(source, byte_offset)?;
    let Some(DefSite::Library {
        text, span_offset, ..
    }) = library_type_decl(word)
    else {
        return None;
    };
    let start = text[..span_offset].rfind('\n').map_or(0, |i| i + 1);
    let end = text[span_offset..]
        .find(['{', '\n'])
        .map_or(text.len(), |i| span_offset + i);
    let word_start = word.as_ptr() as usize - source.as_ptr() as usize;
    Some(HoverInfo {
        type_display: text[start..end].trim().to_string(),
        effect_signature: None,
        effect_signature_grouped: None,
        body_effects_grouped: None,
        span_offset: word_start,
        span_length: word.len(),
    })
}

fn hover_at_here(source: &str, byte_offset: usize) -> Option<HoverInfo> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let nav = cli::editor_nav::analyze(source)?;
        // A method's name: its declaration and effects, not the call's
        // type; a binding's own name: the binding's type (B-2026-11-07-45).
        if let Some(m) = nav.member_at(byte_offset) {
            if let Some((key, Some(header))) = &m.method {
                return Some(HoverInfo {
                    type_display: header.clone(),
                    effect_signature: Some(effect_signature_display(key, nav.effects())),
                    effect_signature_grouped: Some(effect_signature_display_grouped(
                        key,
                        nav.effects(),
                    )),
                    body_effects_grouped: body_effects_display_grouped(key, nav.effects()),
                    span_offset: m.name_offset,
                    span_length: m.name_length,
                });
            }
        }
        // A function's name: its declaration as written and its effects
        // (B-2026-11-24-6), as for a method above.
        if let Some((key, header, offset, length)) = nav.fn_decl_at(byte_offset) {
            return Some(HoverInfo {
                type_display: header,
                effect_signature: Some(effect_signature_display(&key, nav.effects())),
                effect_signature_grouped: Some(effect_signature_display_grouped(
                    &key,
                    nav.effects(),
                )),
                body_effects_grouped: body_effects_display_grouped(&key, nav.effects()),
                span_offset: offset,
                span_length: length,
            });
        }
        if let Some((ty, offset, length, mut_fn, view)) = nav.binding_at(byte_offset) {
            let mut type_display = nav.shown(ty);
            // A view of a place the function does not own is a `ref` its
            // type does not say (§4.6, B-2026-11-20-60).
            if view && !mut_fn && !type_display.starts_with("ref ") {
                type_display.insert_str(0, "ref ");
            }
            // A closure that writes a capture is a `MutFn` (§9.6), which its
            // `Type` does not say (B-2026-11-20-58).
            if mut_fn && type_display.starts_with("Fn(") {
                type_display.insert_str(0, "Mut");
            }
            return Some(HoverInfo {
                type_display,
                effect_signature: None,
                effect_signature_grouped: None,
                body_effects_grouped: None,
                span_offset: offset,
                span_length: length,
            });
        }
        // A wildcard (`let _ = ..`) names nothing: the innermost expression
        // around it is the enclosing block, whose type it is not
        // (B-2026-11-20-58).
        let bytes = source.as_bytes();
        let ident = |i: usize| {
            bytes
                .get(i)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        };
        if bytes.get(byte_offset) == Some(&b'_')
            && !ident(byte_offset + 1)
            && (byte_offset == 0 || !ident(byte_offset - 1))
        {
            return None;
        }
        // A library method's name in a call (`v.push(..)`, `Vec.new()`):
        // its declaration, as signature help shows it, not the call's
        // result type. A method of this program answered above.
        if let Some(h) = library_method_hover(source, byte_offset) {
            return Some(h);
        }
        hover_from_tables(nav.resolved(), nav.typed(), nav.effects(), byte_offset).map(|mut h| {
            h.type_display = nav.unrename(h.type_display);
            h
        })
    }
    #[cfg(target_arch = "wasm32")]
    {
        let (resolved, typed, effects) = analyze_for_hover(source)?;
        hover_from_tables(&resolved, &typed, &effects, byte_offset)
    }
}

/// The hover of a method name right after a `.` and right before its
/// call's `(`: the declaration signature help gives for that call, which
/// states each parameter's mode as written (`fn push(mut ref self, val: own T)`).
#[cfg(not(target_arch = "wasm32"))]
fn library_method_hover(source: &str, byte_offset: usize) -> Option<HoverInfo> {
    let b = source.as_bytes();
    let word = |i: usize| {
        b.get(i)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
    };
    if !word(byte_offset) {
        return None;
    }
    let mut start = byte_offset;
    while start > 0 && word(start - 1) {
        start -= 1;
    }
    let mut end = byte_offset;
    while word(end) {
        end += 1;
    }
    if start == 0 || b[start - 1] != b'.' || b.get(end) != Some(&b'(') {
        return None;
    }
    let help = cli::editor_signature::signature_help(source, end + 1)?;
    Some(HoverInfo {
        type_display: help.label,
        effect_signature: None,
        effect_signature_grouped: None,
        body_effects_grouped: None,
        span_offset: start,
        span_length: end - start,
    })
}

/// [`hover_at`] over the type and resolution tables: the innermost typed
/// expression at `byte_offset`.
fn hover_from_tables(
    resolved: &ResolveResult,
    typed: &TypeCheckResult,
    effects: &EffectCheckResult,
    byte_offset: usize,
) -> Option<HoverInfo> {
    // `expr_types` is keyed by `SpanKey(offset, length)` — one entry per unique
    // span (a `MethodCall` shares its receiver's span and overwrites it with the
    // result type, so there is no ambiguity from equal spans). Pick the smallest
    // span that contains the offset for the most specific type.
    let mut best: Option<(usize, usize, &crate::typechecker::types::Type)> = None;
    for (key, ty) in &typed.expr_types {
        let (start, len) = (key.0, key.1);
        if byte_offset < start || byte_offset >= start.saturating_add(len) {
            continue;
        }
        if best.is_none_or(|(_, blen, _)| len < blen) {
            best = Some((start, len, ty));
        }
    }
    let (span_offset, span_length, ty) = best?;
    let fn_name = hovered_function_name(byte_offset, resolved);
    Some(HoverInfo {
        type_display: crate::typechecker::types::type_display(ty),
        effect_signature: fn_name
            .as_deref()
            .map(|n| effect_signature_display(n, effects)),
        effect_signature_grouped: fn_name
            .as_deref()
            .map(|n| effect_signature_display_grouped(n, effects)),
        body_effects_grouped: fn_name
            .as_deref()
            .and_then(|n| body_effects_display_grouped(n, effects)),
        span_offset,
        span_length,
    })
}

/// Parse + desugar + resolve + typecheck + effectcheck `source` for the hover
/// query, which needs the type table (`expr_types`), the name resolutions +
/// symbols (to spot a function reference), and the effect result together.
/// `None` on parse errors; resolve/typecheck errors are kept going through so a
/// half-typed buffer still hovers its checked parts.
/// The byte spans (`offset`, `length`) of the `unwrap()` text of each
/// `.unwrap()` on an ordinary `Option` in `source`, in source order: where an
/// editor offers the rewrite to `.expect("…")`. design.md §11 weak
/// Ergonomics makes that a code action, never a check warning; a `weak`
/// read's `.unwrap()` is a `weak_read_unwrap` warning with its own fix
/// instead (B-2026-11-05-3).
pub fn option_unwrap_sites(source: &str) -> Vec<(usize, usize)> {
    let Some((_, typed, _)) = analyze_for_hover(source) else {
        return Vec::new();
    };
    let mut sites: Vec<(usize, usize)> = typed
        .option_unwrap_sites
        .iter()
        .map(|s| (s.offset, s.length))
        .collect();
    sites.sort_unstable();
    sites.dedup();
    sites
}

fn analyze_for_hover(source: &str) -> Option<(ResolveResult, TypeCheckResult, EffectCheckResult)> {
    // Natively, the types `karac check` infers, as `check_source` reports its
    // diagnostics (B-2026-10-31-19).
    #[cfg(not(target_arch = "wasm32"))]
    {
        cli::editor::analyze(source)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let mut parsed = parse(source);
        if !parsed.errors.is_empty() {
            return None;
        }
        desugar_program(&mut parsed.program);
        let resolved = resolve(&parsed.program);
        let typed = typecheck(&parsed.program, &resolved);
        // Match `run_static_checks`' phase order (lower before effectcheck);
        // lowering does not rebuild `expr_types`, so the type lookup is
        // unaffected.
        lower(&mut parsed.program, &typed);
        let effects = effectcheck(&parsed.program);
        Some((resolved, typed, effects))
    }
}

/// If the innermost name reference at `byte_offset` resolves to a **function**,
/// return its name (the key into the effect tables). `None` otherwise. Shared
/// by the compact and grouped effect-signature renderers so the symbol lookup
/// happens once.
fn hovered_function_name(byte_offset: usize, resolved: &ResolveResult) -> Option<String> {
    let mut best: Option<(usize, crate::resolver::SymbolId)> = None;
    for (key, sid) in &resolved.resolutions {
        let (start, len) = (key.0, key.1);
        if byte_offset >= start
            && byte_offset < start.saturating_add(len)
            && best.is_none_or(|(blen, _)| len < blen)
        {
            best = Some((len, *sid));
        }
    }
    let (_, sid) = best?;
    let sym = resolved.symbol_table.get_symbol(sid);
    if !matches!(sym.kind, crate::resolver::SymbolKind::Function { .. }) {
        return None;
    }
    Some(sym.name.clone())
}

/// Render a function's effect signature for hover in the **compact** form.
/// Declared effects (what a public fn promises) take precedence over inferred;
/// a purely-polymorphic `with _` renders `"_"`, `"pure"` for no effects.
fn effect_signature_display(fn_name: &str, effects: &EffectCheckResult) -> String {
    use crate::effectchecker::DeclaredEffects;
    match effects.declared_effects.get(fn_name) {
        Some(DeclaredEffects::Explicit(set)) => render_effect_set(set),
        Some(DeclaredEffects::Polymorphic) => "_".to_string(),
        Some(DeclaredEffects::PolymorphicWithFixed(set)) => {
            let fixed = render_effect_set(set);
            if fixed == "pure" {
                "_".to_string()
            } else {
                format!("{fixed}, _")
            }
        }
        Some(DeclaredEffects::None) | None => effects
            .inferred_effects
            .get(fn_name)
            .map(render_effect_set)
            .unwrap_or_else(|| "pure".to_string()),
    }
}

/// Render a function's effect signature for hover in the **grouped** form —
/// the IDE-hover rendering (design.md § Effect-set rendering library ›
/// Grouped). Same declared-over-inferred precedence as the compact form;
/// purely-polymorphic renders `"_"`, no effects renders `"(pure)"`, and a
/// polymorphic-with-fixed set appends a `(plus polymorphic effects)` line under
/// the grouped buckets.
fn effect_signature_display_grouped(fn_name: &str, effects: &EffectCheckResult) -> String {
    use crate::effectchecker::DeclaredEffects;
    match effects.declared_effects.get(fn_name) {
        Some(DeclaredEffects::Explicit(set)) => render_effect_set_grouped(set),
        Some(DeclaredEffects::Polymorphic) => "_".to_string(),
        Some(DeclaredEffects::PolymorphicWithFixed(set)) => {
            let fixed = render_effect_set_grouped(set);
            if fixed == "(pure)" {
                "_".to_string()
            } else {
                format!("{fixed}\n(plus polymorphic effects)")
            }
        }
        Some(DeclaredEffects::None) | None => effects
            .inferred_effects
            .get(fn_name)
            .map(render_effect_set_grouped)
            .unwrap_or_else(|| "(pure)".to_string()),
    }
}

/// The body's own effects, grouped, for a function whose `with` clause
/// declares a set the body does not fill: `karac query effects` lists the
/// two apart (`declared_effects`, `inferred_effects`), and hover shows both
/// so the two surfaces agree (B-2026-12-04-5). `None` when there is no
/// explicit clause or the body has exactly the declared set.
fn body_effects_display_grouped(fn_name: &str, effects: &EffectCheckResult) -> Option<String> {
    use crate::effectchecker::DeclaredEffects;
    let Some(DeclaredEffects::Explicit(declared)) = effects.declared_effects.get(fn_name) else {
        return None;
    };
    let body = effects.body_effects.get(fn_name)?;
    let shown = render_effect_set_grouped(body);
    (shown != render_effect_set_grouped(declared)).then_some(shown)
}

/// Render an [`crate::effectchecker::EffectSet`] for hover via the shared
/// [`crate::effect_render`] compact form: `reads(Db) + writes(Log) + panics`,
/// in canonical group-first-then-alphabetical order (matching `karac query
/// effects`, the doc generator, and the crash renderer, so effect text reads
/// identically everywhere). Empty → `"pure"` (hover's convention; the shared
/// renderer's own empty form is `(none)`, which the caller never reaches).
/// Uncolored — the LSP wraps this in Markdown, not ANSI.
pub(crate) fn render_effect_set(set: &crate::effectchecker::EffectSet) -> String {
    if set.effects.is_empty() {
        return "pure".to_string();
    }
    crate::effect_render::render_compact(
        set.effects
            .iter()
            .map(|te| (&te.effect.verb, te.effect.resource.as_str())),
        crate::effect_render::ColorChoice::Never,
    )
}

/// Render an [`crate::effectchecker::EffectSet`] for hover via the shared
/// [`crate::effect_render`] **grouped** form (`Resource: … / Execution: … /
/// Panic: …`, empty buckets omitted). Empty → `"(pure)"`. Uncolored — the LSP
/// wraps this in Markdown, not ANSI.
fn render_effect_set_grouped(set: &crate::effectchecker::EffectSet) -> String {
    crate::effect_render::render_grouped(
        set.effects
            .iter()
            .map(|te| (&te.effect.verb, te.effect.resource.as_str())),
        crate::effect_render::ColorChoice::Never,
    )
}

/// Parse + desugar + resolve `source`, returning the program and resolve result
/// when it parses. Unlike [`run_static_checks`] this stops before typecheck and
/// keeps going through resolve errors — an unresolved name elsewhere must not
/// hide the resolutions that DID succeed. The shared front end for the
/// resolver-backed position queries ([`goto_definition`], [`document_symbols`]).
fn resolve_source(source: &str) -> Option<(Program, ResolveResult)> {
    let mut parsed = parse(source);
    if !parsed.errors.is_empty() {
        return None;
    }
    desugar_program(&mut parsed.program);
    let resolved = resolve(&parsed.program);
    Some((parsed.program, resolved))
}

/// A definition location within the same source document, as a byte span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefLocation {
    pub span_offset: usize,
    pub span_length: usize,
}

/// Go-to-definition query: resolve the identifier reference at `byte_offset` to
/// its definition's source span (the innermost reference wins, mirroring
/// [`hover_at`]). Returns `None` when the offset is not on a resolved reference,
/// or when the reference resolves to a prelude/builtin whose definition has no
/// source location (a synthetic zero-length span). Single-document today: the
/// definition is in the same `source`.
pub fn goto_definition(source: &str, byte_offset: usize) -> Option<DefLocation> {
    match goto_definition_site(source, byte_offset)? {
        DefSite::Buffer(loc) => Some(loc),
        DefSite::Library { .. } | DefSite::Module { .. } => None,
    }
}

/// Where a definition is: in the buffer, or in a file of the Kāra library,
/// whose text the editor shows when it opens it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefSite {
    Buffer(DefLocation),
    Library {
        /// The library file, `source/iter.kara`.
        file: &'static str,
        /// Its text.
        text: &'static str,
        span_offset: usize,
        span_length: usize,
    },
    /// In another module of the buffer's package (B-2026-11-17-71), with
    /// the offsets in that file.
    Module {
        file: std::path::PathBuf,
        span_offset: usize,
        span_length: usize,
    },
}

#[cfg(not(target_arch = "wasm32"))]
fn def_site_of(site: cli::editor_nav::NavSite) -> DefSite {
    use cli::editor_nav::NavSite;
    match site {
        NavSite::Buffer { offset, length } => DefSite::Buffer(DefLocation {
            span_offset: offset,
            span_length: length,
        }),
        NavSite::Library {
            file,
            text,
            offset,
            length,
        } => DefSite::Library {
            file,
            text,
            span_offset: offset,
            span_length: length,
        },
        NavSite::Module {
            file,
            offset,
            length,
        } => DefSite::Module {
            file,
            span_offset: offset,
            span_length: length,
        },
    }
}

/// [`goto_definition_site`] for the buffer of the file at `path`: in a
/// module of a package, a name it imports goes to its declaration in the
/// module that declares it (B-2026-11-17-71).
#[cfg(not(target_arch = "wasm32"))]
pub fn goto_definition_site_in(
    source: &str,
    byte_offset: usize,
    path: &std::path::Path,
) -> Option<DefSite> {
    let nav = cli::editor_nav::analyze_at(source, Some(path));
    match nav {
        Some(nav) if nav.in_package() => {
            let found = nav
                .member_at(byte_offset)
                .and_then(|m| m.def)
                // Before the resolver's answer, which for any name inside a
                // struct literal is the struct.
                .or_else(|| nav.literal_field_def(byte_offset))
                .or_else(|| nav.variant_path_def(byte_offset))
                .or_else(|| nav.resolved_def(byte_offset))
                .map(def_site_of);
            library_type_fallback(source, byte_offset, found)
        }
        // Under the path, so its check is the one just made (B-2026-11-21-90).
        _ => cli::editor_nav::with_path(path, || goto_definition_site(source, byte_offset)),
    }
}

/// Every shorthand struct field in the buffer of the file at `path`
/// (`P { x }`, in a literal or a pattern), with its field's declaration,
/// which in a module of a package is usually another module's: a
/// shorthand names the field and a local at once, so renaming the field
/// writes `P { new: x }` there (B-2026-12-03-68).
#[cfg(not(target_arch = "wasm32"))]
pub fn shorthand_field_sites_in(
    source: &str,
    path: &std::path::Path,
) -> Vec<(usize, usize, DefSite)> {
    let Some(nav) = cli::editor_nav::analyze_at(source, Some(path)) else {
        return Vec::new();
    };
    nav.shorthand_field_defs()
        .into_iter()
        .map(|(offset, length, site)| (offset, length, def_site_of(site)))
        .collect()
}

/// Forget the checks position queries keep for the buffers they were last
/// asked about. A language server calls it whenever a document opens,
/// changes, is saved or closes: until then a revision's hover, definition
/// and completion share one check (B-2026-11-21-90).
#[cfg(not(target_arch = "wasm32"))]
pub fn forget_checked_buffers() {
    cli::editor_nav::forget_checked_buffers();
}

/// [`hover_at`] for the buffer of the file at `path`: a module of a package
/// is checked with its package, so what it imports has a type
/// (B-2026-11-17-71).
#[cfg(not(target_arch = "wasm32"))]
pub fn hover_at_in(source: &str, byte_offset: usize, path: &std::path::Path) -> Option<HoverInfo> {
    cli::editor_nav::with_path(path, || hover_at(source, byte_offset))
}

/// [`completions_at`] for the buffer of the file at `path`
/// (B-2026-11-17-71).
#[cfg(not(target_arch = "wasm32"))]
pub fn completions_at_in(
    source: &str,
    byte_offset: usize,
    path: &std::path::Path,
) -> Vec<CompletionEntry> {
    cli::editor_nav::with_path(path, || completions_at(source, byte_offset))
}

/// [`signature_help_at`] for the buffer of the file at `path`
/// (B-2026-11-17-71).
#[cfg(not(target_arch = "wasm32"))]
pub fn signature_help_at_in(
    source: &str,
    byte_offset: usize,
    path: &std::path::Path,
) -> Option<SignatureHelp> {
    cli::editor_nav::with_path(path, || signature_help_at(source, byte_offset))
}

/// [`goto_definition`], and also a method call's or field access's name,
/// which the typechecker resolves, including a library method's, whose
/// definition is in the library source (B-2026-11-07-45).
pub fn goto_definition_site(source: &str, byte_offset: usize) -> Option<DefSite> {
    let found = goto_definition_site_here(source, byte_offset);
    library_type_fallback(source, byte_offset, found)
}

/// A library type's name, `Mutex` in `Mutex.new(1)` or in `import
/// std.sync.Mutex;`, goes to its declaration in the baked library source,
/// as rust-analyzer goes through an import to the item: the resolver
/// answers the import's own line for the one and nothing for the other,
/// and for a prelude type nothing at all. A name the buffer declares
/// itself keeps its own definition (B-2026-11-27-56).
fn library_type_fallback(
    source: &str,
    byte_offset: usize,
    found: Option<DefSite>,
) -> Option<DefSite> {
    let on_import = |offset: usize| {
        let start = source[..offset.min(source.len())]
            .rfind('\n')
            .map_or(0, |i| i + 1);
        source[start..].trim_start().starts_with("import ")
    };
    match &found {
        None => {}
        Some(DefSite::Buffer(loc)) if on_import(loc.span_offset) => {}
        Some(_) => return found,
    }
    let word = ident_around(source, byte_offset)?;
    if !word.starts_with(|c: char| c.is_ascii_uppercase()) {
        return found;
    }
    library_type_decl(word).or(found)
}

/// The identifier around `byte_offset`.
fn ident_around(source: &str, byte_offset: usize) -> Option<&str> {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let at = byte_offset.min(source.len());
    let start = source[..at]
        .rfind(|c: char| !is_ident(c))
        .map_or(0, |i| i + 1);
    let end = source[at..]
        .find(|c: char| !is_ident(c))
        .map_or(source.len(), |i| at + i);
    (start < end).then(|| &source[start..end])
}

/// Where the baked library source declares type or trait `name`: the name
/// in its `struct` / `enum` / `trait` / `type` header.
fn library_type_decl(name: &str) -> Option<DefSite> {
    use crate::ast::Item;
    for (i, ((file, text), (_, program))) in prelude::STDLIB_SOURCES
        .iter()
        .zip(prelude::STDLIB_PROGRAMS.iter())
        .enumerate()
    {
        let base = prelude::stdlib_span_base(i);
        for item in &program.items {
            let span = match item {
                Item::StructDef(d) if d.name == name => d.span,
                Item::EnumDef(d) if d.name == name => d.span,
                Item::TraitDef(d) if d.name == name => d.span,
                Item::TypeAlias(d) if d.name == name => d.span,
                _ => continue,
            };
            let start = span.offset.checked_sub(base)?;
            let decl = text.get(start..(start + span.length).min(text.len()))?;
            // The name after the keyword, as a whole word.
            let at = decl.match_indices(name).find_map(|(k, _)| {
                let before = decl[..k].chars().next_back();
                let after = decl[k + name.len()..].chars().next();
                let edge = |c: Option<char>| !c.is_some_and(|c| c.is_alphanumeric() || c == '_');
                (edge(before) && edge(after)).then_some(k)
            })?;
            return Some(DefSite::Library {
                file,
                text,
                span_offset: start + at,
                span_length: name.len(),
            });
        }
    }
    None
}

fn goto_definition_site_here(source: &str, byte_offset: usize) -> Option<DefSite> {
    if let Some(loc) = resolver_definition(source, byte_offset) {
        return Some(DefSite::Buffer(loc));
    }
    // A field's name in a struct literal or pattern (`R { id: 7 }`): its
    // declaration, as `references` finds it (B-2026-11-20-56).
    if let Some(decl) = resolve_source(source)
        .and_then(|(_, resolved)| field_sites_at(source, &resolved, byte_offset))
        .and_then(|sites| {
            let here = sites
                .iter()
                .find(|s| s.offset <= byte_offset && byte_offset <= s.offset + s.length)?;
            if here.declaration || here.shorthand {
                return None;
            }
            sites.into_iter().find(|s| s.declaration)
        })
    {
        return Some(DefSite::Buffer(DefLocation {
            span_offset: decl.offset,
            span_length: decl.length,
        }));
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let nav = cli::editor_nav::analyze(source)?;
        nav.member_at(byte_offset)?.def.map(def_site_of)
    }
    #[cfg(target_arch = "wasm32")]
    {
        None
    }
}

/// Whether the resolution (or declaration) spanning `start..start + len`
/// is the one the identifier at `byte_offset` names: its span is exactly
/// that identifier, or its symbol has the identifier's name. A tuple-variant
/// pattern's resolution covers the whole pattern (`E.A(r)`) and a struct
/// literal's the whole literal (`S { f: |x| x }`), so without this a binding
/// inside them went to the enum or the struct (B-2026-11-20-56).
fn names_the_word(
    source: &str,
    byte_offset: usize,
    start: usize,
    len: usize,
    resolved: &ResolveResult,
    sym: crate::resolver::SymbolId,
) -> bool {
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
    let bytes = source.as_bytes();
    let (mut a, mut b) = (byte_offset.min(bytes.len()), byte_offset.min(bytes.len()));
    while a > 0 && ident(bytes[a - 1]) {
        a -= 1;
    }
    while b < bytes.len() && ident(bytes[b]) {
        b += 1;
    }
    if a == b || (a == start && b == start + len) {
        return true;
    }
    source.get(a..b) == Some(resolved.symbol_table.get_symbol(sym).name.as_str())
}

/// A name the resolver binds: a local, parameter, function or type.
fn resolver_definition(source: &str, byte_offset: usize) -> Option<DefLocation> {
    let (_program, resolved) = resolve_source(source)?;

    let mut best: Option<(usize, crate::resolver::SymbolId)> = None;
    for (key, sym_id) in &resolved.resolutions {
        let (start, len) = (key.0, key.1);
        if byte_offset < start || byte_offset >= start.saturating_add(len) {
            continue;
        }
        if !names_the_word(source, byte_offset, start, len, &resolved, *sym_id) {
            continue;
        }
        if best.is_none_or(|(blen, _)| len < blen) {
            best = Some((len, *sym_id));
        }
    }
    let (_, sym_id) = best?;
    let sym = resolved.symbol_table.get_symbol(sym_id);
    // A synthetic (offset 0, length 0) span means a prelude/builtin with no
    // source definition to jump to.
    if sym.span.length == 0 {
        return None;
    }
    Some(DefLocation {
        span_offset: sym.span.offset,
        span_length: sym.span.length,
    })
}

/// Find-references query: every use-site that resolves to the same symbol as
/// the reference (or definition) under `byte_offset`. `include_declaration`
/// adds the symbol's own definition span. Returns the spans (reusing
/// [`DefLocation`] as a plain span pair) in source order. Empty when the offset
/// is not on a symbol, or when the source doesn't parse. Single-document today.
///
/// The target symbol is found by preferring the innermost *use-site*
/// (`resolutions`) under the cursor, falling back to the innermost *definition*
/// span — so find-references works whether you click a reference or the
/// definition.
pub fn find_references(
    source: &str,
    byte_offset: usize,
    include_declaration: bool,
) -> Vec<DefLocation> {
    // A wildcard (`let _ = ..`, `_ =>`) names nothing; without this the
    // enclosing function's definition span below claimed it.
    let ident = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_' || *b >= 0x80;
    let bytes = source.as_bytes();
    let (mut start, mut end) = (byte_offset.min(bytes.len()), byte_offset.min(bytes.len()));
    while start > 0 && ident(&bytes[start - 1]) {
        start -= 1;
    }
    while end < bytes.len() && ident(&bytes[end]) {
        end += 1;
    }
    if source.get(start..end) == Some("_") {
        return Vec::new();
    }
    // A method or an enum variant: the sites the typechecker binds
    // (B-2026-11-19-121).
    #[cfg(not(target_arch = "wasm32"))]
    if let Some((_, sites)) = member_sites_at(source, byte_offset) {
        let mut out: Vec<DefLocation> = sites
            .into_iter()
            .filter(|s| include_declaration || !s.declaration)
            .map(|s| DefLocation {
                span_offset: s.offset,
                span_length: s.length,
            })
            .collect();
        out.dedup();
        return out;
    }
    let Some((_program, resolved)) = resolve_source(source) else {
        return Vec::new();
    };

    // 1. Resolve the cursor to a target `SymbolId`: innermost use-site first.
    let mut target: Option<crate::resolver::SymbolId> = None;
    let mut best_len = usize::MAX;
    for (key, sym_id) in &resolved.resolutions {
        let (start, len) = (key.0, key.1);
        if byte_offset >= start
            && byte_offset < start.saturating_add(len)
            && len < best_len
            && names_the_word(source, byte_offset, start, len, &resolved, *sym_id)
        {
            best_len = len;
            target = Some(*sym_id);
        }
    }
    // 2. Fall back to the innermost *definition* span (clicking the def name /
    //    inside the item), ignoring synthetic prelude spans.
    if target.is_none() {
        for sym in resolved.symbol_table.all_symbols() {
            let (start, len) = (sym.span.offset, sym.span.length);
            if len > 0
                && byte_offset >= start
                && byte_offset < start + len
                && len < best_len
                && names_the_word(source, byte_offset, start, len, &resolved, sym.id)
            {
                best_len = len;
                target = Some(sym.id);
            }
        }
    }
    // A struct field's name, at its declaration or any use: the field's
    // sites, which the typechecker resolves (B-2026-11-15-122).
    if let Some(sites) = field_sites_at(source, &resolved, byte_offset) {
        let mut out: Vec<DefLocation> = sites
            .into_iter()
            .filter(|s| include_declaration || !s.declaration)
            .map(|s| DefLocation {
                span_offset: s.offset,
                span_length: s.length,
            })
            .collect();
        out.dedup();
        return out;
    }
    let Some(target) = target else {
        return Vec::new();
    };

    // 3. Collect every use-site resolving to the target.
    let mut out: Vec<DefLocation> = resolved
        .resolutions
        .iter()
        .filter(|(_, sid)| **sid == target)
        .map(|(key, _)| DefLocation {
            span_offset: key.0,
            span_length: key.1,
        })
        .collect();
    // 4. Optionally the declaration itself (a real source span).
    if include_declaration {
        let sym = resolved.symbol_table.get_symbol(target);
        if sym.span.length > 0 {
            out.push(DefLocation {
                span_offset: sym.span.offset,
                span_length: sym.span.length,
            });
        }
    }
    // An enum named as a unit variant's qualifier in a pattern (`Slot.N =>`),
    // which the resolver records no use of.
    #[cfg(not(target_arch = "wasm32"))]
    {
        let sym = resolved.symbol_table.get_symbol(target);
        if matches!(sym.kind, crate::resolver::SymbolKind::Enum { .. }) {
            if let Some(nav) = cli::editor_nav::analyze(source) {
                let key = format!("e:{}", sym.name);
                out.extend(
                    nav.member_sites()
                        .into_iter()
                        .filter(|s| s.key == key)
                        .map(|s| DefLocation {
                            span_offset: s.offset,
                            span_length: s.length,
                        }),
                );
            }
        }
    }
    // Each span narrowed to the name: a struct literal's resolution covers
    // the whole literal (`P { x: 1 }`) and a declaration's its whole item,
    // where an editor wants the name alone (B-2026-11-15-124).
    let name = &resolved.symbol_table.get_symbol(target).name;
    for r in &mut out {
        if let Some(at) = source
            .get(r.span_offset..r.span_offset + r.span_length)
            .and_then(|text| word_at(text, name))
        {
            r.span_offset += at;
            r.span_length = name.len();
        }
    }
    out.sort_by(|a, b| {
        a.span_offset
            .cmp(&b.span_offset)
            .then(a.span_length.cmp(&b.span_length))
    });
    out.dedup();
    out
}

/// The method or variant named at `at`, as its key and every site of it.
#[cfg(not(target_arch = "wasm32"))]
fn member_sites_at(
    source: &str,
    at: usize,
) -> Option<(String, Vec<cli::editor_members::MemberSite>)> {
    let nav = cli::editor_nav::analyze(source)?;
    let sites = nav.member_sites();
    let key = sites
        .iter()
        .filter(|s| s.key.starts_with("m:") || s.key.starts_with("v:"))
        .find(|s| at >= s.offset && at < s.offset + s.length.max(1))?
        .key
        .clone();
    let sites: Vec<_> = sites.into_iter().filter(|s| s.key == key).collect();
    Some((key, sites))
}

/// The first whole-word occurrence of `name` in `text`.
fn word_at(text: &str, name: &str) -> Option<usize> {
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
    let b = text.as_bytes();
    text.match_indices(name)
        .find(|(i, _)| {
            (*i == 0 || !ident(b[i - 1]))
                && (i + name.len() == b.len() || !ident(b[i + name.len()]))
        })
        .map(|(i, _)| i)
}

/// A struct field named in the buffer, for find-references and rename.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FieldRef {
    offset: usize,
    length: usize,
    declaration: bool,
    /// `P { x }`: the field and its value or binding in one name.
    shorthand: bool,
}

/// When `byte_offset` is on a struct field's name (its declaration, `p.x`,
/// `P { x: .. }` or a struct pattern's `x`), every site of that field, in
/// source order. `None` elsewhere, and before any check when no struct in
/// the buffer has a field named as the word under the cursor.
#[cfg(not(target_arch = "wasm32"))]
fn field_sites_at(
    source: &str,
    resolved: &crate::resolver::ResolveResult,
    byte_offset: usize,
) -> Option<Vec<FieldRef>> {
    use crate::resolver::SymbolKind;
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
    let bytes = source.as_bytes();
    let (mut start, mut end) = (byte_offset.min(source.len()), byte_offset.min(source.len()));
    while start > 0 && ident(bytes[start - 1]) {
        start -= 1;
    }
    while end < bytes.len() && ident(bytes[end]) {
        end += 1;
    }
    let word = source.get(start..end)?;
    let is_field = resolved.symbol_table.all_symbols().iter().any(|s| {
        matches!(&s.kind, SymbolKind::Struct { field_names } if field_names.iter().any(|f| f == word))
    });
    if word.is_empty() || !is_field {
        return None;
    }
    let nav = cli::editor_nav::analyze(source)?;
    let sites = nav.field_sites();
    let hit = sites.iter().find(|s| {
        s.field == word && s.offset <= byte_offset && byte_offset <= s.offset + word.len()
    })?;
    let (ty, field) = (hit.ty.clone(), hit.field.clone());
    let decls: Vec<usize> = nav
        .user_items()
        .filter_map(|item| match item {
            crate::ast::Item::StructDef(s) if s.name == ty => s
                .fields
                .iter()
                .find(|f| f.name == field)
                .map(|f| f.name_span.offset),
            _ => None,
        })
        .collect();
    Some(
        sites
            .into_iter()
            .filter(|s| s.ty == ty && s.field == field)
            .map(|s| FieldRef {
                declaration: decls.contains(&s.offset),
                offset: s.offset,
                length: s.length,
                shorthand: s.shorthand,
            })
            .collect(),
    )
}

#[cfg(target_arch = "wasm32")]
fn field_sites_at(_: &str, _: &crate::resolver::ResolveResult, _: usize) -> Option<Vec<FieldRef>> {
    None
}

/// One edit of a rename: replace the span with `new_text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameEdit {
    pub span_offset: usize,
    pub span_length: usize,
    pub new_text: String,
}

/// Why `new_name` cannot name anything, or `None` when it can: it must lex
/// as one identifier, which a keyword (`fn`) or a reserved word does not.
pub fn rename_name_error(new_name: &str) -> Option<String> {
    use crate::token::Token;
    let mut lexer = crate::lexer::Lexer::new(new_name);
    let first = lexer.next_token();
    let rest = lexer.next_token();
    let whole = first.span.offset == 0 && first.span.length == new_name.len();
    match (&first.token, &rest.token) {
        (Token::Identifier { name, raw: false }, Token::EOF) if whole && name == new_name => None,
        _ if !new_name.is_empty()
            && new_name.starts_with(|c: char| c.is_alphabetic() || c == '_')
            && new_name.chars().all(|c| c.is_alphanumeric() || c == '_') =>
        {
            Some(format!(
                "`{new_name}` is a keyword, so it cannot be a name: choose another name"
            ))
        }
        _ => Some(format!(
            "`{new_name}` is not a name: a name is a letter or `_`, then letters, digits or `_`"
        )),
    }
}

/// Rename query: the edits that rename the name under `byte_offset` to
/// `new_name`, at its declaration and every use. A struct field is renamed
/// at its declaration, every `p.x`, and every literal and pattern field,
/// where a shorthand `P { x }` becomes `P { new: x }`; a local named by a
/// shorthand becomes `P { x: new }`. `Err` when `new_name` is no name
/// ([`rename_name_error`]); `Ok(None)` when the cursor is on nothing to
/// rename.
pub fn rename_edits(
    source: &str,
    byte_offset: usize,
    new_name: &str,
) -> Result<Option<Vec<RenameEdit>>, String> {
    if let Some(why) = rename_name_error(new_name) {
        return Err(why);
    }
    let edit = |span_offset, span_length, new_text: String| RenameEdit {
        span_offset,
        span_length,
        new_text,
    };
    if let Some(sites) = resolve_source(source)
        .and_then(|(_, resolved)| field_sites_at(source, &resolved, byte_offset))
    {
        let edits = sites
            .into_iter()
            .map(|s| match s.shorthand {
                true => edit(s.offset, 0, format!("{new_name}: ")),
                false => edit(s.offset, s.length, new_name.to_string()),
            })
            .collect();
        return Ok(Some(edits));
    }
    #[cfg(not(target_arch = "wasm32"))]
    if let Some((key, sites)) = member_sites_at(source, byte_offset) {
        let name = key.rsplit('.').next().unwrap_or(&key).to_string();
        if let Some(t) = sites.iter().find_map(|s| s.locked.as_ref()) {
            return Err(format!(
                "`{name}` is a method of the trait `{t}`, which fixes its name: an impl of \
                 `{t}` must keep it"
            ));
        }
        if !sites.iter().any(|s| s.declaration) {
            return Err(format!(
                "`{name}` is declared outside this file, so it cannot be renamed here"
            ));
        }
        let mut edits: Vec<RenameEdit> = sites
            .into_iter()
            .map(|s| edit(s.offset, s.length, new_name.to_string()))
            .collect();
        edits.dedup();
        return Ok(Some(edits));
    }
    let Some((name, spans)) = rename_spans(source, byte_offset) else {
        return Ok(None);
    };
    // A local named by a shorthand field (`P { x }`) keeps the field's name.
    #[cfg(not(target_arch = "wasm32"))]
    let shorthands: Vec<usize> = cli::editor_nav::analyze(source)
        .map(|nav| {
            nav.field_sites()
                .into_iter()
                .filter(|s| s.shorthand && s.field == name)
                .map(|s| s.offset)
                .collect()
        })
        .unwrap_or_default();
    #[cfg(target_arch = "wasm32")]
    let shorthands: Vec<usize> = Vec::new();
    Ok(Some(
        spans
            .into_iter()
            .map(|s| match shorthands.contains(&s.span_offset) {
                true => edit(s.span_offset, s.span_length, format!("{name}: {new_name}")),
                false => edit(s.span_offset, s.span_length, new_name.to_string()),
            })
            .collect(),
    ))
}

/// Rename query: the spans of the name under `byte_offset`, at its
/// declaration and every use, each covering the name alone, so an editor
/// replaces exactly those bytes. Built on [`find_references`]; `None` when
/// the cursor is not on a name the resolver binds, or when a reference's
/// span does not hold the name (a rename that could not be made whole).
pub fn rename_spans(source: &str, byte_offset: usize) -> Option<(String, Vec<DefLocation>)> {
    let refs = find_references(source, byte_offset, true);
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
    // The name: the identifier under the cursor.
    let bytes = source.as_bytes();
    let mut start = byte_offset.min(source.len());
    while start > 0 && ident(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = byte_offset.min(source.len());
    while end < bytes.len() && ident(bytes[end]) {
        end += 1;
    }
    let name = source.get(start..end)?.to_string();
    if name.is_empty() || refs.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for r in refs {
        let text = source.get(r.span_offset..r.span_offset + r.span_length)?;
        // A declaration's span can be its whole item (`fn name(...) {...}`):
        // the name is its first whole-word occurrence.
        let at = text.match_indices(name.as_str()).find(|(i, _)| {
            let b = text.as_bytes();
            (*i == 0 || !ident(b[i - 1]))
                && (i + name.len() == b.len() || !ident(b[i + name.len()]))
        })?;
        out.push(DefLocation {
            span_offset: r.span_offset + at.0,
            span_length: name.len(),
        });
    }
    if !out
        .iter()
        .any(|l| l.span_offset <= byte_offset && byte_offset <= l.span_offset + l.span_length)
    {
        return None;
    }
    out.sort_by_key(|l| l.span_offset);
    out.dedup();
    Some((name, out))
}

#[cfg(not(target_arch = "wasm32"))]
pub use cli::editor_complete::{CompletionEntry, CompletionKind};
#[cfg(not(target_arch = "wasm32"))]
pub use cli::editor_hints::{InlayHint, InlayHintKind};
#[cfg(not(target_arch = "wasm32"))]
pub use cli::editor_incremental::{CheckKind, DocumentChecker};

/// Completion query: what can be written at `byte_offset`. After a `.` on
/// a value, its type's fields and the methods that take `self` (library
/// types included, deprecated methods left out); after `std.`, the library
/// modules and their items; elsewhere, the locals and parameters in scope
/// and the buffer's items. Each label starts with what is already typed of
/// the name at the cursor. Never executes the program.
#[cfg(not(target_arch = "wasm32"))]
pub fn completions_at(source: &str, byte_offset: usize) -> Vec<CompletionEntry> {
    cli::editor_complete::complete(source, byte_offset)
}

#[cfg(not(target_arch = "wasm32"))]
pub use cli::editor_signature::{ParamMode, SignatureHelp, SignatureParam};

/// Signature-help query: inside a call's parentheses at `byte_offset`, the
/// callee's declaration on one line, each parameter's range in it and mode
/// (borrowed, `own`, `mut ref`), and the parameter the cursor is on. `None`
/// outside a call's parentheses, or for a callee with no Kāra declaration
/// (a builtin type's method the checker answers itself). Never executes
/// the program.
#[cfg(not(target_arch = "wasm32"))]
pub fn signature_help_at(source: &str, byte_offset: usize) -> Option<SignatureHelp> {
    cli::editor_signature::signature_help(source, byte_offset)
}

/// One entry in a document outline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolOutline {
    pub name: String,
    /// Coarse kind slug the editor layer maps to its symbol-kind enum:
    /// `function` / `method` / `struct` / `field` / `enum` / `variant` /
    /// `interface` / `constant` / `variable` / `class` / `namespace` /
    /// `impl`.
    pub kind: &'static str,
    pub span_offset: usize,
    pub span_length: usize,
    /// Where the item's name sits in it (the symbol's selection range), the
    /// first whole-word occurrence of the name in the item's span.
    pub name_offset: usize,
    /// The members the item declares, in source order: an impl block's
    /// methods, a trait's methods, a struct's or union's fields, an enum's
    /// variants. Empty for every other item.
    pub children: Vec<SymbolOutline>,
}

/// Document-outline query: every top-level item of the buffer (function,
/// struct, enum, union, trait, impl block, const, module `let`, test case,
/// …) in source order, each with its members as children.
///
/// Read off the parsed program rather than the resolver's root scope, so an
/// impl block's methods sit under the impl they belong to instead of in the
/// top level, and so an imported library item, never an item of this
/// program, cannot appear. The parser recovers past an item it cannot parse,
/// so a buffer with a syntax error still has an outline of the items around
/// it (B-2026-12-03-50, B-2026-12-03-51).
pub fn document_symbols(source: &str) -> Vec<SymbolOutline> {
    let parsed = parse(source);
    let mut out: Vec<SymbolOutline> = Vec::new();
    for item in &parsed.program.items {
        outline_item(source, item, &mut out);
    }
    out.sort_by_key(|s| s.span_offset);
    out
}

fn outline_item(source: &str, item: &crate::ast::Item, out: &mut Vec<SymbolOutline>) {
    use crate::ast::Item;
    let entry = |name: &str, kind, span: &crate::token::Span, children| {
        outline_entry(source, name, kind, span, children)
    };
    let pushed = match item {
        Item::Function(f) => entry(&f.name, "function", &f.span, Vec::new()),
        Item::TestCase(t) => entry(
            &format!("test \"{}\"", t.name),
            "function",
            &t.span,
            Vec::new(),
        ),
        Item::StructDef(s) => {
            let fields = s
                .fields
                .iter()
                .filter_map(|f| entry(&f.name, "field", &f.span, Vec::new()))
                .collect();
            entry(&s.name, "struct", &s.span, fields)
        }
        Item::UnionDef(u) => {
            let fields = u
                .fields
                .iter()
                .filter_map(|f| entry(&f.name, "field", &f.span, Vec::new()))
                .collect();
            entry(&u.name, "struct", &u.span, fields)
        }
        Item::EnumDef(e) => {
            let variants = e
                .variants
                .iter()
                .filter_map(|v| entry(&v.name, "variant", &v.span, Vec::new()))
                .collect();
            entry(&e.name, "enum", &e.span, variants)
        }
        Item::TraitDef(t) => {
            let methods = t
                .items
                .iter()
                .filter_map(|i| match i {
                    crate::ast::TraitItem::Method(m) => {
                        entry(&m.name, "method", &m.span, Vec::new())
                    }
                    crate::ast::TraitItem::AssocType(_) => None,
                })
                .collect();
            entry(&t.name, "interface", &t.span, methods)
        }
        Item::TraitAlias(t) => entry(&t.name, "interface", &t.span, Vec::new()),
        Item::MarkerTrait(t) => entry(&t.name, "interface", &t.span, Vec::new()),
        Item::ImplBlock(b) => {
            let methods = b
                .items
                .iter()
                .filter_map(|i| match i {
                    crate::ast::ImplItem::Method(m) => {
                        entry(&m.name, "method", &m.span, Vec::new())
                    }
                    crate::ast::ImplItem::AssocType(_) => None,
                })
                .collect();
            impl_entry(source, b, methods)
        }
        Item::EffectResource(e) => entry(&e.name, "namespace", &e.span, Vec::new()),
        Item::EffectGroup(e) => entry(&e.name, "namespace", &e.span, Vec::new()),
        Item::ConstDecl(c) => entry(&c.name, "constant", &c.span, Vec::new()),
        Item::ModuleBinding(m) => entry(&m.name, "variable", &m.span, Vec::new()),
        Item::ExternFunction(f) => entry(&f.name, "function", &f.span, Vec::new()),
        Item::ExternBlock(b) => {
            for i in &b.items {
                let e = match i {
                    crate::ast::ExternItem::Function(f) => {
                        entry(&f.name, "function", &f.span, Vec::new())
                    }
                    crate::ast::ExternItem::OpaqueType(t) => {
                        entry(&t.name, "struct", &t.span, Vec::new())
                    }
                };
                out.extend(e);
            }
            None
        }
        Item::TypeAlias(t) => entry(&t.name, "class", &t.span, Vec::new()),
        Item::DistinctType(d) => entry(&d.name, "struct", &d.span, Vec::new()),
        Item::EffectVerbDecl(_)
        | Item::LayoutDef(_)
        | Item::Import(_)
        | Item::AliasDecl(_)
        | Item::IndependentDecl(_) => None,
    };
    out.extend(pushed);
}

/// An outline entry for a declaration spanning `span`, its selection range
/// the first whole-word occurrence of `name` there (the item's start when the
/// name is not written there, as for a test case). `None` for a span that is
/// not text of this buffer.
fn outline_entry(
    source: &str,
    name: &str,
    kind: &'static str,
    span: &crate::token::Span,
    mut children: Vec<SymbolOutline>,
) -> Option<SymbolOutline> {
    let text = source.get(span.offset..span.offset.checked_add(span.length)?)?;
    if text.is_empty() {
        return None;
    }
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
    let b = text.as_bytes();
    let name_offset = text
        .match_indices(name)
        .find(|(i, _)| {
            (*i == 0 || !ident(b[i - 1]))
                && (i + name.len() == b.len() || !ident(b[i + name.len()]))
        })
        .map_or(span.offset, |(i, _)| span.offset + i);
    children.sort_by_key(|c| c.span_offset);
    Some(SymbolOutline {
        name: name.to_string(),
        kind,
        span_offset: span.offset,
        span_length: span.length,
        name_offset,
        children,
    })
}

/// An impl block's entry: named by its header as written (`impl Shape for
/// Circle`, whitespace collapsed), the header its selection range.
fn impl_entry(
    source: &str,
    block: &crate::ast::ImplBlock,
    methods: Vec<SymbolOutline>,
) -> Option<SymbolOutline> {
    let span = &block.span;
    let text = source.get(span.offset..span.offset.checked_add(span.length)?)?;
    let start = text.find("impl")?;
    let header_end = text[start..].find('{').map_or(text.len(), |i| start + i);
    let name = text[start..header_end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut entry = outline_entry(source, &name, "impl", span, methods)?;
    entry.name_offset = span.offset + start;
    Some(entry)
}

/// Format `source` with the standard Kāra formatter (the `karac fmt` engine),
/// returning the formatted text — or `None` when `source` has parse errors,
/// since unparseable source cannot be reformatted. Deliberately does NOT
/// desugar: the formatter round-trips surface syntax verbatim (e.g. argument-
/// position `impl Trait` is preserved), mirroring `cli.rs::cmd_fmt`.
pub fn format_source(source: &str) -> Option<String> {
    let parsed = parse(source);
    if !parsed.errors.is_empty() {
        return None;
    }
    Some(crate::formatter::format_program_with_comments(
        &parsed.program,
        source,
    ))
}

#[cfg(test)]
mod playground_tests {
    use super::*;

    #[test]
    fn run_playground_pure_expression_succeeds_with_no_output() {
        let result = run_playground("fn main() { let x = 1 + 2; }");
        assert!(result.ok, "diagnostics: {:?}", result.diagnostics);
        assert!(result.stdout.is_empty());
        assert!(result.diagnostics.is_empty());
    }

    #[test]
    fn run_playground_captures_println_output() {
        let result = run_playground("fn main() { println(\"hello\"); println(\"world\"); }");
        assert!(result.ok, "diagnostics: {:?}", result.diagnostics);
        // captured_output preserves trailing `\n`s; the browser UI joins this
        // verbatim into a <pre>. See the existing run_program tests in
        // tests/interpreter.rs for the same convention.
        assert_eq!(
            result.stdout,
            vec!["hello\n".to_string(), "world\n".to_string()]
        );
    }

    #[test]
    fn run_playground_runs_gated_stdlib_import() {
        // A gated stdlib module (`std.secret`) must be spliced before resolve so
        // the interpreter has the method *bodies* — otherwise the playground
        // diverges from `karac run` and errors at the first gated call. Mirrors
        // the CLI pipeline's `expand_gated_stdlib_imports` step.
        let result = run_playground(
            "import std.secret.{Secret};\n\
             fn main() {\n\
             \x20   let a = Secret.new(\"tok\");\n\
             \x20   let b = Secret.new(\"tok\");\n\
             \x20   println(a.ct_eq(b));\n\
             }",
        );
        assert!(result.ok, "diagnostics: {:?}", result.diagnostics);
        assert_eq!(result.stdout, vec!["true\n".to_string()]);
    }

    #[test]
    fn run_playground_reports_parse_error_without_running() {
        let result = run_playground("fn main() { let = ; }");
        assert!(!result.ok);
        assert!(!result.diagnostics.is_empty());
        assert!(result.diagnostics.iter().all(|d| d.phase == "parse"));
        assert!(result.stdout.is_empty());
    }

    #[test]
    fn run_playground_reports_resolve_error_without_running() {
        let result = run_playground("fn main() { let _ = undefined_name(); }");
        assert!(!result.ok);
        assert!(result.diagnostics.iter().any(|d| d.phase == "resolve"));
        assert!(result.stdout.is_empty());
    }

    #[test]
    fn run_playground_runs_through_typecheck_warning_and_captures_output() {
        // A program with stdout that runs cleanly proves the post-warning
        // run path works; type errors specifically don't block execution
        // (tree-walk interpreter is dynamically typed).
        let result = run_playground("fn main() { println(\"executed\"); }");
        assert!(result.ok);
        assert_eq!(result.stdout, vec!["executed\n".to_string()]);
    }

    #[test]
    fn run_playground_records_runtime_error_as_diagnostic() {
        // Unwrap-of-None is the canonical user-triggerable runtime error
        // that records into `interp.runtime_errors` without panicking the
        // host process. The `panics` effect on main is required since the
        // unwrap path tracks the `panics` effect.
        let result =
            run_playground("fn main() panics { let x: Option[i32] = None; let _ = x.unwrap(); }");
        assert!(!result.ok);
        assert!(
            result.diagnostics.iter().any(|d| d.phase == "runtime"),
            "expected a runtime diagnostic, got: {:?}",
            result.diagnostics
        );
    }

    #[test]
    fn run_playground_diagnostic_span_carries_line_column_offset() {
        let result = run_playground("fn main() { let _ = undefined_name(); }");
        let first = result
            .diagnostics
            .first()
            .expect("expected at least one diagnostic");
        assert_eq!(first.phase, "resolve");
        assert!(first.line >= 1);
        assert!(first.column >= 1);
        assert!(first.length > 0);
    }

    #[test]
    fn run_playground_reports_multiple_resolve_errors_in_one_pass() {
        // Two undefined names in one function — both must surface as separate
        // diagnostics so the playground's diagnostics list shows all the
        // pinpoints rather than only the first. Pins that the early-return
        // copies every error, not just `errors[0]`.
        let result = run_playground("fn main() { let _ = first_undef(); let _ = second_undef(); }");
        assert!(!result.ok);
        let resolve_count = result
            .diagnostics
            .iter()
            .filter(|d| d.phase == "resolve")
            .count();
        assert!(
            resolve_count >= 2,
            "expected at least 2 resolve diagnostics, got: {:?}",
            result.diagnostics
        );
    }

    #[test]
    fn run_playground_ok_false_and_no_run_on_a_typecheck_error() {
        // The MIR interpreter refuses a program its checks reject, so a
        // program with a type error does not run (the legacy tree-walk
        // interpreter, dynamically typed, ran it anyway) and `ok` is false.
        let result =
            run_playground("fn main() { let x: i32 = \"not an int\"; println(\"ran anyway\"); }");
        assert!(
            !result.ok,
            "expected ok=false; diagnostics: {:?}",
            result.diagnostics
        );
        assert!(result.stdout.is_empty(), "{:?}", result.stdout);
        assert!(result.diagnostics.iter().any(|d| d.phase == "typecheck"));
    }

    #[test]
    fn check_source_clean_program_has_no_diagnostics() {
        assert!(check_source("fn main() { let x = 1 + 2; }").is_empty());
    }

    #[test]
    fn check_source_surfaces_parse_error() {
        let diags = check_source("fn main() { let = ; }");
        assert!(!diags.is_empty());
        assert!(diags.iter().all(|d| d.phase == "parse"));
    }

    #[test]
    fn check_source_surfaces_resolve_error_with_span() {
        let diags = check_source("fn main() { let _ = undefined_name(); }");
        let first = diags.first().expect("expected a diagnostic");
        assert_eq!(first.phase, "resolve");
        assert!(first.line >= 1 && first.column >= 1 && first.length > 0);
    }

    #[test]
    fn check_source_surfaces_typecheck_error() {
        let diags = check_source("fn main() { let x: i32 = \"not an int\"; }");
        assert!(diags.iter().any(|d| d.phase == "typecheck"));
    }

    #[test]
    fn check_source_does_not_execute_the_program() {
        // The interpreter-free contract: a program whose ONLY observable
        // effect is a runtime error (unwrap of None) must yield ZERO
        // diagnostics from `check_source` — it type/effect/ownership-checks
        // clean and is never run, so no `"runtime"` phase entry appears
        // (whereas `run_playground` on the same source records one).
        let diags =
            check_source("fn main() panics { let x: Option[i32] = None; let _ = x.unwrap(); }");
        assert!(
            diags.iter().all(|d| d.phase != "runtime"),
            "check_source must not execute; got: {diags:?}"
        );
    }

    #[test]
    fn hover_at_reports_declared_type_of_parameter_use() {
        // The tail `a` in the body is an Identifier expression whose inferred
        // type is the parameter's declared `i64`.
        let src = "fn f(a: i64) -> i64 { a }";
        let body_a = src.rfind('a').unwrap();
        let info = hover_at(src, body_a).expect("expected a hover result");
        assert_eq!(info.type_display, "i64");
        assert_eq!(info.span_offset, body_a);
        assert_eq!(info.span_length, 1);
    }

    #[test]
    fn hover_at_picks_innermost_expression() {
        // Hovering the `x` operand inside `x + 1` reports `x`'s type, not the
        // whole sum's — the smallest containing span wins.
        let src = "fn f(x: i64) -> i64 { x + 1 }";
        let operand = src.rfind('x').unwrap();
        let info = hover_at(src, operand).expect("expected a hover result");
        assert_eq!(info.type_display, "i64");
        assert_eq!(info.span_length, 1); // just `x`, not `x + 1`
    }

    #[test]
    fn hover_at_shows_effect_signature_for_a_function_call() {
        let src =
            "effect resource Db;\nfn save(x: i64) with writes(Db) { }\nfn main() { save(1); }";
        let call = src.rfind("save").unwrap();
        let info = hover_at(src, call).expect("expected hover");
        assert_eq!(info.effect_signature.as_deref(), Some("writes(Db)"));
    }

    #[test]
    fn hover_at_renders_multi_effect_signature_in_canonical_order() {
        // Effects declared out of order (panics, then writes, then reads);
        // the shared `effect_render` compact form lists them sorted by effect
        // then resource, comma-separated, as the build's `Effects:` line does
        // (B-2026-11-24-25).
        let src = "effect resource Db;\neffect resource Cache;\npub fn save(x: i64) with panics writes(Db) reads(Cache) { }\nfn main() { save(1); }";
        let call = src.rfind("save").unwrap();
        let info = hover_at(src, call).expect("expected hover");
        assert_eq!(
            info.effect_signature.as_deref(),
            Some("panics, reads(Cache), writes(Db)")
        );
        // Grouped form buckets the same set: resource verbs on one line,
        // `panics` under Panic; empty Execution bucket omitted.
        assert_eq!(
            info.effect_signature_grouped.as_deref(),
            Some("Resource: reads(Cache) writes(Db)\nPanic: panics")
        );
    }

    #[test]
    fn hover_at_shows_pure_for_effectless_function() {
        // `a + b` is a `panics` atom in checked mode (B-2026-11-04-29); the
        // wrapping form is pure.
        let src =
            "fn add(a: i64, b: i64) -> i64 { a.wrapping_add(b) }\nfn main() { let _ = add(1, 2); }";
        let call = src.rfind("add").unwrap();
        let info = hover_at(src, call).expect("expected hover");
        assert_eq!(info.effect_signature.as_deref(), Some("pure"));
        assert_eq!(info.effect_signature_grouped.as_deref(), Some("(pure)"));
    }

    #[test]
    fn hover_at_no_effect_signature_on_a_local() {
        let src = "fn f(x: i64) -> i64 { x }";
        let body = src.rfind('x').unwrap();
        let info = hover_at(src, body).expect("expected hover");
        assert_eq!(info.type_display, "i64");
        assert_eq!(info.effect_signature, None);
    }

    #[test]
    fn hover_at_none_outside_any_expression() {
        // Offset 0 is the `f` in `fn` — a keyword, not a typed expression.
        assert!(hover_at("fn f() {}", 0).is_none());
    }

    #[test]
    fn hover_at_none_when_parse_fails() {
        assert!(hover_at("fn main() { let = ; }", 5).is_none());
    }

    #[test]
    fn goto_definition_jumps_to_function_definition() {
        // `helper` is defined at the top, called in `main`. Clicking the call
        // must return the definition's name span.
        let src = "fn helper() -> i64 { 1 }\nfn main() { let _ = helper(); }";
        let call = src.rfind("helper").unwrap();
        let def = goto_definition(src, call).expect("expected a definition");
        // The definition span is the whole `fn helper() -> i64 { 1 }` item; it
        // starts at the definition and contains the name.
        assert_eq!(def.span_offset, 0);
        assert!(src[def.span_offset..def.span_offset + def.span_length].contains("fn helper"));
    }

    #[test]
    fn goto_definition_none_on_prelude_symbol() {
        // `println` is a prelude builtin with no source definition.
        let src = "fn main() { println(\"hi\"); }";
        let call = src.find("println").unwrap();
        assert!(goto_definition(src, call).is_none());
    }

    #[test]
    fn goto_definition_none_off_any_reference() {
        assert!(goto_definition("fn main() {}", 1).is_none()); // the `n` in `fn`
    }

    #[test]
    fn find_references_from_a_use_site_finds_all_uses() {
        // `g` is called twice; clicking one call must return both call sites.
        let src = "fn g() -> i64 { 1 }\nfn main() -> i64 { g() + g() }";
        let first_call = src.find("g()").unwrap();
        let refs = find_references(src, first_call, false);
        assert_eq!(refs.len(), 2, "two call sites: {refs:?}");
        // Both spans are the identifier `g` (length 1).
        for r in &refs {
            assert_eq!(&src[r.span_offset..r.span_offset + r.span_length], "g");
        }
        // Sorted by offset.
        assert!(refs[0].span_offset < refs[1].span_offset);
    }

    #[test]
    fn find_references_include_declaration_adds_the_definition() {
        let src = "fn g() -> i64 { 1 }\nfn main() -> i64 { g() }";
        let call = src.rfind("g(").unwrap();
        let without = find_references(src, call, false);
        let with = find_references(src, call, true);
        assert_eq!(without.len(), 1);
        assert_eq!(with.len(), 2, "declaration included: {with:?}");
        // The extra entry is the definition's name, not its whole item
        // (B-2026-11-15-124).
        let decl = src.find("g()").unwrap();
        assert!(with
            .iter()
            .any(|r| r.span_offset == decl && r.span_length == 1));
    }

    #[test]
    fn find_references_empty_off_any_symbol() {
        // Leading whitespace before any item — offset 0 is inside no
        // definition span and no reference. (Clicking *inside* an item's span,
        // e.g. the `fn` keyword, legitimately resolves to that item, so this
        // uses an offset genuinely outside every span.)
        assert!(find_references("   fn main() {}", 0, true).is_empty());
    }

    #[test]
    fn document_symbols_lists_top_level_items_in_order() {
        let src = "struct Point { x: i64 }\nfn area() -> i64 { 0 }\nenum Color { Red }";
        let syms = document_symbols(src);
        let got: Vec<(&str, &str)> = syms.iter().map(|s| (s.name.as_str(), s.kind)).collect();
        assert_eq!(
            got,
            vec![("Point", "struct"), ("area", "function"), ("Color", "enum"),]
        );
    }

    #[test]
    fn document_symbols_excludes_prelude_and_locals() {
        // Only `main` is a user top-level item; `println`/`Vec`/the local `x`
        // must not appear.
        let syms = document_symbols("fn main() { let x = 1; println(\"hi\"); }");
        assert_eq!(syms.len(), 1);
        assert_eq!(syms[0].name, "main");
        assert_eq!(syms[0].kind, "function");
    }

    #[test]
    fn document_symbols_empty_when_parse_fails() {
        assert!(document_symbols("fn main( { ").is_empty());
    }

    #[test]
    fn format_source_reformats_and_is_idempotent() {
        // Messy input reformats; formatting the result again is a fixpoint.
        let messy = "fn   main( ){let x=1+2;}";
        let once = format_source(messy).expect("expected formatted output");
        assert_ne!(once, messy, "formatter should have changed the messy input");
        let twice = format_source(&once).expect("re-format should still parse");
        assert_eq!(once, twice, "formatting must be idempotent");
    }

    #[test]
    fn format_source_none_on_parse_error() {
        assert!(format_source("fn main( {").is_none());
    }

    #[test]
    fn check_source_matches_run_playground_static_prefix() {
        // The two entry points must agree on the static (pre-interpreter)
        // diagnostics: the playground reports the errors `check_source`
        // does (B-2026-11-08-40), catalogue code and help lines included.
        let src = "fn main() { let x: i32 = \"nope\"; let _ = undefined(); }";
        let check: Vec<_> = check_source(src)
            .into_iter()
            .filter(|d| d.severity == "error")
            .inspect(|d| assert!(d.code.is_some(), "no code on {d:?}"))
            .collect();
        let play = run_playground(src);
        let play_static: Vec<_> = play
            .diagnostics
            .into_iter()
            .filter(|d| d.phase != "runtime")
            .collect();
        assert_eq!(check, play_static);
    }
}
