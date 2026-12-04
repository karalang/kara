//! CLI command dispatch and compiler pipeline orchestration.
//!
//! Handles subcommand parsing, output modes (text/json/jsonl),
//! and running the appropriate compiler phases.

use crate::ast::EffectVerbKind;
use crate::ast::{Function, Item, Program};
use crate::concurrency::ConcurrencyAnalysis;
use crate::effectchecker::{DeclaredEffects, EffectCheckResult, EffectErrorKind};
use crate::manifest;
use crate::module::{
    self, BuildTreeError, BuildTreeOk, BuildTreeOpts, Cycle, ModuleId, ModuleParseErrors,
    ProgramTree,
};
use crate::ownership::{OwnershipCheckResult, OwnershipMode};
use crate::parser::ParseResult;
use crate::resolver::ResolveResult;
use crate::resolver::{ResolveError, ResolveErrorKind, Resolver};
use crate::scaffold::{self, ScaffoldOpts, Template};
use crate::token::Span;
use crate::typechecker::TypeCheckResult;
use crate::walker::{self, WalkerOpts};
use std::fmt::Write as FmtWrite;
use std::fs;
use std::path::PathBuf;
use std::process;

mod args;
mod build_cmds;
mod build_v2;
mod diag_json;
pub(crate) mod editor;
pub(crate) mod editor_complete;
pub(crate) mod editor_hints;
pub(crate) mod editor_incremental;
pub(crate) mod editor_members;
pub(crate) mod editor_nav;
pub(crate) mod editor_signature;
mod effect_audit;
pub mod explain;
mod explain_item;
mod fix_cmds;
mod fix_link_attr;
mod fix_test_module;
mod help;
mod maintenance_cmds;
mod pkg_cmds;
mod project_v2;
pub(crate) mod public_effects;
mod query_cmd;
pub(crate) mod repl_v2;
mod run_check_cmds;
mod run_v2;
mod source_fixes;
mod test_cmd;
mod test_v2;

use build_cmds::*;
pub use diag_json::*;
use fix_cmds::*;

/// The text `karac fix <path>` would leave `source` as, computed in memory
/// with nothing written: the editor's `source.fixAll` action
/// (B-2026-12-03-97).
pub fn fix_source_text(source: &str, path: &std::path::Path) -> String {
    fix_cmds::fix_text(
        &path.to_string_lossy(),
        source,
        &crate::lints::CliLintOverrides::default(),
    )
}

/// `karac fix <path>` run in process, as the CLI runs it: it rewrites the
/// file and says whether it checks clean afterwards. For the editor's parity
/// test, which compares this with [`fix_source_text`].
#[doc(hidden)]
pub fn fix_file_in_place(path: &std::path::Path) -> bool {
    fix_cmds::fix_file_for_parity(&path.to_string_lossy())
}
use maintenance_cmds::*;
use pkg_cmds::*;
use query_cmd::*;
use run_check_cmds::*;

pub use args::parse_args;
use help::print_help;

// ── Output Mode ─────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OutputMode {
    Text,
    Json,
    Jsonl,
}

// ── WASM bindings mode ──────────────────────────────────────────

/// `--bindings browser|component|none` — output-shape selector for the
/// WASM build path (`design.md § Target Build Artifacts`, phase-10
/// `--bindings` flag entry). The flag has no meaning on non-WASM
/// targets (it is accepted-but-inert there); on a WASM build the
/// default is inferred from the target — `wasm_browser` → `Browser`,
/// `wasm_wasi` → `Component` — because the `--target` choice already
/// declares the host family (no universal default, no silent
/// browser-lock-in).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingsMode {
    /// ES-module JS glue next to the `.wasm` (`<stem>.js` — host fn
    /// import plumbing + WASI preview-1 polyfill; see `wasm_glue`).
    Browser,
    /// Component Model output — a single embedded-WIT component
    /// (`<stem>.wasm` IS the component; wasmtime/jco-class hosts run
    /// it directly): the C-ABI core module is lifted via the external
    /// `wasm-tools` binary (`componentize`; pinnable through
    /// `kara.toml` `[toolchain]`), with `host fn` imports lowered to
    /// canonical-ABI `kara:<pkg>/host` entries (see `wit` /
    /// `target::wasm_component_host_package`). The phase-10
    /// "embedded-WIT migration" swap of the former paired default.
    Component,
    /// Raw `.wasm` only — no glue, no declarations. For users wrapping
    /// Kāra WASM with custom host integration.
    None,
}

// ── Native crate type (producer-mode library artifacts) ─────────

/// `--crate-type bin|staticlib|cdylib` — native artifact-kind selector
/// for the *producer* half of additive interop (`design.md § Exported C
/// ABI`; [`spikes/additive-interop-adoption.md`] Slice 2). `bin` (the
/// default) builds an executable as always; `staticlib` / `cdylib` build
/// a linkable library exposing the program's `pub extern "C" fn` surface
/// with a C ABI, so a foreign C / Rust host can `#include` the emitted
/// header and link the Kāra kernel in. Native targets only — a wasm
/// build has its own export surface (`--bindings`), so the flag is
/// rejected there rather than silently ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeCrateType {
    /// Executable — the historical `karac build` behavior.
    Bin,
    /// `.a` static archive (thick: the runtime archive is bundled in, so
    /// the consumer links with no karac toolchain present).
    StaticLib,
    /// `.so` (Linux) / `.dylib` (macOS) shared library (the runtime is
    /// statically pulled in; on macOS the install-name is `@rpath`-based).
    CDylib,
}

// ── Subcommands ─────────────────────────────────────────────────

#[derive(Debug)]
pub enum Command {
    Run {
        file: String,
        output: OutputMode,
        sequential: bool,
        /// Optional `--manifest=<path>` override (tracker line 898).
        /// When `Some`, the supplied `kara.toml` is loaded *as if* it
        /// were discovered at the script's directory. Mutually
        /// exclusive with `no_manifest`.
        manifest_override: Option<String>,
        /// `--no-manifest` (tracker line 898): skip manifest
        /// discovery entirely and run stdlib-only. Mutually exclusive
        /// with `manifest_override`.
        no_manifest: bool,
        /// Build-wide lint level overrides set via `-A NAME` /
        /// `-W NAME` / `-D NAME` / `-F NAME` / `-D warnings`. Slice
        /// 4b polish. Threaded into [`Pipeline`] via
        /// [`Pipeline::with_lint_overrides`].
        lint_overrides: crate::lints::CliLintOverrides,
        /// Optional `--timeout DURATION` opt-in wall-clock cap on the
        /// interpreter (tracker line 861). `None` for the default
        /// behaviour: no cap — `karac run` legitimately targets
        /// long-running services (web servers, daemons, REPLs, batch
        /// jobs) where a default would silently break real workloads.
        /// `Some(d)` makes the runner fail loudly after `d` instead
        /// of hanging — useful for CI smoke tests, scripted
        /// invocations, and exploratory `karac run examples/foo.kara`
        /// where forgetting about a runaway costs real laptop
        /// battery. Exit code on timeout: 124, matching GNU
        /// `timeout(1)` so existing shell pipelines compose.
        timeout: Option<std::time::Duration>,
        /// `--interp`: force the tree-walk interpreter instead of the default
        /// LLJIT executor (LLJIT-productionization Slice 6c — the `karac run`
        /// JIT-default flip, mirroring the Slice-5 repl/test flip). The
        /// interpreter is retained as a dev/debug backend (design.md § Tree-walk
        /// interpreter (dev / debug only)); this is the ergonomic equivalent of
        /// `KARAC_RUN_JIT=0`. No-op on a non-`llvm` build (the interpreter is the
        /// only executor there), and the interpreter is also used regardless for
        /// the affordances the JIT one-shot doesn't provide — `--output=json`/
        /// `jsonl` structured run envelopes and the `--timeout` cooperative
        /// deadline.
        interp: bool,
        /// Arguments after a literal `--`, forwarded to the PROGRAM as its own
        /// argv tail. `env.args()` then yields `[<script>, ...program_args]` on
        /// every executor. Without this, a program's `env.args()` saw whatever
        /// process happened to host it — karac's own argv under `--interp`, and
        /// the internal `karac_jit_runner` plus a temp `.ll` path under the JIT
        /// (B-2026-07-29-18).
        program_args: Vec<String>,
    },
    RunExample {
        name: String,
        output: OutputMode,
        sequential: bool,
        /// See [`Command::Run::lint_overrides`].
        lint_overrides: crate::lints::CliLintOverrides,
    },
    Check {
        file: String,
        output: OutputMode,
        /// Optional list of profiles to typecheck against. `None` means
        /// "use the default behavior — single pass at the manifest's
        /// (or `default`) profile". `Some(list)` means "run the full
        /// pipeline once per profile and group diagnostics per profile".
        /// `--profiles=all` expands to every known profile.
        profiles: Option<Vec<crate::manifest::CompileProfile>>,
        /// Optional list of v1 compilation targets to check against
        /// (phase-10 multi-target verification). `None` means "consult
        /// the discovered manifest's `[build].targets`, falling back to
        /// a single pass under the active (`native`) target".
        /// `Some(list)` runs the full pipeline once per target,
        /// parameterizing the target-provided resource set each time,
        /// tags diagnostics with the producing target, and dedupes the
        /// target-agnostic ones. `--targets=all` expands to the closed
        /// v1 set. Mutually exclusive with `profiles`.
        targets: Option<Vec<String>>,
        /// Optional list of OS platforms whose `_linux` / `_macos` /
        /// `_windows` / `_wasm` files the walk should keep — design.md §
        /// Platform-specific modules > Target selection's THIRD axis, which
        /// until B-2026-08-20-29 was derived-only. `None` keeps the
        /// derivation (`wasm_*` → `_wasm`, everything else the host).
        /// `--platform=all` sweeps every platform, which is how a split is
        /// verified to cover every OS from one machine.
        platforms: Option<Vec<crate::walker::Platform>>,
        /// `--concurrency-report` (Slice D, 2026-05-08): also emit the
        /// human-readable concurrency analysis to stdout after checks
        /// complete. `Pipeline::run_all_checks` does not run
        /// `concurrencycheck()`, so `cmd_check` runs it for the report.
        concurrency_report: bool,
        /// `--simd-report=verbose` (phase-7-codegen.md line 308, slice 5b):
        /// also emit the per-function SIMD lowering-tier report to stdout
        /// after checks complete. Reuses the `simd_check` findings already
        /// gathered by `run_all_checks`, so wiring is purely render-side.
        simd_report: bool,
        /// See [`Command::Run::lint_overrides`].
        lint_overrides: crate::lints::CliLintOverrides,
    },
    Build {
        file: String,
        output: OutputMode,
        /// `--concurrency-report` (Slice D, 2026-05-08): emit the
        /// human-readable concurrency analysis to stdout alongside the
        /// binary build. Pairs with the auto-par execution path landed
        /// in Slice A to make the compiler's reasoning visible alongside
        /// the speedup. See `docs/dogfooding.md § Parallax ("What the demo shows")` for the locked
        /// output shape.
        concurrency_report: bool,
        /// `--simd-report=verbose` (phase-7-codegen.md line 308, slice 5b):
        /// emit the per-function SIMD lowering-tier report to stdout
        /// alongside the binary build, so a developer can see which
        /// `Vector[T, N]` ops lowered native / wide / scalar on the target.
        simd_report: bool,
        /// `--offline`: read resolved dependencies only from the
        /// project-root `vendor/` directory (populated by
        /// `karac vendor`) and refuse any network access. Air-gap
        /// workflow per `design.md § Package System > Vendoring`.
        /// v1 surface — actual offline gating wires up alongside the
        /// dependency-resolution slice; v1 honors the flag at the
        /// arg-parsing layer and emits a "not yet wired" notice from
        /// the build command body so callers can scaffold their CI
        /// config against the canonical flag name today.
        offline: bool,
        /// `--enable-hot-swap`: emit PLT-style indirection for
        /// `extern`-public module symbols so the AOT artifact format
        /// is forward-compatible with the post-v1 continuous-PGO +
        /// shared-object reload story (`deferred.md § Continuous PGO
        /// with Shared-Object Hot-Swap`). Off by default in v1. The
        /// codegen consumption lands in slice 2 of phase-7 line 5;
        /// slice 1 plumbs the flag and gates incompatible profiles.
        enable_hot_swap: bool,
        /// `--no-proxy`: opt out of the registry proxy at
        /// `proxy.kara-lang.org` (or whatever `KARAC_REGISTRY_PROXY`
        /// names). Registry / git deps would then have to be fetched
        /// direct-from-source — a v1.1.x carve-out; today the flag
        /// is honored at the parse layer and surfaces a confirmation
        /// `note:` so CI scripts pinning to the flag can already
        /// scaffold against the final name.
        no_proxy: bool,
        /// `--target=<triple>`: override the active target triple for
        /// `[target.<triple>.dependencies]` / `[target.<triple>.profile]`
        /// overlay selection (tracker line 882). Single-file mode runs
        /// no manifest-driven target merge, so the flag is accepted for
        /// shape compatibility with project mode but does not affect
        /// codegen today.
        target: Option<String>,
        /// `--bindings=browser|component|none`: WASM output-shape
        /// selector (see [`BindingsMode`]). `None` here means "flag
        /// omitted" — `cmd_build` infers the mode from the WASM target
        /// (`wasm_browser` → browser, `wasm_wasi` → component). On a
        /// non-WASM target the flag is accepted-but-inert, consistent
        /// with `--offline` / single-file `--target=<triple>` above.
        bindings: Option<BindingsMode>,
        /// `--target-cpu=<name|help>`: CPU baseline override for codegen
        /// (phase-10; design.md § CPU Baseline Targeting). `None` here
        /// means "flag omitted" — `cmd_build` then consults the
        /// `KARAC_TARGET_CPU` env var, then the discovered manifest's
        /// `[profile.release] target-cpu`, then the per-target default table in
        /// `backend/driver.rs::default_cpu_and_features`. The literal
        /// value `help` prints LLVM's supported-CPU listing for the
        /// active target and exits (mirrors `rustc -C target-cpu=help`);
        /// any other name is validated against that same listing before
        /// codegen so a typo can't silently fall back to `generic`
        /// (LLVM's native behavior on an unknown CPU is warn-and-ignore).
        target_cpu: Option<String>,
        /// `--target-features=<+feat,-feat,…|help>`: feature-string
        /// override, the `--target-cpu` sibling (design.md § CPU
        /// Baseline Targeting > Feature-string override). Own precedence
        /// chain resolved independently of the CPU's: this flag, then
        /// `KARAC_TARGET_FEATURES`, then `[profile.release] target-features`.
        /// The resolved list appends *after* the per-target default
        /// features (LLVM resolves duplicates last-wins, so a user
        /// `-feat` genuinely disables a table default). Every token
        /// must carry a `+`/`-` prefix and name a feature in LLVM's
        /// per-target registry — hard error otherwise; `help` prints
        /// the annotated listing and exits.
        target_features: Option<String>,
        /// `--features=wasm-threads`: shared-memory multithreading opt-in
        /// for `wasm_browser` builds (phase-10; design.md § WASM
        /// Concurrency Lowering). Emits a second, threaded module
        /// (`<stem>.threads.wasm` — Web Worker pool + SharedArrayBuffer +
        /// atomics on the `wasm32-wasip1-threads` substrate, auto-par
        /// re-enabled) alongside the sequential one; the JS glue picks at
        /// load time by SAB/COI feature-detection. Hard error off
        /// `wasm_browser` (wasi-threads and the component model don't
        /// compose) and with `--bindings=component`. CLI-only enable —
        /// the manifest's `[wasm]` table tunes (pool size, fallback
        /// posture, max memory) but never enables, keeping the COOP/COEP
        /// deployment contract visible at the flag.
        wasm_threads: bool,
        /// `--monomorphization-budget=warn:N,error:M` (v1.x, single-file
        /// only): per-generic instantiation ceiling enforced after
        /// typecheck. A disabled (all-`None`) budget — the default — skips
        /// the check. Thresholds are opt-in; default thresholds are
        /// deferred to v1.x pending codegen data (phase-7-codegen.md line
        /// 266). Reads the same instantiation table as `karac query
        /// monomorphization`.
        monomorphization_budget: crate::monomorphization::MonomorphizationBudget,
        /// `--release`: strip debug-only runtime checks from the emitted
        /// binary. Today this means contracts (`requires` / `ensures` /
        /// `old` / `invariant`) per design.md § Contracts ("checked at
        /// runtime in debug builds, stripped in release"); the future
        /// `?`-propagation trace strip lands behind the same flag. A bare
        /// `karac build` is the debug profile (contracts checked). Note
        /// that mid-end optimization is already `-O2` by default
        /// (`KARAC_OPT_LEVEL`), so `--release` is about removing runtime
        /// *checks*, not turning the optimizer on. Composes with the
        /// `KARAC_STRIP_CONTRACTS` env knob (OR): either strips.
        release: bool,
        /// `--crate-type=bin|staticlib|cdylib` — native artifact kind
        /// (`design.md § Exported C ABI`, additive-interop Slice 2).
        /// Default [`NativeCrateType::Bin`]. `staticlib`/`cdylib` route
        /// the `pub extern "C" fn` surface into a linkable library +
        /// emitted `.h`; rejected on wasm targets (which use `--bindings`).
        crate_type: NativeCrateType,
        /// `-o <path>` / `--out <path>` — explicit output path for the
        /// build artifact. For a library build (`--crate-type
        /// staticlib/cdylib`) this names the `.a`/`.so`/`.dylib`; when
        /// omitted the artifact defaults to `lib<stem>.<ext>` in CWD (a
        /// distinct name from the `<stem>` executable, so a library build
        /// never clobbers a stray binary — the producer-mode gotcha).
        out_path: Option<String>,
        /// See [`Command::Run::lint_overrides`].
        lint_overrides: crate::lints::CliLintOverrides,
    },
    /// Project-mode build: no file argument. Walks up from CWD to find
    /// `kara.toml`, loads the manifest, and (once CR-24 slices 3+ land) runs
    /// the multi-file pipeline. In slice 2 this is a stub that loads the
    /// manifest and reports. Missing manifest → E0227 NotInsideKaraProject.
    /// `karac check` with no file: the whole-package twin of [`Self::Check`],
    /// mirroring [`Self::BuildProject`] (B-2026-08-20-16).
    CheckProject {
        output: OutputMode,
        concurrency_report: bool,
        simd_report: bool,
        lint_overrides: crate::lints::CliLintOverrides,
        /// `--target=<name>` — the SINGULAR spelling, meaning the same thing
        /// it means to `karac build`: compile (here, check) for this v1
        /// target. `None` leaves the process default (`native`). The plural
        /// `--targets=` is a per-file matrix and is refused in project mode.
        target: Option<String>,
        /// `--targets=<a,b>` / `--targets=all` — the PLURAL spelling, a sweep
        /// over v1 compilation targets. `None` consults the manifest's
        /// `[build].targets`, which project mode used to parse and then ignore
        /// (B-2026-08-20-29).
        targets: Option<Vec<String>>,
        /// `--platform=<os>` / `--platform=all` — see `Check.platforms`.
        platforms: Option<Vec<crate::walker::Platform>>,
    },
    BuildProject {
        output: OutputMode,
        /// `--offline` — see `Build.offline` above. Same v1 contract.
        offline: bool,
        /// `--enable-hot-swap` — see `Build.enable_hot_swap` above.
        /// In project mode this also gates against the manifest's
        /// `[package].profile`: `embedded` and `kernel` lack the
        /// dynamic-symbol-resolution machinery hot-swap requires, so
        /// the combination hard-errors before codegen.
        enable_hot_swap: bool,
        /// `--no-proxy` — see `Build.no_proxy` above.
        no_proxy: bool,
        /// `--target=<triple>`: active target triple for the build.
        /// Drives `[target.<triple>.dependencies]` / `[target.<triple>.
        /// profile]` overlay selection (tracker line 882). Precedence:
        /// `--target=<triple>`, then `[build].target` from the
        /// manifest, then `build_cache::host_target_triple()`. A v1
        /// target *name* (`native` / `wasm_wasi` / `wasm_browser`)
        /// instead selects the compilation target, as in single-file
        /// mode — wasm names drive the `dist/wasm/<pkg>.*` artifact
        /// layout and pin the overlay triple to `wasm32-wasip1`.
        target: Option<String>,
        /// `--bindings=browser|component|none` — see `Build.bindings`
        /// above. Shapes the project-mode WASM artifact set
        /// (`dist/wasm/<pkg>.wasm` [+ `<pkg>.js` + `<pkg>.d.ts` under
        /// browser bindings]); accepted-but-inert on non-WASM targets.
        bindings: Option<BindingsMode>,
        /// `--target-cpu=<name|help>` — see `Build.target_cpu` above.
        /// Same precedence chain; the manifest tier reads the project's
        /// own `kara.toml` (already loaded for the build) instead of a
        /// file-relative walk-up.
        target_cpu: Option<String>,
        /// `--target-features=<list|help>` — see `Build.target_features`
        /// above. Same project-manifest tier note as `target_cpu`.
        target_features: Option<String>,
        /// `--features=wasm-threads` — see `Build.wasm_threads` above.
        /// Same scope rules; the threaded module lands at
        /// `dist/wasm/<pkg>.threads.wasm`.
        wasm_threads: bool,
        /// `--release` — see `Build.release` above. Same debug/release
        /// semantics (strips debug-only runtime checks — contracts today —
        /// not an optimizer toggle) and the same OR-composition with
        /// `KARAC_STRIP_CONTRACTS`. Threaded through `cmd_build_project` →
        /// `run_multi_file_codegen` → `compile_to_object_with_hot_swap`.
        release: bool,
        /// `--crate-type=bin|staticlib|cdylib` — see `Build.crate_type`.
        /// In project mode, overrides the manifest `[lib] crate-type`.
        /// `Bin` here means "flag omitted"; `cmd_build_project` falls back
        /// to the manifest's `[lib]` table to decide the artifact kind.
        crate_type: NativeCrateType,
        /// `-o <path>` — see `Build.out_path`. Names the library artifact
        /// for a project library build; omitted → `dist/lib<name>.<ext>`.
        out_path: Option<String>,
        /// `-A` / `-W` / `-D` lint levels — see `Build.lint_overrides`.
        /// This variant did not carry them (B-2026-08-18-19), so a project
        /// build silently ignored every lint flag the invocation named.
        lint_overrides: crate::lints::CliLintOverrides,
    },
    Query {
        kind: QueryKind,
        file: String,
        function: String,
    },
    /// `karac fmt`: no path formats the package (B-2026-10-30-30).
    Fmt {
        paths: Vec<String>,
        check: bool,
        write: bool,
    },
    /// Render a `std.panic` crash report (`docs/design.md § 4. Crash Report
    /// Format`). `input` is a JSON file path or `-` for stdin; the default
    /// output is the human-readable form, `--output=json` re-emits the parsed
    /// structured JSON (pretty-printed). Track 6 § CLI surface.
    Debug {
        input: String,
        output: OutputMode,
    },
    /// Apply machine-applicable suggestions back into the source file.
    /// v1 covers `did you mean` corrections on undefined names / types
    /// emitted by the resolver. With `--dry-run`, prints the would-be
    /// rewrites without touching disk.
    Fix {
        /// `None`: every module of the package around the working directory.
        file: Option<String>,
        dry_run: bool,
        /// `-A` / `-W` / `-D` / `-F NAME`, as `karac check` takes them
        /// (B-2026-11-20-68).
        lint_overrides: crate::lints::CliLintOverrides,
    },
    /// Scaffold a new Kāra project. Bare `karac init` scaffolds into the
    /// current directory; `karac init <name>` creates `./<name>/` first. See
    /// `docs/design.md § Package System § Project Scaffolding`.
    Init {
        /// When `Some(name)`, create `./<name>/` and scaffold there.
        directory: Option<String>,
        template: Template,
        force: bool,
    },
    /// Run the project's tests. Walks the project root, discovers
    /// `_test.kara` files, merges them into their production sibling
    /// modules, and invokes every `test_*` function via the interpreter.
    /// Output schema documented in `docs/design.md § Testing › Test
    /// runner output format`.
    Test {
        /// Optional substring filter — only tests whose fully-qualified ID
        /// (`<module_path>::<fn_name>`) contains this substring run.
        filter: Option<String>,
        /// Promote skipped tests to failures. Tests gated by
        /// `#[test(requires: [...])]` skip silently when their resources
        /// are unavailable; with `--all` the runner instead emits
        /// `test_fail` (with `reason: "unsatisfied_requires"`) and the
        /// process exits non-zero. Used in CI when every required service
        /// must be live.
        all: bool,
        /// `--interp`: force the tree-walk interpreter instead of the
        /// default LLJIT executor (LLJIT-productionization Slice 5). The
        /// interpreter is retained as a dev/debug backend (design.md §
        /// Tree-walk interpreter (dev / debug only)); this is the ergonomic
        /// equivalent of `KARAC_TEST_JIT=0`. No-op on a non-`llvm` build
        /// (the interpreter is the only executor there).
        interp: bool,
    },
    /// Launch the interactive REPL over the tree-walk interpreter. P0
    /// delivery item per `roadmap.md § Interactive Development`. See
    /// `src/repl.rs` for the cell-scope semantics. Flags mirror
    /// `repl::ReplOptions`; `--auto-clone` is also `%set auto-clone on`.
    Repl {
        /// `--auto-clone`: opt-in cross-cell ownership ergonomics — the
        /// REPL auto-inserts `.clone()` at consume sites flagged by a
        /// cross-cell `UseAfterMove`. Each insertion emits a
        /// `perf[auto-clone-in-repl]` note (never silent).
        auto_clone: bool,
        /// `--interp`: force the tree-walk interpreter instead of the
        /// default LLJIT executor (LLJIT-productionization Slice 5). The
        /// ergonomic equivalent of `KARAC_REPL_JIT=0`; the interpreter is
        /// retained as a dev/debug backend. No-op on a non-`llvm` build.
        interp: bool,
    },
    /// Walk the project, parse every module, render one HTML page per
    /// documented item under `dist/doc/`. v1 MVP — no cross-references,
    /// no effect display, flat per-module directory layout.
    /// `karac doc`; `--std` renders the standard library's pages.
    Doc {
        std: bool,
        out: Option<String>,
    },
    /// Remove the project's build artifact cache. Bare form deletes the
    /// project-local `dist/` directory (idempotent — a missing directory
    /// is not an error). `--global` instead targets the user-wide cache
    /// at `~/.kara/cache/` per `design.md § Package System > Build
    /// artifact cache`.
    Clean {
        global: bool,
    },
    /// Inspect the global build-artifact cache at `~/.kara/cache/build/`.
    /// Two sub-modes:
    /// - `karac cache info` — print the cache root and aggregate stats
    ///   (populated entry count, total artifact bytes). Useful for
    ///   eyeballing how much disk the cache currently holds.
    /// - `karac cache key --pkg NAME --version V [--edition E] [--profile P]
    ///   [--target-triple T] [--compiler-version C]` — derive and print
    ///   the cache-key digest for the given five-tuple. Lets CI verify
    ///   that the key derivation matches an external expectation
    ///   without having to populate the cache first.
    ///
    /// The cache itself is consumed by the build pipeline when per-dep
    /// codegen ships (v1.1.x carve-out); this subcommand surfaces the
    /// typed cache protocol today so tooling can integrate against it
    /// from day one. `karac clean --global` evicts the cache; this
    /// command never mutates anything.
    Cache {
        sub: CacheSub,
        output: OutputMode,
    },
    /// Build a binary package and install it into `~/.kara/bin/`. The
    /// `spec` accepts `path = ...`, `git = ...`, or a registry-proxy
    /// reference per the manifest dependency spec shape. v1 surface —
    /// the full resolver wiring lands in a follow-up alongside the
    /// dependency-resolution slice; this arm parses the invocation and
    /// emits a "not yet wired" diagnostic until then.
    Install {
        spec: String,
    },
    /// Copy all resolved dependencies into a project-root `vendor/`
    /// directory. Subsequent `karac build --offline` reads from
    /// `vendor/` and refuses network access.
    Vendor {
        /// `--no-proxy` — see `Build.no_proxy`. Registry-proxy fetch
        /// is a v1.1.x follow-up; today the flag is plumbed and the
        /// path-dep copy is unaffected.
        no_proxy: bool,
    },
    /// Re-run the resolver and rewrite `kara.lock`. Bare form refreshes
    /// every locked package; surgical form (`karac update <pkg>`) targets
    /// one package. v1.1 with path-deps only: bumping isn't meaningful
    /// (path-deps are manifest-pinned), so both forms re-derive the
    /// lockfile from the current manifest. Real version-bumping lands
    /// alongside the registry-proxy fetch surface (tracker line 845).
    Update {
        package: Option<String>,
        output: OutputMode,
        /// `--no-proxy` — see `Build.no_proxy`.
        no_proxy: bool,
    },
    /// Resolve the dependency graph and print it — a read-only debugging
    /// view of what `karac build` would resolve, *without* driving a build
    /// or rewriting `kara.lock` (unlike `karac update`). Runs the same
    /// resolver + fetch path as `build` (registry / git deps are fetched
    /// when configured), then renders each resolved package with its pinned
    /// version, source, and the parents that declared it. Registry-proxy
    /// follow-up (j) at `phase-5-diagnostics.md` line 896.
    Resolve {
        output: OutputMode,
        /// `--offline` — resolve against `./vendor/` only (see `Build`).
        offline: bool,
        /// `--no-proxy` — see `Build.no_proxy`.
        no_proxy: bool,
    },
    /// Emit the project's public API surface as JSONL on stdout. One record
    /// per exported item (`fn`, `struct`, `enum`, `trait`, `const`,
    /// `type_alias`, `distinct_type`, `effect_resource`, `extern_fn`,
    /// plus `impl_method` rows for `pub` methods inside `impl` blocks).
    /// Each record carries the item's signature shape (generics with
    /// bounds, parameters with modes and types, return type, declared
    /// effect row, refinement constraints) and source span. Public-only
    /// — inferred reported-tier effect rows of non-`pub` items are not
    /// stable enough to index. See `docs/deferred.md § Signature
    /// Catalog (karac catalog)` and `phase-5-diagnostics.md` line 643.
    Catalog {
        file: String,
    },
    /// Preemptive `shared struct` → `sync struct` migration tool. Phase-7
    /// L215a foundation slice — covers the type-definition rewrite
    /// (keyword rename + `mut ` strip + `Mutex[T]` wrap), dry-run /
    /// `--apply` modes, and the workspace dirty-check guard. Consumer-
    /// site rewrites (`lock self.field { ... }` at every read/write of
    /// the migrated bindings across the workspace) are tracked as a
    /// follow-up L215b entry; the v1 surface produces a starting-point
    /// diff and leaves consumer migration as the documented hand-finish
    /// step (matches `design.md § Compiler-assisted migration from
    /// `shared struct` to `sync struct`` — "manual at the review step").
    Migrate {
        /// The type name to migrate. Currently only `shared struct` →
        /// `sync struct` is in scope (the `shared-to-par <Type>` form
        /// in the spec); the kind-discriminator argument is fixed by
        /// the subcommand shape rather than a separate flag.
        type_name: String,
        /// `--apply` writes the rewrite to disk. Default (dry-run)
        /// prints the diff to stdout.
        apply: bool,
        /// `--force` bypasses the workspace-uncommitted-changes guard
        /// that otherwise refuses to run when `git status --porcelain`
        /// reports any modifications outside the rewrite footprint.
        /// Honored only in apply mode (dry-run never writes, so the
        /// guard is moot).
        force: bool,
        /// Optional positional file argument. When provided, treats
        /// the named file as the migration scope (single-file mode);
        /// when omitted, walks up from CWD for `kara.toml` and uses
        /// the project's `src/` tree as the scope (L215b4 project mode).
        file: Option<String>,
        /// The L215c Atomic[T] heuristic, on by default in project-mode.
        /// When set, project-mode classifies each mut field as Atomic[T]
        /// (every observed write across the workspace is a bare `=`
        /// assignment AND T is in the lock-free Copy set: `i32`,
        /// `i64`, `u32`, `u64`, `usize`, `isize`, `bool`) or Mutex[T]
        /// (anything else). Atomic-classified fields' consumer sites are
        /// auto-rewritten to `.store(v, Ordering)` / `.load(Ordering)`
        /// (L215c-cons) rather than lock-wrapped. `--no-atomic` clears
        /// this, restoring the L215a–b4 default (all-Mutex with consumer
        /// wraps). Always false in single-file mode (no workspace
        /// visibility for the classifier).
        atomic: bool,
    },
    /// Concept-level explainer surface. `karac explain --concept=closures`
    /// renders a per-concept page covering the relevant analysis rules,
    /// diagnostic shapes, and inspection commands. The concept name is
    /// validated against the registered set at render time so a typo
    /// produces a focused diagnostic listing the supported set.
    ///
    /// Line 619 slice 3 adds `--class=NAME` for diagnostic-class
    /// lookup (`karac explain --class=TYPE_MISMATCH` returns the
    /// catalogue entry for a class) and `--format=json` for opt-in
    /// machine-consumable output. `--concept` and `--class` are
    /// mutually exclusive; exactly one must be supplied.
    Explain {
        target: ExplainTarget,
        format: ExplainFormat,
    },
    /// `karac lint --list`: the lint registry, one lint per line with its
    /// default level and what it reports (design.md § Built-in lints).
    LintList {
        output: OutputMode,
    },
    Help,
    Version,
}

/// Sub-mode for `karac cache`. Line 861 slice 2 — info + key
/// inspection. The five-tuple key fields are all optional except
/// `pkg` and `version`; missing optionals default to the active
/// compiler's view of the world (the compiler version from
/// `CARGO_PKG_VERSION`, the host target triple, edition `2026`,
/// profile `default`) so the common case is short.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheSub {
    /// `karac cache info` — print the cache root and aggregate stats.
    Info,
    /// `karac cache key --pkg ... --version ...` — derive + print
    /// the cache-key digest for the supplied five-tuple. Each
    /// optional field falls back to a sensible default so a bare
    /// `--pkg foo --version 1.2.3` is enough.
    Key {
        pkg: String,
        version: String,
        edition: Option<String>,
        profile: Option<String>,
        target_triple: Option<String>,
        compiler_version: Option<String>,
    },
}

/// What `karac explain` should look up. Line 619 slice 3 widens the
/// command from concept-only to concept-or-class so the diagnostic
/// catalogue surface (`DiagnosticClass` enum, slice 1) is
/// reachable from the CLI.
///
/// [`Code`](ExplainTarget::Code) closes the loop the structured
/// diagnostics opened: every JSON diagnostic carries a `code` field
/// (`"E0200"`), so `explain` has to accept that same token or the
/// machine-readable surface dead-ends at the one command meant to
/// interpret it. It resolves through the code→class table in
/// `cli::explain`, which is deliberately *not* a per-code prose
/// catalogue — that remains the deferred surface this doc comment
/// originally pointed at.
/// `a.kara.top` as `("a.kara", "top")`, for `karac explain`.
pub(crate) fn explain_item_target(name: &str) -> Option<(&str, &str)> {
    explain_item::split_item_target(name)
}

#[derive(Debug, Clone)]
pub enum ExplainTarget {
    /// `--concept=NAME` — concept-page surface (closures, …).
    Concept(String),
    /// `--class=NAME` — diagnostic-class catalogue lookup. NAME is
    /// the UPPER_SNAKE wire form (`TYPE_MISMATCH`, `INVALID_CAST`,
    /// etc.). Slice 1 minted the enum; slice 3 surfaces it via the
    /// CLI.
    Class(String),
    /// `--code=NAME` — the `E0NNN` / `W0NNN` token a structured
    /// diagnostic reports in its `code` field.
    Code(String),
    /// `<file>.kara.<item>`: a function's effects with their derivation
    /// and its parameters' would-be modes.
    Item { file: String, item: String },
}

/// Output format selector for `karac explain`. Defaults to `Text`
/// (human prose, the existing surface); `--format=json` opts into
/// the machine-consumable shape that line 619's deferred entry asks
/// for. The JSON envelope is documented per command in
/// `src/cli/explain.rs::render_json`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ExplainFormat {
    Text,
    Json,
}

#[derive(Debug)]
pub enum QueryKind {
    Effects,
    Ownership,
    Concurrency,
    /// `karac query affected-by <target>` — call-graph reach query.
    /// Surfaces the call graph (already computed for effect
    /// inference and shared with codegen) as a public JSONL view:
    /// given a function, file, or file:line range, return the
    /// transitive callers, callees, and reaching test functions.
    /// Structural prerequisite for the `karac tdd` `--related` /
    /// `--since` test-selection flags and `karac test --coverage`'s
    /// `coverage_delta` event. See `docs/deferred.md § karac query
    /// affected-by`.
    AffectedBy {
        target: crate::call_graph::TargetSpec,
        tests_only: bool,
        direction: AffectedByDirection,
    },
    /// Whole-file cost-surface aggregator. Unlike the per-function query
    /// kinds above, this one ignores the `function` slot — the static
    /// counts are reported per-function inside the JSON envelope.
    CostSummary,
    /// Walk the program and emit one JSON record per multi-segment
    /// attribute (`#[diagnostic::*]`, `#[karafmt::*]`, …). Tool-facing
    /// read surface for the tool-namespaced-attribute work (v60 item
    /// 37). Also a whole-file kind — the `function` slot is unused.
    /// `tool_prefix` filters the output by first-segment match;
    /// `None` emits every multi-segment attribute.
    Attributes {
        tool_prefix: Option<String>,
    },
    /// Phase-8 stdlib-floor § Compiler queries channel sub-item 3.
    /// Run the full pipeline and collate every `CompilerQuery` from
    /// every phase result into a single JSON report. Whole-file kind
    /// — the `function` slot is unused. v1 ships an empty array when
    /// no phase populates queries yet; the surface lands so external
    /// tooling can integrate against `karac query queries` without
    /// waiting for catalogue entries.
    Queries,
    /// Phase-7-codegen.md line 97 + `design.md § Compiler Query API
    /// — karac query monomorphization`. Walks the typechecker's
    /// per-call-site type-arg table (`call_type_subs`) and emits one
    /// JSON record per generic function with its distinct
    /// `(T1..Tk)` tuples. Whole-file kind — the `function` slot is
    /// unused.
    Monomorphization,
}

/// Direction filter for `karac query affected-by`. Default `All`
/// emits both `callers` and `callees`; `Callers` skips the callees
/// array (still always emits `tests`, which derives from callers
/// independently); `Callees` skips both `callers` and `tests`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AffectedByDirection {
    Callers,
    Callees,
    All,
}

/// `karac lint --list` (B-2026-10-30-22): every lint the registry knows,
/// with its default level, then the core rules, which take no level.
fn print_lint_list(output: OutputMode) {
    let lints = crate::lints::STARTER_LINTS;
    if output != OutputMode::Text {
        let entries: Vec<String> = lints
            .iter()
            .map(|l| {
                format!(
                    "{{\"name\":{},\"default_level\":{},\"description\":{}}}",
                    json_string(l.name),
                    json_string(l.default_level.as_attr_name()),
                    json_string(l.description),
                )
            })
            .collect();
        let rules: Vec<String> = crate::lints::CORE_RULE_LINTS
            .iter()
            .map(|r| json_string(r))
            .collect();
        println!(
            "{{\"lints\":[{}],\"core_rules\":[{}]}}",
            entries.join(","),
            rules.join(",")
        );
        return;
    }
    // Written through one lock with write errors ignored, so `karac lint
    // --list | head` stops quietly instead of panicking on the closed pipe.
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    let width = lints.iter().map(|l| l.name.len()).max().unwrap_or(0);
    let _ = writeln!(out, "{:width$}  DEFAULT  DESCRIPTION", "LINT");
    for l in lints {
        let description = l
            .description
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let _ = writeln!(
            out,
            "{:width$}  {:7}  {}",
            l.name,
            l.default_level.as_attr_name(),
            description
        );
    }
    let _ = writeln!(
        out,
        "\nSet a level with `#[allow(name)]`, `#[warn(name)]`, `#[deny(name)]` or `#[expect(name)]` on an item,\n\
         `-A name` / `-W name` / `-D name` on the command line, or `[lints]` in kara.toml.\n\
         Core rules, errors under `karac check` that no level lowers: {}.",
        crate::lints::CORE_RULE_LINTS.join(", ")
    );
}

// ── Command Execution ───────────────────────────────────────────

pub fn execute(cmd: Command) {
    match cmd {
        Command::Help => print_help(),
        Command::Version => println!("karac {}", crate::karac_version_string()),
        Command::Run {
            file,
            output,
            sequential,
            manifest_override,
            no_manifest,
            lint_overrides,
            timeout,
            interp,
            program_args,
        } => run_v2::cmd_run_either(
            &file,
            output,
            sequential,
            manifest_override.as_deref(),
            no_manifest,
            lint_overrides,
            timeout,
            interp,
            &program_args,
        ),
        Command::RunExample {
            name,
            output,
            sequential,
            lint_overrides,
        } => cmd_run_example(&name, output, sequential, lint_overrides),
        Command::Check {
            file,
            output,
            profiles,
            targets,
            platforms,
            concurrency_report,
            simd_report,
            lint_overrides,
        } => cmd_check(
            &file,
            output,
            profiles,
            targets,
            platforms,
            concurrency_report,
            simd_report,
            lint_overrides,
        ),
        Command::Build {
            file,
            output,
            concurrency_report,
            simd_report,
            offline,
            enable_hot_swap,
            no_proxy,
            target,
            bindings,
            target_cpu,
            target_features,
            wasm_threads,
            monomorphization_budget,
            release,
            crate_type,
            out_path,
            lint_overrides,
        } => build_v2::cmd_build_v2_file(
            &file,
            build_v2::BuildArgs {
                output,
                offline,
                no_proxy,
                concurrency_report,
                simd_report,
                enable_hot_swap,
                target: target.as_deref(),
                bindings,
                target_cpu: target_cpu.as_deref(),
                target_features: target_features.as_deref(),
                wasm_threads,
                monomorphization_budget,
                release,
                crate_type,
                out_path: out_path.as_deref(),
                lint_overrides,
            },
        ),
        Command::CheckProject {
            output,
            concurrency_report,
            simd_report,
            lint_overrides,
            target,
            targets,
            platforms,
        } => cmd_check_project(
            output,
            concurrency_report,
            simd_report,
            lint_overrides,
            target.as_deref(),
            targets.as_deref(),
            platforms.as_deref(),
        ),
        Command::BuildProject {
            output,
            offline,
            enable_hot_swap,
            no_proxy,
            target,
            bindings,
            target_cpu,
            target_features,
            wasm_threads,
            release,
            crate_type,
            out_path,
            lint_overrides,
        } => build_v2::cmd_build_v2_project(build_v2::BuildArgs {
            output,
            offline,
            no_proxy,
            concurrency_report: false,
            simd_report: false,
            enable_hot_swap,
            target: target.as_deref(),
            bindings,
            target_cpu: target_cpu.as_deref(),
            target_features: target_features.as_deref(),
            wasm_threads,
            monomorphization_budget: Default::default(),
            release,
            crate_type,
            out_path: out_path.as_deref(),
            lint_overrides,
        }),
        Command::Query {
            kind,
            file,
            function,
        } => cmd_query(kind, &file, &function),
        Command::Fmt {
            paths,
            check,
            write,
        } => cmd_fmt(&paths, check, write),
        Command::Debug { input, output } => cmd_debug(&input, output),
        Command::Fix {
            file: Some(file),
            dry_run,
            lint_overrides,
        } => cmd_fix(&file, dry_run, &lint_overrides),
        Command::Fix {
            file: None,
            dry_run,
            lint_overrides,
        } => cmd_fix_project(dry_run, &lint_overrides),
        Command::Init {
            directory,
            template,
            force,
        } => cmd_init(directory, template, force),
        Command::Test {
            filter,
            all,
            interp,
        } => test_v2::cmd_test_v2(filter, all, interp),
        Command::Repl { auto_clone, interp } => {
            // `--interp` is what v2 does already: cells run on the MIR
            // interpreter.
            crate::repl::run_with_options(crate::repl::ReplOptions { auto_clone, interp })
        }
        Command::Doc {
            std: false,
            out: None,
        } => cmd_doc(),
        Command::Doc { std, out } => cmd_doc_std(std, out),
        Command::Clean { global } => cmd_clean(global),
        Command::Cache { sub, output } => cmd_cache(sub, output),
        Command::Install { spec } => cmd_install(&spec),
        Command::Vendor { no_proxy } => cmd_vendor(no_proxy),
        Command::Update {
            package,
            output,
            no_proxy,
        } => cmd_update(package.as_deref(), output, no_proxy),
        Command::Resolve {
            output,
            offline,
            no_proxy,
        } => cmd_resolve(output, offline, no_proxy),
        Command::Explain { target, format } => explain::render(&target, format),
        Command::LintList { output } => print_lint_list(output),
        Command::Catalog { file } => cmd_catalog(&file),
        Command::Migrate {
            type_name,
            apply,
            force,
            file,
            atomic,
        } => cmd_migrate(&type_name, apply, force, file.as_deref(), atomic),
    }
}

fn cmd_catalog(filename: &str) {
    let source = read_source(filename);
    let pipeline = Pipeline::new(filename, &source);
    // Catalog is a pure AST walk over signatures — name resolution
    // failures (unknown types in a half-written file, undeclared
    // effect resources, etc.) don't affect the per-item shape we
    // surface. Gate on parse only so external tooling can index a
    // file even when resolve / typecheck would later flag unrelated
    // issues. Parse failures still hard-fail because a half-parsed
    // item has no faithful signature to emit.
    if pipeline.has_parse_errors() {
        print_text_diagnostics(&pipeline);
        process::exit(1);
    }
    let out = crate::catalog::render(&pipeline.parsed.program, filename);
    if !out.is_empty() {
        // `render` already terminates the last record with `\n`; print as-is.
        print!("{out}");
    }
}

// ── Read Source ──────────────────────────────────────────────────

fn read_source(filename: &str) -> String {
    match fs::read_to_string(filename) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: cannot read '{filename}': {e}");
            process::exit(1);
        }
    }
}

// ── Pipeline Phases ─────────────────────────────────────────────

struct Pipeline {
    filename: String,
    /// Items `target::filter_inactive_items` stripped because their
    /// `#[target(...)]` spec excludes the target of THIS pass — name →
    /// rendered spec. Kept so a single-target check can say so
    /// (B-2026-08-05-29): a stripped body is never parsed into any pass, so
    /// `check` reports "All checks passed" over source it did not examine,
    /// and the author has no way to tell that from source it did. The
    /// resolver gets the same map for its reference-site "not available on
    /// target X" diagnostic; this copy exists because that one only fires
    /// when something CALLS the gated item.
    target_skipped: std::collections::HashMap<String, String>,
    /// The exact text `parse` consumed, when there was one. Span-driven lints
    /// need the author's own spelling, and `filename` is NOT always a readable
    /// path — project mode labels its hand-built super-program with the
    /// package NAME and has no single source text at all. Re-reading
    /// `filename` from disk instead is what broke every project build
    /// (B-2026-08-04-7). `None` means "no single source": source-text lints
    /// skip rather than slice into a stand-in string.
    source: Option<String>,
    parsed: ParseResult,
    /// B-2026-08-13-12 — will this program's checks be followed by CODEGEN?
    ///
    /// `false` only for `karac run --interp`, whose backend is the tree-walk
    /// interpreter. The `chained_field_receiver` lint reports a codegen
    /// deferral, and the interpreter accepts that shape — erroring there would
    /// take away a working execution path to warn about one that was never
    /// used. Every other entry point (check, build, `run` on the JIT) is
    /// codegen-bound and keeps the gate.
    codegen_bound: bool,
    resolved: Option<ResolveResult>,
    typed: Option<TypeCheckResult>,
    effects: Option<EffectCheckResult>,
    ownership: Option<OwnershipCheckResult>,
    concurrency: Option<ConcurrencyAnalysis>,
    provider_escape: Option<Vec<crate::provider_escape::EscapeError>>,
    /// Phase-7-codegen.md line 308 slice 5a: `#[require_simd]` violations —
    /// one per `Vector[T, N]` op that would scalarize on the target inside a
    /// `#[require_simd]` function. Populated by [`Pipeline::simd_check`] after
    /// `typecheck` (depends only on `expr_types`); merged into the final error
    /// count + diagnostic output alongside the other post-typecheck checkers.
    /// A hard error: a function asking for the no-scalarization guarantee must
    /// not silently fall back. The interpreter path (`karac run`) does not
    /// enforce it — the tree-walker never vectorizes, so the guarantee is
    /// vacuous there; it is a codegen/`check` surface.
    simd_errors: Option<Vec<crate::simd_report::SimdFinding>>,
    /// Comptime fold diagnostics (`E_COMPTIME_PANIC` /
    /// `E_COMPTIME_NON_FOLDABLE_RESULT` / `E_COMPTIME_ITER_LIMIT_EXCEEDED`).
    /// Populated by [`Pipeline::lower`], which runs the comptime fold pass
    /// (`crate::comptime`, substrate 1) right after operator lowering so the
    /// AST every downstream phase consumes already has each `comptime { ... }`
    /// block replaced by its folded constant. Merged into the final error
    /// count + diagnostic output alongside the other post-typecheck checkers.
    comptime_errors: Option<Vec<crate::comptime::ComptimeError>>,
    profile: crate::manifest::CompileProfile,
    /// Per-profile `[profile]`-table knob carrier from the manifest. Carries
    /// the active profile plus any typed knobs; threaded into the effect
    /// checker at [`Pipeline::effectcheck`]. Its `.profile` is kept aligned
    /// with `profile` (which per-target overrides may rewrite) at the point
    /// of use. Defaulted in [`Pipeline::new`]; populated from
    /// `Manifest::profile_config` by the per-subcommand entry points.
    profile_config: crate::manifest::ProfileConfig,
    /// Build-wide lint level overrides from CLI flags
    /// (`-A NAME` / `-W NAME` / `-D NAME` / `-F NAME` / `-D warnings`).
    /// Slice 4b polish. Defaulted empty in [`Pipeline::new`]; the
    /// per-subcommand entry points set this via
    /// [`Pipeline::with_lint_overrides`] from the parsed
    /// [`crate::cli::args`] flags. Threaded into [`Pipeline::typecheck`]
    /// via [`crate::typecheck_with_lint_overrides`].
    lint_overrides: crate::lints::CliLintOverrides,
    /// v2 core rules (`docs/core-semantics.md`) as errors: use after move
    /// (§3.2, C1), moving out of a borrowed place (§3.7, C3) and implicit RC
    /// (§6.4, C7). Set by `karac check` and `karac fix` only. `build` and `run`
    /// keep the legacy rules for now, so their output stays usable as the
    /// old-behaviour oracle while the v2 middle end is built (the redesign's
    /// M0 default, 2026-10-06).
    strict_core: bool,
    /// The program's types renamed apart from ones the compiler spells, as
    /// `(new, old)` ([`Self::strict_core`]).
    renames: Vec<(String, String)>,
    /// B-2026-10-12-23 — when `Some(n)`, the parsed text is the user's `n`
    /// bytes followed by the Kāra library (`mir::lower::library_source`), the
    /// program the MIR pipeline checks; diagnostics past `n` are the
    /// library's own and are dropped.
    library_len: Option<usize>,
    /// The appended library's function names, as the effect checker keys
    /// them (`f`, `Type.method`, `Trait.method`), kept out of the report.
    pub(super) library_fns: std::collections::HashSet<String>,
    /// The program's imports of gated library modules (`std.path`), as the
    /// dotted path and the import's span, read before the splice removes
    /// them: an error in a spliced item is reported there (B-2026-10-15-107).
    gated_imports: Vec<(String, crate::token::Span)>,
    /// The program's own text, before [`Self::with_library`] appends the
    /// library, for the MIR borrow check ([`Self::mir_borrow_errors`]).
    user_source: Option<String>,
    /// What `library_source` made of [`Self::user_source`], the text the
    /// library prune and the parse saw, so the MIR borrow check reuses it
    /// rather than building it again (B-2026-11-09-28).
    library_text: Option<(String, usize)>,
    /// The program as type-checked, before [`Self::lower`] rewrites its
    /// operators, for the MIR checks ([`Self::mir_borrow_errors`]).
    mir_program: Option<crate::ast::Program>,
    /// The library methods [`crate::mir::library_prune`] removed from the
    /// appended library, for the typechecker.
    library_pruned: Option<crate::mir::library_prune::Pruned>,
    /// Whether [`Self::with_library`] drops the library items the program
    /// cannot reach. Editor completion keeps them all: it lists what the
    /// program could call next, not what it calls.
    prune_library: bool,
    /// The library's bodies, when [`Self::with_library`] kept them: resolved
    /// and type-checked with the program, then set aside for the passes after
    /// (B-2026-10-31-16), whose findings in the library are dropped.
    library_bodies: LibraryBodiesState,
}

/// Whether a check over the library keeps its bodies through the passes
/// after type-checking.
#[derive(Default)]
pub(crate) enum LibraryBodiesState {
    /// Emptied before resolving, or no library: nothing to set aside.
    #[default]
    Unchecked,
    /// Kept for resolve and typecheck: the range to set aside after.
    Kept(std::ops::Range<usize>),
    /// Set aside after typecheck, to put back once the checks end.
    Aside(crate::mir::lower::LibraryBodies),
    /// A program with comptime work, before it is resolved: the range to set
    /// aside for the comptime evaluation, the one pass that runs them.
    KeptForComptime {
        /// The sources every program gets.
        sources: std::ops::Range<usize>,
        /// The baked modules after them.
        baked: std::ops::Range<usize>,
    },
    /// Set aside before resolving, for the comptime evaluation.
    ForComptime {
        /// The bodies of the sources every program gets: checked by no pass
        /// of this pipeline, as in a program with no comptime work.
        sources: crate::mir::lower::LibraryBodies,
        /// The baked modules' bodies, when a derive is to be spliced: the
        /// program is resolved and type-checked again after that, and they
        /// are back in it by then, so the passes after read them as they do
        /// in a program with no comptime work.
        baked: Option<crate::mir::lower::LibraryBodies>,
    },
}

impl Pipeline {
    /// A package's combined source copies its dependencies' files in: a
    /// warning in one of them is the dependency author's, who sees it when
    /// checking that package, and the dependent cannot act on it, so the
    /// dependent's commands do not show it, as Cargo caps a dependency's
    /// lints (B-2026-11-24-54). Its errors still stop the command.
    fn in_dependency_offset(&self, offset: usize) -> bool {
        self.profile_config
            .package_effects
            .iter()
            .any(|p| (p.start..p.end).contains(&offset))
    }

    /// [`Self::in_dependency_offset`] for the start of the 1-based `line`.
    fn in_dependency_line(&self, line: usize) -> bool {
        if self.profile_config.package_effects.is_empty() || line == 0 {
            return false;
        }
        let Some(source) = self.source.as_deref() else {
            return false;
        };
        let start = if line == 1 {
            Some(0)
        } else {
            source.match_indices('\n').nth(line - 2).map(|(i, _)| i + 1)
        };
        start.is_some_and(|o| self.in_dependency_offset(o))
    }

    /// Whether a rendered text block is a warning placed in a dependency's
    /// copied file ([`Self::in_dependency_offset`]).
    fn is_dependency_warning_block(&self, block: &str) -> bool {
        if !block.starts_with("warning[") {
            return false;
        }
        let header = block.lines().next().unwrap_or("");
        let key = format!("]: {}:", self.filename);
        let Some(at) = header.find(&key) else {
            return false;
        };
        let rest = &header[at + key.len()..];
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        rest[..digits]
            .parse()
            .is_ok_and(|line| self.in_dependency_line(line))
    }

    fn new(filename: &str, source: &str) -> Self {
        let mut parsed = crate::parse(source);
        source_fixes::complete_parsed(source, &mut parsed);
        Pipeline {
            filename: filename.to_string(),
            target_skipped: std::collections::HashMap::new(),
            source: Some(source.to_string()),
            parsed,
            codegen_bound: true,
            resolved: None,
            typed: None,
            effects: None,
            ownership: None,
            concurrency: None,
            provider_escape: None,
            simd_errors: None,
            comptime_errors: None,
            profile: crate::manifest::CompileProfile::Default,
            profile_config: crate::manifest::ProfileConfig::default(),
            lint_overrides: crate::lints::CliLintOverrides::default(),
            strict_core: false,
            library_len: None,
            library_fns: std::collections::HashSet::new(),
            renames: Vec::new(),
            gated_imports: Vec::new(),
            user_source: None,
            library_text: None,
            mir_program: None,
            library_pruned: None,
            prune_library: true,
            library_bodies: LibraryBodiesState::Unchecked,
        }
    }

    /// Check the program with the Kāra library appended, as the build does,
    /// so a library-only feature (`#[derive(Serialize)]`, `Json`) checks as
    /// it builds (B-2026-10-12-23). `KARAC_CHECK_LIBRARY=0` checks the
    /// program alone, against the checker's built-in library signatures,
    /// except a program using `std.process` or `std.net`, whose v2 surface
    /// is in the library rather than the baked legacy module (B-2026-10-15-6,
    /// B-2026-10-15-18), or serde, which only the library defines.
    /// [`Self::with_library`] keeps the whole library.
    fn whole_library(mut self) -> Self {
        self.prune_library = false;
        self
    }

    fn with_library(mut self) -> Self {
        let Some(src) = self.source.clone() else {
            return self;
        };
        if std::env::var("KARAC_CHECK_LIBRARY").as_deref() == Ok("0")
            && !crate::mir::lower::uses_v2_library_module(&src)
            && !uses_serde(&src)
        {
            return self;
        }
        // A program that does not parse on its own is reported as it is: an
        // unterminated string or comment would run on into the library text.
        if !self.parsed.errors.is_empty() {
            return self;
        }
        let (text, user_len) = crate::mir::lower::library_source(&src);
        self.user_source = Some(src.clone());
        // The prune reads the program's words from the same tokens the parser
        // takes, rather than lexing the library text a second time.
        let (parsed, code) = crate::parse_with_code_text(&text);
        // Which way each Rust heap pops is read from the program's own
        // tokens: the library's would be evidence about heaps it does not
        // have, and `self.back.push(x)` in `collections.kara` made a heap
        // the program named `back` unsure, so `karac fix` stopped at it
        // (kata 2462). The program's text is the prefix of `text`, so the
        // offsets the program-alone parse recorded are the same.
        let heap_sides = std::mem::take(&mut self.parsed.program.rust_heap_ctor_sides);
        let reverse_wraps = std::mem::take(&mut self.parsed.program.rust_reverse_wraps);
        self.parsed = parsed;
        self.parsed.program.rust_heap_ctor_sides = heap_sides;
        self.parsed.program.rust_reverse_wraps = reverse_wraps;
        // The library items the program cannot reach are dropped, as the
        // build drops them (`library_prune`), so they are not checked
        // (B-2026-10-19-21). `KARAC_CHECK_PRUNE=0` keeps them.
        if self.prune_library
            && std::env::var("KARAC_CHECK_PRUNE").as_deref() != Ok("0")
            && crate::mir::library_prune::enabled()
        {
            self.library_pruned = Some(crate::mir::library_prune::prune_code(
                &mut self.parsed.program,
                &code,
                user_len,
            ));
        }
        crate::mir::lower::mark_library_builtins(&mut self.parsed.program, user_len);
        library_closures_take_their_callers_effects(&mut self.parsed.program, user_len);
        // The always-appended sources, not the baked modules after them: a
        // derive or `proto_schema` runs its `comptime` body at check.
        let end = crate::mir::lower::library_sources_end(user_len);
        let library_end = text.len();
        let keep_bodies = std::env::var("KARAC_CHECK_LIBRARY_BODIES").as_deref() == Ok("1");
        if !crate::comptime::has_comptime_work(&self.parsed.program) {
            if keep_bodies {
                self.library_bodies = LibraryBodiesState::Kept(user_len..end);
            } else {
                crate::mir::lower::library_bodies_unchecked(
                    &mut self.parsed.program,
                    user_len..end,
                );
            }
        } else if !keep_bodies {
            // A comptime evaluation runs library bodies (a derive's), and it
            // alone needs them all: they are set aside for it once the
            // rewrites before resolving have run on them
            // ([`Self::resolve_phase`]), and the program is checked against
            // the library's signatures like any other (B-2026-11-22-40).
            // `KARAC_CHECK_LIBRARY_BODIES=1` leaves them in the program,
            // where every pass checks them.
            self.library_bodies = LibraryBodiesState::KeptForComptime {
                sources: user_len..end,
                baked: end..library_end,
            };
        }
        self.parsed.program.library_start = Some(user_len);
        self.library_fns = library_fn_names(&self.parsed.program, user_len);
        // The program's own text is what its diagnostics quote: a type the
        // library source renamed apart (`Field` as `Fiel_`) keeps its length,
        // so every span still lands where it did (B-2026-10-19-35).
        self.library_text = Some((text.clone(), user_len));
        let text = match text.get(user_len..) {
            Some(lib) if src.len() == user_len => format!("{src}{lib}"),
            _ => text,
        };
        self.source = Some(text);
        self.library_len = Some(user_len);
        self
    }

    /// Name a renamed type ([`Self::strict_core`]) in diagnostics as the
    /// program wrote it.
    fn unrename_messages(&mut self) {
        if self.renames.is_empty() {
            return;
        }
        let renames = std::mem::take(&mut self.renames);
        let fix = |m: &mut String| {
            for (new, old) in &renames {
                if m.contains(new.as_str()) {
                    *m = m.replace(new.as_str(), old);
                }
            }
        };
        self.parsed
            .errors
            .iter_mut()
            .for_each(|e| fix(&mut e.message));
        if let Some(r) = self.resolved.as_mut() {
            r.errors.iter_mut().for_each(|e| fix(&mut e.message));
        }
        if let Some(t) = self.typed.as_mut() {
            // The JSON record's `expected` / `got` and a fix-it's text name
            // the type too (B-2026-10-19-35).
            for e in t.errors.iter_mut().chain(t.warnings.iter_mut()) {
                fix(&mut e.message);
                e.expected.iter_mut().chain(e.got.iter_mut()).for_each(&fix);
                if let Some(f) = e.fix_it.as_mut() {
                    fix(&mut f.replacement);
                }
            }
        }
        if let Some(e) = self.effects.as_mut() {
            e.errors.iter_mut().for_each(|e| fix(&mut e.message));
        }
        if let Some(o) = self.ownership.as_mut() {
            o.errors.iter_mut().for_each(|e| fix(&mut e.message));
        }
        self.renames = renames;
    }

    /// Drop every diagnostic that lies in the appended library text.
    ///
    /// A gated module's spliced items have spans of their own, past any
    /// program text ([`crate::prelude::gated_span_base`]). A resolve or type
    /// error in one stops the build, so it is reported, at the program's
    /// import of the module and naming where in the module it is
    /// (B-2026-10-15-107); the module's other diagnostics are dropped like
    /// the appended library's.
    fn drop_library_diagnostics(&mut self) {
        self.relocate_gated_module_errors();
        let n = self
            .library_len
            .unwrap_or_else(|| crate::prelude::gated_span_base(0));
        let user = |s: &crate::token::Span| s.offset < n;
        // A resolve error in an item a derive or a schema generated stops the
        // build, so it is kept too, at the place that asked for the item,
        // which its spans carry; its notes are not the user's (B-2026-10-31-5).
        let generated = crate::comptime::is_spliced;
        let here = "in the code generated here: ";
        // A parse error in the library is kept: the library is fixed text,
        // so one means the library is broken, and the check of the user's
        // program against what did parse would be wrong.
        if let Some(r) = self.resolved.as_mut() {
            r.errors.retain(|e| {
                user(&e.span)
                    || (generated(&e.span) && !crate::resolver::resolve_kind_is_note(&e.kind))
            });
            // Its edits would land in text no file holds.
            for e in r.errors.iter_mut().filter(|e| generated(&e.span)) {
                if !e.message.starts_with(here) {
                    e.message = format!("{here}{}", e.message);
                }
                e.suggestion = None;
                e.replacement = None;
            }
        }
        // A type error there is not kept: check's strict typing asks of a
        // derive's code what the build does not (serde's generated calls
        // carry no `mut` markers), so it would refuse programs that run.
        // Two library impls that overlap are kept, like a parse error: the
        // second was not registered, so a program would see its methods
        // missing with no cause named (B-2026-11-06-6).
        if let Some(t) = self.typed.as_mut() {
            t.errors.retain(|e| {
                user(&e.span)
                    || matches!(e.kind, crate::typechecker::TypeErrorKind::ConflictingImpl)
            });
            for e in t.errors.iter_mut().filter(|e| !user(&e.span)) {
                if !e.message.starts_with("in the standard library: ") {
                    e.message = format!("in the standard library: {}", e.message);
                }
            }
            t.warnings.retain(|e| user(&e.span));
        }
        if let Some(e) = self.effects.as_mut() {
            e.errors.retain(|e| user(&e.span));
        }
        if let Some(o) = self.ownership.as_mut() {
            o.errors.retain(|e| user(&e.span));
        }
        if let Some(v) = self.provider_escape.as_mut() {
            v.retain(|e| user(&e.escape_span));
        }
        if let Some(v) = self.simd_errors.as_mut() {
            v.retain(|e| user(&e.span));
        }
        // A `comptime` error is kept wherever it points: a derive body in the
        // library raises it about the user's type.
        self.dedup_default_copy_diagnostics();
    }

    /// A trait default body copied into N impls is checked once per copy, and
    /// the copies share its spans, so one mistake in it gave N identical
    /// diagnostics. Each is reported once (B-2026-10-28-13).
    fn dedup_default_copy_diagnostics(&mut self) {
        let Some(t) = self.typed.as_mut() else {
            return;
        };
        if t.default_copy_spans.is_empty() {
            return;
        }
        let copies = &t.default_copy_spans;
        let first =
            |span: &crate::token::Span,
             message: &str,
             seen: &mut std::collections::HashSet<(usize, usize, String)>| {
                !copies.contains(&crate::resolver::SpanKey::from_span(span))
                    || seen.insert((span.offset, span.length, message.to_string()))
            };
        let mut seen = std::collections::HashSet::new();
        t.errors.retain(|e| first(&e.span, &e.message, &mut seen));
        let mut seen = std::collections::HashSet::new();
        t.warnings.retain(|e| first(&e.span, &e.message, &mut seen));
        if let Some(o) = self.ownership.as_mut() {
            let mut seen = std::collections::HashSet::new();
            o.errors.retain(|e| first(&e.span, &e.message, &mut seen));
        }
    }

    /// Move each resolve or type error in a gated module's item to the
    /// program's import of that module ([`Self::drop_library_diagnostics`]).
    fn relocate_gated_module_errors(&mut self) {
        let imports = &self.gated_imports;
        let relocate = |span: &mut crate::token::Span, message: &mut String| {
            let Some((path, _)) = crate::prelude::gated_module_at(span.offset) else {
                return;
            };
            let module = path.join(".");
            let Some((_, site)) = imports
                .iter()
                .find(|(p, _)| *p == module)
                .or(imports.first())
            else {
                return;
            };
            *message = format!(
                "{message} (in the library module `{module}` at {}:{}, imported here)",
                span.line, span.column
            );
            *span = *site;
        };
        if let Some(r) = self.resolved.as_mut() {
            for e in &mut r.errors {
                relocate(&mut e.span, &mut e.message);
            }
        }
        if let Some(t) = self.typed.as_mut() {
            for e in &mut t.errors {
                relocate(&mut e.span, &mut e.message);
            }
        }
    }

    /// Report the v2 core rules as errors — see `strict_core`. Call after
    /// [`Self::with_lint_overrides`]: a CLI flag naming `borrow_projection_copy`
    /// still decides that lint's level, and only an unset one becomes `Deny`.
    fn strict_core(mut self) -> Self {
        if self.lint_overrides.legacy_core {
            return self;
        }
        // A program's own type named like one the compiler spells (`Range`
        // for a range literal) is checked under a name of its own, as the
        // build does (B-2026-10-15-41).
        if let Some(src) = &self.source {
            let (text, renames) = crate::mir::lower::rename_compiler_name_shadows(src);
            if !renames.is_empty() {
                self.parsed = crate::parse(&text);
                self.renames = renames;
            }
        }
        // B-2026-10-19-50: Amendment 6 removes `with _`; what it said is now
        // what an unannotated function-typed parameter means (core §12).
        if let Some(src) = &self.source {
            for (span, from) in with_underscore_spans(src) {
                // The fix deletes the annotation and the space before it
                // (B-2026-11-21-73).
                self.parsed.fix_edits.insert(
                    crate::resolver::SpanKey::from_span(&span),
                    crate::resolver::TextEdit {
                        offset: from,
                        length: span.offset + span.length - from,
                        replacement: String::new(),
                    },
                );
                self.parsed.errors.push(crate::parser::ParseError {
                    message: "the `with _` annotation is removed (core semantics §12): a \
                              function's effects are what its body does, and a function-typed \
                              parameter with no effect clause takes the effects of the \
                              argument each caller passes; delete `with _`"
                        .to_string(),
                    span,
                    kind: crate::parser::ParseErrorKind::ReservedSyntax,
                });
            }
        }
        self.strict_core = true;
        self.lint_overrides.strict_core = true;
        self.lint_overrides
            .levels
            .entry("borrow_projection_copy".to_string())
            .or_insert(crate::lints::LintLevel::Deny);
        self
    }

    fn with_lint_overrides(mut self, overrides: crate::lints::CliLintOverrides) -> Self {
        self.lint_overrides = overrides;
        self
    }

    fn has_parse_errors(&self) -> bool {
        !self.parsed.errors.is_empty()
    }

    fn resolve(&mut self) {
        self.resolve_phase();
        // Help that names one determined edit carries it as a fix
        // (B-2026-11-21-72); against the user's text, not the library's.
        if let (Some(source), Some(r)) = (
            self.user_source.as_deref().or(self.source.as_deref()),
            self.resolved.as_mut(),
        ) {
            source_fixes::complete_resolved(source, r);
        }
        self.unrename_messages();
    }

    fn resolve_phase(&mut self) {
        if self.has_parse_errors() {
            return;
        }
        // The three pre-resolve AST rewrites — gated-stdlib splice,
        // `#[target(...)]` stripping, desugar (which also runs the
        // `#[proto_schema]` expansion) — live in one library function so no
        // other driver can run a subset of them. See `lib.rs`
        // `prepare_for_resolve` for what each does and what skipping it costs;
        // the test harnesses go through the same call (B-2026-08-11-34).
        // Against the library, `collect` is the library's (through
        // `FromIterator`), so a non-`Vec` target reaches the checker as
        // written, as it does on the MIR pipeline.
        // `f()?.x` is `(f()?).x` under the v2 check (B-2026-10-14-50).
        if self.strict_core {
            crate::question_chain::postfix_question(&mut self.parsed.program);
        }
        self.gated_imports = self
            .parsed
            .program
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Import(imp) if crate::prelude::is_gated_stdlib_module(&imp.path) => {
                    Some((imp.path.join("."), imp.span))
                }
                _ => None,
            })
            .collect();
        let (target_tombstones, schema_diags) = if self.library_len.is_some() {
            crate::desugar::with_collect_through_from_iterator(|| {
                crate::prepare_for_resolve(&mut self.parsed.program)
            })
        } else {
            crate::prepare_for_resolve(&mut self.parsed.program)
        };
        // D5 (core-semantics §4.1): under the strict check a bare parameter
        // is a borrow. The `own` migration reads the bare spelling, so it
        // runs without the rewrite.
        if self.strict_core
            && crate::d5_params::on()
            && std::env::var_os("KARAC_D5_MIGRATE").is_none()
        {
            crate::d5_params::borrow_bare_params(&mut self.parsed.program);
        }
        // Keep a copy for the check reporter (B-2026-08-05-29). The resolver
        // consumes the map for reference-site diagnostics, which only fire
        // when something CALLS a stripped item; nothing otherwise records
        // that a body went unexamined.
        self.target_skipped = target_tombstones.clone();
        // The `#[proto_schema]` diagnostics (malformed `.proto`, unsupported
        // field types) join the comptime-error channel so they render and gate
        // exactly like the post-resolve fold pass's.
        if !schema_diags.is_empty() {
            self.comptime_errors
                .get_or_insert_with(Vec::new)
                .extend(schema_diags);
        }
        // Single-file mode infers the test-file flag from the filename
        // suffix — multi-module flows route through `resolve_modules`
        // and read it off `Module.is_test_file`. Phase-5-diagnostics
        // line 633 (signature-from-call-site stub) needs the flag set
        // so it fires when `karac check foo_test.kara` surfaces an
        // unresolved-call site.
        let is_test_file = self.filename.ends_with("_test.kara");
        // Checking one file that lives inside a package's `src/` still sees
        // only that file, so its `pub` items may have readers off-screen.
        // Rename fix-its consult this before offering to rewrite a public
        // name (B-2026-07-31-33) — the same blind spot that makes a
        // single-file `karac build` on a package member a refusal.
        let in_package = is_package_member(&self.filename);
        // The rewrites above have run on the library's bodies; from here to
        // the comptime evaluation nothing reads them (B-2026-11-22-40).
        if let LibraryBodiesState::KeptForComptime { sources, baked } = &self.library_bodies {
            let (sources, baked) = (sources.clone(), baked.clone());
            let program = &mut self.parsed.program;
            // The baked modules' bodies come back for the re-check a derive
            // forces; with no derive to splice there is no re-check, and
            // they stay.
            let baked = crate::comptime::has_derives_to_expand(program)
                .then(|| crate::mir::lower::take_library_bodies(program, baked));
            let sources = crate::mir::lower::take_library_bodies(program, sources);
            self.library_bodies = LibraryBodiesState::ForComptime { sources, baked };
            if std::env::var("KARAC_MIR_TIME").as_deref() == Ok("1") {
                eprintln!("[mir-time] library bodies set aside for the comptime evaluation");
            }
        }
        let mut resolver = crate::resolver::Resolver::new(&self.parsed.program);
        if in_package {
            if let Some(name) = std::path::Path::new(&self.filename)
                .file_name()
                .and_then(|n| n.to_str())
            {
                resolver = resolver.with_package_file(name);
            }
        }
        self.resolved = Some(
            resolver
                .with_test_file(is_test_file)
                .with_external_pub_refs(in_package)
                .with_target_tombstones(target_tombstones)
                .with_user_operator_impls(self.strict_core)
                .with_lone_file(self.strict_core && !in_package)
                .with_module_let_refused(self.strict_core)
                .resolve(),
        );
        self.refuse_modules_the_target_lacks();
    }

    /// `std.crypto`'s digests and comparison are runtime natives over `ring`,
    /// which only the native runtime archive carries: on a wasm target the
    /// import is refused here, naming the module and the target, rather than
    /// failing at wasm-ld on an undefined `karac_crypto_mir`
    /// (B-2026-11-16-197; a pure wasm digest is in docs/deferred.md).
    fn refuse_modules_the_target_lacks(&mut self) {
        if !crate::target::active_target_is_wasm() {
            return;
        }
        let Some(r) = self.resolved.as_mut() else {
            return;
        };
        for (path, span) in &self.gated_imports {
            if path == "std.crypto" || path.starts_with("std.crypto.") {
                r.errors.push(crate::resolver::ResolveError {
                    message: format!(
                        "`{path}` is not available on target `{}`: its digests are native \
                         code that only the native runtime carries (docs/library/crypto.md); \
                         build for a native target",
                        crate::target::active_target()
                    ),
                    span: *span,
                    kind: crate::resolver::ResolveErrorKind::UndefinedName,
                    suggestion: None,
                    replacement: None,
                    stub_hint: None,
                });
            }
        }
    }

    fn has_resolve_errors(&self) -> bool {
        // Note-severity resolve diagnostics are not errors — `layout_
        // unassigned_fields` is a spec'd WARNING over DEFINED behaviour, so a
        // program that trips it must still compile (B-2026-08-21-2 follow-up).
        self.resolved.as_ref().is_some_and(|r| {
            r.errors
                .iter()
                .any(|e| !crate::resolver::resolve_kind_is_note(&e.kind))
        })
    }

    /// Hard typecheck errors only — warnings are stored separately in
    /// `TypeCheckResult.warnings` via `type_lint_warning` and are
    /// intentionally non-fatal at the CLI layer. Sibling to
    /// `has_parse_errors` / `has_resolve_errors`; consumed by
    /// `has_fatal_errors` so `cmd_build` stops before codegen when the
    /// typechecker rejected any expression. Without this, a typecheck
    /// error like "no associated function 'from_utf8' on type 'String'"
    /// gets collected silently and the user only sees the downstream
    /// codegen explosion ("no handler for method 'unwrap' on variable
    /// 'parsed'"), which sends them chasing a phantom codegen bug.
    fn has_type_errors(&self) -> bool {
        self.typed.as_ref().is_some_and(|t| !t.errors.is_empty())
    }

    fn typecheck(&mut self) {
        self.typecheck_phase();
        if let (Some(source), Some(t)) = (
            self.user_source.as_deref().or(self.source.as_deref()),
            self.typed.as_mut(),
        ) {
            source_fixes::complete_typed(source, &mut t.errors, &mut t.error_fix_diffs);
            source_fixes::complete_typed(source, &mut t.warnings, &mut t.error_fix_diffs);
        }
        self.unrename_messages();
    }

    fn typecheck_phase(&mut self) {
        if self.resolved.is_none() || self.has_resolve_errors() {
            return;
        }
        // Thread the manifest's `[profile]`-table knob carrier into the
        // typechecker, realigning its active profile with any per-target
        // override (mirrors the effect-checker leg in `effectcheck`). The
        // `panic_on_alloc_failure` knob gates the fallible-alloc rejection
        // passes (phase-8-stdlib-floor items 4–5).
        let mut profile_config = self.profile_config.clone();
        profile_config.profile = self.profile;
        self.parsed.program.renamed_types = self.renames.clone();
        self.typed = Some(if self.library_len.is_some() {
            crate::typecheck_with_lint_overrides_profile_and_library(
                &self.parsed.program,
                self.resolved.as_ref().unwrap(),
                self.lint_overrides.clone(),
                profile_config,
                self.library_pruned.clone(),
            )
        } else {
            crate::typecheck_with_lint_overrides_and_profile(
                &self.parsed.program,
                self.resolved.as_ref().unwrap(),
                self.lint_overrides.clone(),
                profile_config,
            )
        });
        // B-2026-08-03-9 — `map_value_clone_reinsert`. Emitted into
        // `typed.warnings` rather than through a bespoke lint channel so it
        // rides plumbing that already exists: the JSON collector renders
        // `warnings` (with `lint_name` and `fix_it`), and `cmd_fix` applies
        // their fix-its. The lint needs the original source text, since both
        // its same-expression checks and its rewrite reproduce the author's
        // own spelling by span.
        //
        // Read from the text `new` was handed, NOT from `filename` on disk
        // (B-2026-08-04-7): project mode labels its super-program with the
        // package NAME, so re-reading hit `read_source`'s `process::exit(1)`
        // and every `karac build` in a project died with
        // `error: cannot read '<package>'` before codegen. Project mode has no
        // single source text, so the lint sits out there rather than reading
        // spans against a stand-in — project-wide coverage needs the
        // per-module texts and is a follow-up.
        if let (Some(source), Some(typed)) = (self.source.clone(), self.typed.as_mut()) {
            let extra = crate::map_entry_lint::check_map_value_clone_reinsert(
                &self.parsed.program,
                typed,
                &source,
                &self.lint_overrides,
            );
            for finding in extra {
                if crate::map_entry_lint::is_denied(
                    &self.parsed.program,
                    &finding,
                    &self.lint_overrides,
                ) {
                    typed.errors.push(finding);
                } else {
                    typed.warnings.push(finding);
                }
            }
        }
        // B-2026-10-21-56 — `std.regex` and `std.json` items are used through
        // an import; a bare use is an error whose fix-it adds it. Read from
        // the program's own text, ahead of the appended library.
        self.report_missing_library_imports();
        self.widen_redundant_suffix_fixes();
        self.widen_unreachable_arm_fixes();
        self.par_statement_fixes();
        self.report_style_lints();
    }

    /// The style lints (B-2026-11-05-31, `crate::style_lints`), on a
    /// program with no type error, each at the level the attributes around
    /// it give it, else the command line's, else its registry default. An `#[expect]` one fulfils retracts
    /// the typechecker's `unfulfilled_lint_expectation` for it, which was
    /// decided before this pass ran. The fix rides `error_fix_diffs`, keyed by
    /// the diagnostic's span, which `karac fix` and the JSON both read.
    fn report_style_lints(&mut self) {
        use crate::lints::LintLevel;
        let (Some(source), Some(typed)) = (self.source.as_deref(), self.typed.as_mut()) else {
            return;
        };
        // Style comes after correctness: a program with a type error gets
        // its fixes first, and these on the next run.
        let own_len = self.library_len.unwrap_or(source.len());
        if typed.errors.iter().any(|e| e.span.offset < own_len) {
            return;
        }
        let hits = crate::style_lints::style_hits(
            &self.parsed.program,
            typed,
            self.resolved.as_ref(),
            source,
        );
        for hit in hits {
            if hit.edits.iter().any(|e| e.offset + e.length > own_len) {
                continue;
            }
            let default = crate::lints::lint_by_name(hit.lint)
                .map_or(LintLevel::Warn, |info| info.default_level);
            let attribute = crate::typechecker::attribute_lint_level_at(
                &self.parsed.program,
                &hit.span,
                hit.lint,
            );
            let level = if self.lint_overrides.is_forbidden(hit.lint) {
                LintLevel::Deny
            } else if let Some(ov) = &attribute {
                ov.level
            } else {
                self.lint_overrides
                    .level_for(hit.lint, default)
                    .unwrap_or(default)
            };
            match level {
                LintLevel::Allow => continue,
                LintLevel::Expect => {
                    if let Some(ov) = attribute {
                        let named = format!("`{}`", hit.lint);
                        let unfulfilled = |w: &crate::typechecker::TypeError| {
                            w.kind == crate::typechecker::TypeErrorKind::UnfulfilledLintExpectation
                                && w.span == ov.span
                                && w.message.contains(&named)
                        };
                        typed.warnings.retain(|w| !unfulfilled(w));
                        typed.errors.retain(|w| !unfulfilled(w));
                    }
                    continue;
                }
                LintLevel::Warn | LintLevel::Deny => {}
            }
            let entry = crate::typechecker::TypeError {
                message: hit.message,
                span: hit.span,
                kind: crate::typechecker::TypeErrorKind::StyleLint,
                lint_name: Some(hit.lint.to_string()),
                fix_it: None,
                class: Some(crate::diagnostic_class::DiagnosticClass::LintWarning),
                expected: None,
                got: None,
                help: None,
            };
            typed
                .error_fix_diffs
                .insert(crate::resolver::SpanKey::from_span(&hit.span), hit.edits);
            if level == LintLevel::Deny {
                typed.errors.push(entry);
            } else {
                typed.warnings.push(entry);
            }
        }
    }

    /// `unused_effect` (B-2026-10-30-22): report each candidate the effect
    /// checker found at the level the function's or its `impl` block's
    /// attribute gives the lint, else the command line's and the manifest's,
    /// else allowed. The fix writes the clause without the unused effects,
    /// and takes the space before a clause it removes whole.
    fn report_unused_effects(&mut self) {
        use crate::lints::LintLevel;
        let (Some(effects), Some(typed)) = (self.effects.as_ref(), self.typed.as_mut()) else {
            return;
        };
        let name = crate::effectchecker::unused_effect::LINT_NAME;
        for u in &effects.unused_effects {
            let level = u.source_level.unwrap_or_else(|| {
                self.lint_overrides
                    .level_for(name, LintLevel::Allow)
                    .unwrap_or(LintLevel::Allow)
            });
            if matches!(level, LintLevel::Allow | LintLevel::Expect) {
                continue;
            }
            let fix_it = u.replacement.as_ref().map(|replacement| {
                let mut span = u.clause;
                if replacement.is_empty() {
                    let gap = self
                        .source
                        .as_deref()
                        .and_then(|src| src.get(..span.offset))
                        .map_or(0, |before| before.len() - before.trim_end().len());
                    span.offset -= gap;
                    span.length += gap;
                }
                crate::typechecker::FixIt {
                    span,
                    replacement: replacement.clone(),
                }
            });
            let names: Vec<String> = u.unused.iter().map(|e| format!("`{e}`")).collect();
            let entry = crate::typechecker::TypeError {
                message: format!(
                    "`{}` declares {} but never performs {}; remove {} from its `with` clause",
                    u.function,
                    names.join(", "),
                    if names.len() == 1 { "it" } else { "them" },
                    if names.len() == 1 { "it" } else { "them" },
                ),
                span: u.clause,
                kind: crate::typechecker::TypeErrorKind::TypeMismatch,
                lint_name: Some(name.to_string()),
                fix_it,
                class: Some(crate::diagnostic_class::DiagnosticClass::LintWarning),
                expected: None,
                got: None,
                help: None,
            };
            if level == LintLevel::Deny {
                typed.errors.push(entry);
            } else {
                typed.warnings.push(entry);
            }
        }
    }

    /// `unused_mut` (design.md § Built-in lints, B-2026-11-09-55): each
    /// `let mut` the ownership pass saw nothing write, at the level the
    /// function's or `impl` block's attribute gives the lint, else the
    /// command line's and the manifest's, else warn. The fix deletes `mut`
    /// and the space after it; a `let` whose text is not `let mut ...` (one
    /// the compiler wrote) is not reported.
    fn report_unused_muts(&mut self) {
        use crate::lints::LintLevel;
        let user = self
            .library_len
            .unwrap_or_else(|| crate::prelude::gated_span_base(0));
        let (Some(own), Some(typed), Some(src)) = (
            self.ownership.as_ref(),
            self.typed.as_mut(),
            self.user_source.as_deref().or(self.source.as_deref()),
        ) else {
            return;
        };
        // An error leaves the walk that found the writes incomplete, and its
        // fix may be the write (`add(v)` becomes `add(mut v)`), so the lint
        // waits for a program with none.
        let mut errs = self
            .parsed
            .errors
            .iter()
            .map(|e| e.span.offset)
            .chain(
                self.resolved
                    .iter()
                    .flat_map(|r| r.errors.iter().map(|e| e.span.offset)),
            )
            .chain(typed.errors.iter().map(|e| e.span.offset))
            .chain(own.errors.iter().map(|e| e.span.offset));
        if errs.any(|at| at < user) {
            return;
        }
        for u in &own.unused_muts {
            if u.let_span.offset >= user {
                continue;
            }
            // The innermost attribute naming the lint: the statement's, the
            // statements around it, then the function's and its `impl`
            // block's, as `deprecated` and the style lints read it
            // (B-2026-11-13-26).
            let attribute = crate::typechecker::attribute_lint_level_at(
                &self.parsed.program,
                &u.let_span,
                "unused_mut",
            );
            let level = if self.lint_overrides.is_forbidden("unused_mut") {
                LintLevel::Deny
            } else if let Some(ov) = &attribute {
                ov.level
            } else {
                u.source_level.unwrap_or_else(|| {
                    self.lint_overrides
                        .level_for("unused_mut", LintLevel::Warn)
                        .unwrap_or(LintLevel::Warn)
                })
            };
            if level == LintLevel::Expect {
                // The `#[expect]` is fulfilled, which the typechecker could
                // not know when it reported it unfulfilled.
                if let Some(ov) = attribute {
                    let unfulfilled = |w: &crate::typechecker::TypeError| {
                        w.kind == crate::typechecker::TypeErrorKind::UnfulfilledLintExpectation
                            && w.span == ov.span
                            && w.message.contains("`unused_mut`")
                    };
                    typed.warnings.retain(|w| !unfulfilled(w));
                    typed.errors.retain(|w| !unfulfilled(w));
                }
                continue;
            }
            if level == LintLevel::Allow {
                continue;
            }
            let Some(rest) = src.get(u.let_span.offset..) else {
                continue;
            };
            let Some(after_let) = rest.strip_prefix("let") else {
                continue;
            };
            let ws = after_let.len() - after_let.trim_start().len();
            let Some(after_mut) = after_let[ws..].strip_prefix("mut") else {
                continue;
            };
            let gap = after_mut.len() - after_mut.trim_start().len();
            if ws == 0 || gap == 0 {
                continue;
            }
            let mut_at = u.let_span.offset + 3 + ws;
            let mut_span = crate::token::Span {
                line: u.let_span.line,
                column: u.let_span.column + 3 + ws,
                offset: mut_at,
                length: 3,
            };
            let names: Vec<String> = u.names.iter().map(|n| format!("`{n}`")).collect();
            let (subject, verb) = if names.len() == 1 {
                (names[0].clone(), "is")
            } else {
                (names.join(", "), "are")
            };
            let entry = crate::typechecker::TypeError {
                message: format!(
                    "{subject} {verb} never written, assigned through or borrowed as `mut`, \
                     so the `let` needs no `mut`"
                ),
                span: mut_span,
                kind: crate::typechecker::TypeErrorKind::StyleLint,
                lint_name: Some("unused_mut".to_string()),
                fix_it: Some(crate::typechecker::FixIt {
                    span: crate::token::Span {
                        length: 3 + gap,
                        ..mut_span
                    },
                    replacement: String::new(),
                }),
                class: Some(crate::diagnostic_class::DiagnosticClass::LintWarning),
                expected: None,
                got: None,
                help: None,
            };
            if level == LintLevel::Deny {
                typed.errors.push(entry);
            } else {
                typed.warnings.push(entry);
            }
        }
    }

    /// B-2026-10-21-56 — `std.regex` and `std.json` items are used through an
    /// import; a bare use is an error whose fix-it adds it. Read from the
    /// program's own text, ahead of the appended library.
    fn report_missing_library_imports(&mut self) {
        if !self.strict_core {
            return;
        }
        if let (Some(source), Some(typed)) = (
            self.user_source.clone().or_else(|| self.source.clone()),
            self.typed.as_mut(),
        ) {
            typed
                .errors
                .extend(crate::library_imports::missing_library_imports_in(
                    &source,
                    &self.profile_config.import_points,
                ));
        }
    }

    /// B-2026-08-22-25 — extend each `redundant_suffix` deletion back over the
    /// `_` that attaches the suffix to the digits.
    ///
    /// The producer (`warn_redundant_suffix`) derives the span as the last
    /// `suffix.len()` bytes of the literal token, which is right for `42i64`
    /// and one character short for `0_i64` — `karac fix` turned that into
    /// `0_`, leaving a separator whose only reason to exist was the suffix
    /// just deleted. Cosmetic (`0_` still lexes and evaluates to `0`), but
    /// `karac fix` is the primary fix path the Mend loop tells authors to
    /// trust, and syntax nobody would write undermines exactly that.
    ///
    /// IT IS FIXED HERE, NOT AT THE PRODUCER, because the producer cannot see
    /// the source: `typecheck(program, resolve_result)` takes no text, the
    /// token carries a numeric VALUE plus a suffix rather than the author's
    /// digits, and threading source through every caller for a trailing
    /// underscore is not a trade worth making. This is the same spot, and the
    /// same `self.source` field, that the `map_value_clone_reinsert` lint
    /// above already uses for the same reason — its doc calls it "the author's
    /// own spelling". Refining here also serves BOTH consumers at once:
    /// `karac fix` and the `--output=json` `fix_it` object read the one span
    /// this corrects, so an editor applying the published edit gets the same
    /// result as the CLI.
    ///
    /// An underscore directly abutting the suffix can only be the suffix
    /// separator — a digit separator has a digit after it — so walking back
    /// over the run cannot eat anything meaningful.
    fn widen_redundant_suffix_fixes(&mut self) {
        let (Some(source), Some(typed)) = (self.source.as_ref(), self.typed.as_mut()) else {
            return;
        };
        let bytes = source.as_bytes();
        for warn in &mut typed.warnings {
            if warn.kind != crate::typechecker::TypeErrorKind::RedundantSuffix {
                continue;
            }
            let Some(fix) = warn.fix_it.as_mut() else {
                continue;
            };
            let mut start = fix.span.offset;
            while start > 0 && bytes.get(start - 1) == Some(&b'_') {
                start -= 1;
            }
            fix.span.length += fix.span.offset - start;
            fix.span.offset = start;
        }
    }

    /// The comma form of a `par` block written as statements (core-semantics
    /// §11.1): each branch statement's `;` becomes a `,`, and a block branch
    /// with none (`{ v.push(1); }`) gets one after it. When a branch is a
    /// `let`, the block's value is bound to the tuple of the branches'
    /// patterns, `let (a, b) = par { f(), g() };` (`_` for a branch that is an
    /// expression), so its names stay in scope after the block; that needs
    /// the `par` to start its statement. The typechecker records the spans;
    /// the text is read from the source here (B-2026-11-16-182).
    fn par_statement_fixes(&mut self) {
        let (Some(source), Some(typed)) = (self.source.as_ref(), self.typed.as_mut()) else {
            return;
        };
        let branches = std::mem::take(&mut typed.par_stmt_branches);
        for (key, (block, spans, tail)) in branches {
            if !typed
                .errors
                .iter()
                .any(|e| crate::resolver::SpanKey::from_span(&e.span) == key && e.fix_it.is_none())
            {
                continue;
            }
            if let Some(edits) = par_comma_form(source, &block, &spans, tail) {
                typed.error_fix_diffs.insert(key, edits);
            }
        }
    }

    /// An unreachable arm's fix deletes from the end of the arm before it,
    /// which is always well-formed but leaves a comment on that arm's line
    /// at the mercy of the cut. When the arm has its lines to itself (only
    /// indentation before it, only a `,` after it), delete those lines
    /// instead, so what surrounds the arm is untouched.
    fn widen_unreachable_arm_fixes(&mut self) {
        let (Some(source), Some(typed)) = (self.source.as_ref(), self.typed.as_mut()) else {
            return;
        };
        let bytes = source.as_bytes();
        for warn in &mut typed.warnings {
            if warn.kind != crate::typechecker::TypeErrorKind::UnreachableArm {
                continue;
            }
            let Some(fix) = warn.fix_it.as_mut() else {
                continue;
            };
            let arm_start = warn.span.offset;
            let arm_end = fix.span.offset + fix.span.length;
            if arm_start > arm_end || arm_end > bytes.len() {
                continue;
            }
            let line_start = source[..arm_start].rfind('\n').map_or(0, |i| i + 1);
            if !source[line_start..arm_start].trim().is_empty() {
                continue;
            }
            let skip_blank = |mut i: usize| {
                while matches!(bytes.get(i), Some(b' ' | b'\t' | b'\r')) {
                    i += 1;
                }
                i
            };
            let mut after = skip_blank(arm_end);
            if bytes.get(after) == Some(&b',') {
                after = skip_blank(after + 1);
            }
            if bytes.get(after) != Some(&b'\n') {
                continue;
            }
            fix.span.offset = line_start;
            fix.span.length = after + 1 - line_start;
        }
    }

    /// Apply the operator-lowering pass. Runs after typecheck (uses inferred
    /// operand types) and before any downstream phase that consumes the AST
    /// (effectcheck / ownership / interpreter / codegen).
    fn lower(&mut self) {
        if self.typed.is_none() {
            return;
        }
        // The MIR checks lower the program as type-checked, before this pass
        // rewrites its operators, so check keeps that copy for them
        // (B-2026-10-19-21). A program with comptime work is re-checked once
        // its derives are spliced, below, and keeps the copy from there.
        // `KARAC_CHECK_SHARED_FRONT=0` is an internal switch, the control arm
        // of the tests that pin this sharing: it is no part of the command
        // line's surface and may go without notice.
        let keep_mir_copy = self.strict_core
            && self.library_len.is_some()
            && std::env::var("KARAC_CHECK_SHARED_FRONT").as_deref() != Ok("0")
            && std::env::var("KARAC_CHECK_MIR").as_deref() != Ok("0");
        if keep_mir_copy && !crate::comptime::has_comptime_work(&self.parsed.program) {
            // A UFCS call is the receiver form there too, as the build
            // frontend reads it (B-2026-11-04-8).
            let mut program = self.parsed.program.clone();
            if let Some(typed) = self.typed.as_ref() {
                crate::lowering::rewrite_ufcs(&mut program, &typed.ufcs_calls);
            }
            self.mir_program = Some(program);
        }
        // On the library (the v2 pipeline), comptime work runs on the MIR
        // interpreter before the operators are lowered, and the program it
        // leaves is checked again (B-2026-10-22-20).
        let on_mir = self.library_len.is_some();
        // `#[derive(X)]` expansion (B-2026-07-08-15 Layer 1): a derive SPLICES
        // new items (methods/impls) into the program. Those generated bodies
        // must be name-resolved and typechecked so codegen's span-keyed side-
        // tables (element types of un-annotated locals, `let b = self.make()`
        // where `make` returns a `Vec`, etc.) are populated — otherwise codegen
        // fails dispatch ("no handler for method 'push' on variable 'v'"). So
        // when derives are present, fold+expand FIRST, then RE-RESOLVE and
        // RE-TYPECHECK the mutated program, then operator-lower. Pure
        // `comptime { … }`-block folding adds no items and keeps the original
        // lower→fold order (no re-typecheck cost). This runs in `lower()` so
        // every path that lowers (check / build / run) gets it uniformly.
        // A program the first pass refused is not evaluated: the re-check
        // below replaces that pass, so an error inside a `comptime` block
        // (`P.derives()` with no trait name) was dropped, and check passed
        // a program the build refuses at its first type error, before any
        // comptime work (B-2026-11-20-101). A `#[derive]` is evaluated
        // regardless: until it splices its items, a use of them is an error
        // of the first pass that the re-check answers.
        let refused =
            self.has_type_errors() && !crate::comptime::has_derives_to_expand(&self.parsed.program);
        if refused {
            crate::lower(&mut self.parsed.program, self.typed.as_ref().unwrap());
        } else if crate::comptime::has_derives_to_expand(&self.parsed.program)
            || (on_mir && crate::comptime::has_comptime_work(&self.parsed.program))
        {
            let typed = self.typed.take().unwrap();
            let evaluation = std::time::Instant::now();
            let fold_errors = if on_mir {
                let mut profile_config = self.profile_config.clone();
                profile_config.profile = self.profile;
                let (overrides, pruned) =
                    (self.lint_overrides.clone(), self.library_pruned.clone());
                let (sources, baked) = match std::mem::take(&mut self.library_bodies) {
                    LibraryBodiesState::ForComptime { sources, baked } => (Some(sources), baked),
                    other => {
                        self.library_bodies = other;
                        (None, None)
                    }
                };
                let bodies: Vec<&crate::mir::lower::LibraryBodies> =
                    sources.iter().chain(baked.iter()).collect();
                let errors = crate::comptime::evaluate_on_mir(
                    &mut self.parsed.program,
                    &typed,
                    "",
                    false,
                    &bodies,
                    &|p, r| {
                        crate::typecheck_with_lint_overrides_profile_and_library(
                            p,
                            r,
                            overrides.clone(),
                            profile_config.clone(),
                            pruned.clone(),
                        )
                    },
                );
                // The baked modules' bodies are in the program the re-check
                // below reads, as they are in a program with no derive.
                if let Some(baked) = baked {
                    crate::mir::lower::restore_library_bodies(&mut self.parsed.program, baked);
                }
                errors
            } else {
                crate::comptime::evaluate(&mut self.parsed.program, &typed)
            };
            self.comptime_errors
                .get_or_insert_with(Vec::new)
                .extend(fold_errors);
            // Its share of the `check lower` phase, which the re-check below
            // takes the rest of.
            if std::env::var("KARAC_MIR_TIME").as_deref() == Ok("1") {
                let ms = evaluation.elapsed().as_secs_f64() * 1e3;
                eprintln!("[mir-time] {:<24} {ms:8.1} ms", "check evaluate");
            }
            // The spliced items get ids of their own, as the MIR front end
            // gives them, so the MIR checks can lower this program rather
            // than expand the derives a second time (B-2026-11-21-91).
            if on_mir {
                crate::node_ids::assign_node_ids(&mut self.parsed.program);
            }
            // Re-run name resolution + typecheck over the spliced program so
            // generated items resolve and their side-tables populate. Under
            // the strict check a user operator impl is admitted here too, as
            // the first pass and the MIR front end admit it.
            let resolved = crate::resolver::Resolver::new(&self.parsed.program)
                .with_user_operator_impls(self.strict_core)
                .resolve();
            // With the same lint levels and profile as the first pass: a plain
            // `typecheck` here dropped every CLI `-D`/`-A` flag (and the strict
            // core's `borrow_projection_copy` deny) for any program with a
            // `#[derive]`.
            let mut profile_config = self.profile_config.clone();
            profile_config.profile = self.profile;
            // And in the same mode: a check over the library takes the
            // library's methods here too, or a program with a `#[derive]` was
            // checked against the legacy builtins (B-2026-10-15-108).
            let retyped = if self.library_len.is_some() {
                crate::typecheck_with_lint_overrides_profile_and_library(
                    &self.parsed.program,
                    &resolved,
                    self.lint_overrides.clone(),
                    profile_config,
                    self.library_pruned.clone(),
                )
            } else {
                crate::typecheck_with_lint_overrides_and_profile(
                    &self.parsed.program,
                    &resolved,
                    self.lint_overrides.clone(),
                    profile_config,
                )
            };
            self.resolved = Some(resolved);
            // The MIR checks lower the expanded program as type-checked, as
            // above for a program without comptime work (B-2026-11-21-91).
            if keep_mir_copy && on_mir && self.comptime_errors.as_ref().is_none_or(Vec::is_empty) {
                let mut program = self.parsed.program.clone();
                crate::lowering::rewrite_ufcs(&mut program, &retyped.ufcs_calls);
                self.mir_program = Some(program);
            }
            crate::lower(&mut self.parsed.program, &retyped);
            self.typed = Some(retyped);
            self.report_missing_library_imports();
            self.report_style_lints();
        } else {
            let typed = self.typed.as_ref().unwrap();
            crate::lower(&mut self.parsed.program, typed);
            let fold_errors = crate::comptime::evaluate(&mut self.parsed.program, typed);
            self.comptime_errors
                .get_or_insert_with(Vec::new)
                .extend(fold_errors);
        }
        // B-2026-08-13-12 — surface codegen's FR4 chained-field-receiver
        // deferral at CHECK time. The shape is syntactic, so this needs
        // neither the source text nor typecheck output and is not sidelined
        // in project mode — but it MUST run post-lower (B-2026-08-17-21):
        // the predicate mirrors `lower_field_access_ptr`, which codegen
        // reaches on the LOWERED AST, and lowering synthesizes chained field
        // receivers of its own. `ORIGIN.inner.v.to_string()` parses as a
        // 4-segment `Call(Path)` and only becomes a chained `FieldAccess`
        // receiver once `rewrite_path_call_to_method_call` runs, so a
        // pre-lower placement under-fired on exactly the shape that widening
        // introduced: check clean, build refused.
        //
        // B-2026-10-14-70 — the deferral is the LEGACY backend's: every v2
        // (MIR) surface runs a chained field receiver, and the lint's advice
        // (`let tmp = self.env;`) is a move out of `self` the v2 core rules
        // refuse. So a strict-core check, which answers for v2, skips it.
        if let (true, false, Some(typed)) =
            (self.codegen_bound, self.strict_core, self.typed.as_mut())
        {
            let (extra, deny) = crate::chained_receiver_lint::check_chained_field_receivers(
                &self.parsed.program,
                &self.lint_overrides,
            );
            if deny {
                typed.errors.extend(extra);
            } else {
                typed.warnings.extend(extra);
            }
        }
        // B-2026-08-16-13 — surface codegen's E_ESCAPING_CLOSURE_NOT_YET
        // deferral at CHECK time by running codegen's OWN escape analysis
        // (`crate::closure_escape` — one predicate shared with the build gate,
        // zero drift). Runs HERE, after operator lowering + comptime folding,
        // not in `typecheck()` with the chained-receiver lint: the escape
        // analysis is not lowering-invariant (measured: a bare `[make(..)]`
        // literal is an `ArrayLiteral` pre-lower — array-owner sanctioned —
        // but lowers to a Vec `PrefixCollectionLiteral`, whose element store
        // the guard rejects), so parity with `karac build` requires the SAME
        // post-lower AST codegen compiles. `codegen_bound` gates it exactly
        // like the chained lint: the interpreter supports these shapes, so an
        // interp-bound pipeline stays quiet.
        //
        // B-2026-10-19-38 — the deferral is the LEGACY backend's, as for the
        // chained lint above: both MIR backends run a returned capturing
        // closure in every shape it lists (`(pick(10))(p(4))`, a closure
        // stored in a struct, one returned from a branch), and core-semantics
        // §9.3 allows them. So a strict-core check skips it.
        if let (true, false, Some(typed)) =
            (self.codegen_bound, self.strict_core, self.typed.as_mut())
        {
            let (extra, deny) = crate::escaping_closure_lint::check_escaping_closures(
                &self.parsed.program,
                &self.lint_overrides,
            );
            if deny {
                typed.errors.extend(extra);
            } else {
                typed.warnings.extend(extra);
            }
        }
    }

    fn effectcheck(&mut self) {
        self.effectcheck_phase();
        self.unrename_messages();
    }

    fn effectcheck_phase(&mut self) {
        if self.has_parse_errors() {
            return;
        }
        // The comptime evaluation did not run (name resolution refused the
        // program, so nothing was lowered) and still holds the baked
        // modules' bodies: they go back, so this pass reads the library as
        // it reads it for a program with no derive.
        if matches!(
            self.library_bodies,
            LibraryBodiesState::ForComptime { baked: Some(_), .. }
        ) {
            if let LibraryBodiesState::ForComptime {
                baked: Some(baked), ..
            } = std::mem::take(&mut self.library_bodies)
            {
                crate::mir::lower::restore_library_bodies(&mut self.parsed.program, baked);
            }
        }
        if self.strict_core {
            fn_params_take_argument_effects(&mut self.parsed.program);
        }
        if let Some(user_len) = self.library_len {
            effect_audit::strip_library_clauses(&mut self.parsed.program, user_len);
        }
        // Thread the typechecker's `method_callee_types` resolution table so
        // method-call sites can reach the same `with E` / Fn-slot / polymorphic
        // arg propagation paths the free-call form already gets. Falls back to
        // an empty map when typecheck didn't run (e.g. resolve errors aborted
        // earlier in the pipeline). `call_type_subs` is threaded alongside so
        // E0404 diagnostics on compound polymorphic calls can render a fully
        // monomorphized callee signature (Round 10.3 step 7).
        let method_types = self
            .typed
            .as_ref()
            .map(|t| t.method_callee_types.clone())
            .unwrap_or_default();
        let call_type_subs = self
            .typed
            .as_ref()
            .map(|t| t.call_type_subs.clone())
            .unwrap_or_default();
        // Thread the manifest's `[profile]`-table knob carrier into the effect
        // checker. Realign its active profile with `self.profile` so any
        // per-target profile override (which rewrites `self.profile`) is
        // reflected for the moot-flag scaffold and downstream knob consumers.
        let mut profile_config = self.profile_config.clone();
        profile_config.profile = self.profile;
        // `public_effects` is the package's own setting: the library's
        // public functions are held to `declared` under either.
        if let Some(user_len) = self.library_len {
            public_effects::library_declared(&mut profile_config, user_len);
        }
        // B-2026-10-15-21: a call through a generic bound is charged at the
        // instance it is made at, which needs the call nodes' solved type
        // arguments and the expressions typed by a type parameter.
        let node_call_subs = self
            .typed
            .as_ref()
            .map(|t| t.node_call_subs.clone())
            .unwrap_or_default();
        let typeparam_nodes = self
            .typed
            .as_ref()
            .map(crate::typeparam_value_nodes)
            .unwrap_or_default();
        self.effects = Some(crate::effectcheck_with_typecheck_tables(
            &self.parsed.program,
            profile_config.public_effects,
            profile_config,
            method_types,
            call_type_subs,
            node_call_subs,
            typeparam_nodes,
            self.typed
                .as_ref()
                .map(|t| t.user_operator_calls.clone())
                .unwrap_or_default(),
            self.typed
                .as_ref()
                .map(crate::dyn_tables)
                .unwrap_or_default(),
            self.typed
                .as_ref()
                .map(crate::node_type_facts)
                .unwrap_or_default(),
        ));
        // The library effects audit (`scripts/effect-audit.py`).
        if let (Some(effects), Some(user_len), Some(text)) = (
            self.effects.as_ref(),
            self.library_len,
            self.source.as_deref(),
        ) {
            effect_audit::dump(&self.parsed.program, effects, text, user_len);
        }
        // A diagnostic names a trait impl's method as the program spells it,
        // `Connection.access`, not by its internal `#Writer` label.
        if let Some(e) = self.effects.as_mut() {
            for err in &mut e.errors {
                err.message = crate::binding_rename::display_fn_names(&err.message);
            }
        }
        // B-2026-10-19-41: core semantics §7.11 lets a `Drop` body panic (a
        // panic ends the process; there is no unwinding to panic during), so
        // the v2 commands drop the legacy rule that refused one.
        if self.strict_core {
            if let Some(e) = self.effects.as_mut() {
                e.errors
                    .retain(|e| e.kind != crate::effectchecker::EffectErrorKind::DropBodyMayPanic);
                // B-2026-10-22-3: a local written in a `par` branch is a
                // conflict only when another branch uses it (§11.2), which
                // the MIR effect pass reports with both branches named. The
                // legacy rule refused every such write, one branch alone
                // included, and pointed at `Arc`, `RwLock` and
                // `#[thread_local]`. The module-level half of the rule goes
                // too (B-2026-10-22-8): a module `let mut` is itself refused
                // under strict check, so a write to one in a branch has
                // nothing left to add.
                e.errors.retain(|e| {
                    e.kind != crate::effectchecker::EffectErrorKind::ModuleBindingWriteInPar
                });
            }
        }
        // Populate `Program.callee_effectful` from the effect-check result so
        // codegen can narrow the par-branch cooperative cancel-check to calls
        // whose callee actually carries reads/writes/sends/receives. Mirrors
        // the wiring of `Program.question_conversions` from the lowering pass.
        if let Some(ref effects) = self.effects {
            self.parsed.program.callee_effectful = build_callee_effectful_table(effects);
            self.parsed.program.callee_network_yield_effect =
                build_callee_network_yield_effect_table(effects);
            // Slice 8ab: forward the effect-checker's
            // `call_effect_subs` into the AST-level table so codegen
            // can consume per-call effect-variable resolutions
            // (slice 8y consumer).
            self.parsed.program.call_effect_subs = build_call_effect_subs_table(effects);
            // Slice 8y: mark callees whose declared effects are
            // purely `Polymorphic` (no static fixed portion). Codegen
            // uses this set together with `call_effect_subs` to gate
            // the per-mono caller-side state-machine intercept per
            // call site.
            self.parsed.program.callee_purely_polymorphic_effects =
                build_callee_purely_polymorphic_effects_set(effects);
        }
        self.report_unused_effects();
        public_effects::report_inferred_dependencies(self);
        // Now that `callee_network_yield_effect` is populated, walk each
        // network-boundary function body and enumerate its yield points.
        // Resolves `MethodCall` sites through the typechecker's
        // `method_callee_types`; absent that data (e.g. when typecheck
        // didn't run), method-call yield points are silently dropped, which
        // is fine for the not-typechecked path that produces no codegen
        // anyway. The walker reads the program tree by shared reference, so
        // we route the assignment through a local to avoid borrowing
        // `self.parsed.program` mutably and immutably at the same time.
        let method_callee_types_for_yields = self
            .typed
            .as_ref()
            .map(|t| t.method_callee_types.clone())
            .unwrap_or_default();
        let yield_points = build_yield_points_table(
            &self.parsed.program,
            &self.parsed.program.callee_network_yield_effect,
            &method_callee_types_for_yields,
        );
        self.parsed.program.yield_points = yield_points;
        // Slice 4: synthesize the per-function state-struct layout (union
        // of captured-locals across yield points + their typechecker-known
        // surface type names where recorded). Routed through a local copy
        // of `pattern_binding_types` for the same borrow-discipline reason
        // as the yield-points walker above. The typed phase may be absent
        // (e.g. parse-only pipelines); in that case `pattern_binding_types`
        // is empty and every field's `type_name` resolves to `None`, which
        // matches codegen's primitive-sizing fallback path.
        let pattern_binding_types_for_layouts = self
            .typed
            .as_ref()
            .map(|t| t.pattern_binding_types.clone())
            .unwrap_or_default();
        let state_struct_layouts = build_state_struct_layouts(
            &self.parsed.program,
            &self.parsed.program.callee_network_yield_effect,
            &method_callee_types_for_yields,
            &pattern_binding_types_for_layouts,
        );
        self.parsed.program.state_struct_layouts = state_struct_layouts;
    }

    fn ownershipcheck(&mut self) {
        self.ownershipcheck_phase();
        if let (Some(source), Some(o)) = (
            self.user_source.as_deref().or(self.source.as_deref()),
            self.ownership.as_mut(),
        ) {
            source_fixes::complete_ownership(source, o);
        }
        self.unrename_messages();
    }

    fn ownershipcheck_phase(&mut self) {
        if self.typed.is_none() {
            return;
        }
        // Thread the manifest's `[profile]`-table knob carrier (realigned to the
        // active profile) so `panic_on_alloc_failure = false` turns auto-RC
        // fallback into a hard error (phase-8-stdlib-floor item 6).
        let mut profile_config = self.profile_config.clone();
        profile_config.profile = self.profile;
        let _core_rules = crate::ownership::CoreRulesGuard::new(self.strict_core);
        let mut ownership = crate::ownershipcheck_with_profile_config(
            &self.parsed.program,
            self.typed.as_ref().unwrap(),
            profile_config,
        );
        // An assignment the typechecker refused as a non-place target
        // (`(x, y) = (y, x)`) reads here as moves of every name in it, so
        // each `String` operand drew an E0500 with a `.clone()` fix, and
        // `karac fix` applied those instead of the place error's own edit,
        // leaving a program no fix repairs (B-2026-11-01-11). Those errors
        // are a cascade of the refusal: drop each one whose use or move site
        // is inside such a statement.
        let rejected = &self.typed.as_ref().unwrap().rejected_assign_spans;
        if !rejected.is_empty() {
            let inside = |s: &crate::token::Span| {
                rejected
                    .iter()
                    .any(|r| s.offset >= r.offset && s.offset < r.offset + r.length.max(1))
            };
            let mut dropped = Vec::new();
            ownership.errors.retain(|e| {
                let cascade = inside(&e.span) || e.consume_span.as_ref().is_some_and(inside);
                if cascade {
                    dropped.push(crate::resolver::SpanKey::from_span(&e.span));
                }
                !cascade
            });
            for k in dropped {
                ownership.error_fix_diffs.remove(&k);
            }
        }
        // v2 core: each implicit-RC site is an E0500 rather than a note, and
        // reported once, as the error.
        if self.strict_core {
            let core = std::mem::take(&mut ownership.core_errors);
            ownership
                .notes
                .retain(|n| n.kind != crate::ownership::OwnershipErrorKind::RcFallbackNote);
            ownership.errors.extend(core);
            // Nor does any later reader see an RC: the core never shares a
            // value to make a program legal (§6.4), so `karac query` reports
            // no RC fallback, decision or cost for a site that is the error
            // above (B-2026-11-06-9).
            ownership.rc_values.clear();
            ownership.arc_values.clear();
            ownership.suppressed_rc_fn_keys.clear();
            // §11.2/§11.3 (B-2026-10-22-3): two branches that use one place
            // conflict only as the MIR effect pass decides, and it names
            // both branches; a `shared` handle in a branch is the
            // typechecker's E_NOT_CROSS_TASK. The legacy per-binding count
            // (and its `sync struct` migration advice) is not the v2 rule.
            // Its fix goes with it: `karac fix` applies only the fixes of
            // the diagnostics `karac check` reports, and the shared-to-sync
            // change is a reviewed note, never a machine fix (B-2026-11-19-17).
            let mut migrations = Vec::new();
            ownership.errors.retain(|e| {
                let legacy = matches!(
                    e.kind,
                    crate::ownership::OwnershipErrorKind::ConcurrentPlainStruct { .. }
                        | crate::ownership::OwnershipErrorKind::ConcurrentSharedStruct { .. }
                );
                if legacy {
                    migrations.push(crate::resolver::SpanKey::from_span(&e.span));
                }
                !legacy
            });
            for k in migrations {
                ownership.error_fix_diffs.remove(&k);
            }
            let non_moves = &ownership.core_non_move_sources;
            let ref_copies = &self.typed.as_ref().unwrap().core_ref_copy_spans;
            // A span copies of one default body share was matched against its
            // own copy's entries in the ownership pass (B-2026-10-28-11).
            let copies = &self.typed.as_ref().unwrap().default_copy_spans;
            ownership.errors.retain(|e| {
                e.kind != crate::ownership::OwnershipErrorKind::UseAfterMove
                    || !e.consume_span.is_some_and(|c| {
                        let key = crate::resolver::SpanKey::from_span(&c);
                        !copies.contains(&key)
                            && (non_moves.contains(&key) || ref_copies.contains(&key))
                    })
            });
            // The typechecker's `E_INDEX_MOVE_NON_COPY` already reports some
            // of the same element moves, with a fuller message; say it once.
            let index_moves: std::collections::HashSet<_> = self
                .typed
                .as_ref()
                .unwrap()
                .errors
                .iter()
                .filter(|e| e.kind == crate::typechecker::TypeErrorKind::IndexMoveNonCopy)
                .map(|e| crate::resolver::SpanKey::from_span(&e.span))
                .collect();
            ownership.errors.retain(|e| {
                e.kind != crate::ownership::OwnershipErrorKind::MoveOutOfPlace
                    || !index_moves.contains(&crate::resolver::SpanKey::from_span(&e.span))
            });
            // A `let t = v[i];` whose `t` is only read afterwards is repaired
            // by borrowing the element, not by copying it (B-2026-10-24-18).
            //
            // A use the ownership pass refuses as a write to a binding without
            // `mut` (`t.items.push(x)`) makes such a `let` a written one
            // (B-2026-11-07-15).
            let refused: std::collections::HashSet<usize> = ownership
                .errors
                .iter()
                .filter(|e| {
                    e.replacement
                        .as_ref()
                        .is_some_and(|r| r.replacement == " mut")
                })
                .map(|e| e.span.offset)
                .collect();
            let mut read_only = ownership.core_read_only_index_lets.clone();
            let mut written = ownership.core_written_index_lets.clone();
            for (k, w) in &ownership.core_only_read_index_lets {
                let writes: Vec<usize> = w
                    .writes
                    .iter()
                    .copied()
                    .filter(|u| refused.contains(u))
                    .collect();
                if !writes.is_empty() {
                    read_only.remove(k);
                    written.insert(
                        *k,
                        crate::ownership::WrittenIndexLet {
                            borrowable: w.borrowable,
                            writes,
                        },
                    );
                }
            }
            let read_only = &read_only;
            for e in self.typed.as_mut().unwrap().errors.iter_mut() {
                if e.kind != crate::typechecker::TypeErrorKind::IndexMoveNonCopy
                    || !read_only.contains(&crate::resolver::SpanKey::from_span(&e.span))
                {
                    continue;
                }
                if let Some(i) = e.message.find("`swap`") {
                    e.message.truncate(i + "`swap`".len());
                }
                e.message += ". The binding is only read, so the fix borrows it";
                e.fix_it = Some(crate::typechecker::FixIt {
                    span: crate::token::Span {
                        length: 0,
                        ..e.span
                    },
                    replacement: "ref ".to_string(),
                });
            }
            // The same `let` over a field of an element (`let s =
            // v[i].samples;`) is reported by the ownership pass, and is
            // repaired the same way (B-2026-11-04-3).
            for e in ownership.errors.iter_mut() {
                if e.kind != crate::ownership::OwnershipErrorKind::MoveOutOfPlace
                    || !read_only.contains(&crate::resolver::SpanKey::from_span(&e.span))
                {
                    continue;
                }
                let key = crate::resolver::SpanKey::from_span(&e.span);
                let what = if ownership.core_read_only_index_elements.contains(&key) {
                    "element"
                } else {
                    "field"
                };
                e.message += &format!("; the binding is only read, so the fix borrows the {what}");
                e.suggestion = Some("write `ref` before it to borrow it in place".to_string());
                e.replacement = Some(Box::new(crate::resolver::TextEdit {
                    offset: e.span.offset,
                    length: 0,
                    replacement: "ref ".to_string(),
                }));
            }
            // A `let t = v[i];` whose `t` has its fields written afterwards
            // is repaired by borrowing the element mutably: a copy would take
            // the writes away from it (B-2026-11-07-15). The refusal of each
            // write to `t` for want of `let mut` goes with it, since the
            // `mut ref` binding allows them.
            let written = &written;
            // The lets whose move out of the collection is refused: only a
            // `let` with that repair takes the `let mut` refusals with it.
            let mut repaired = std::collections::HashSet::new();
            const WRITTEN: &str =
                "binding's fields are written, so a copy would take the writes away from the element";
            const HELD: &str = "; borrow it with `mut ref` instead, where the collection is not used while the binding still is";
            for e in self.typed.as_mut().unwrap().errors.iter_mut() {
                if e.kind != crate::typechecker::TypeErrorKind::IndexMoveNonCopy {
                    continue;
                }
                let key = crate::resolver::SpanKey::from_span(&e.span);
                let Some(w) = written.get(&key) else {
                    continue;
                };
                repaired.insert(key);
                if let Some(i) = e.message.find(" Borrow it (") {
                    e.message.truncate(i);
                } else if let Some(i) = e.message.find("`swap`") {
                    e.message.truncate(i + "`swap`".len());
                    e.message.push('.');
                }
                e.message += " The ";
                e.message += WRITTEN;
                if w.borrowable {
                    e.message += ": the fix borrows it with `mut ref`";
                    e.fix_it = Some(crate::typechecker::FixIt {
                        span: crate::token::Span {
                            length: 0,
                            ..e.span
                        },
                        replacement: "mut ref ".to_string(),
                    });
                } else {
                    e.message += HELD;
                    e.fix_it = None;
                }
            }
            for e in ownership.errors.iter_mut() {
                if e.kind != crate::ownership::OwnershipErrorKind::MoveOutOfPlace {
                    continue;
                }
                let key = crate::resolver::SpanKey::from_span(&e.span);
                let Some(w) = written.get(&key) else {
                    continue;
                };
                repaired.insert(key);
                e.message += "; the ";
                e.message += WRITTEN;
                if w.borrowable {
                    e.message += ": the fix borrows the field with `mut ref`";
                    e.suggestion =
                        Some("write `mut ref` before it to borrow it in place".to_string());
                    e.replacement = Some(Box::new(crate::resolver::TextEdit {
                        offset: e.span.offset,
                        length: 0,
                        replacement: "mut ref ".to_string(),
                    }));
                } else {
                    e.message += HELD;
                    e.suggestion = None;
                    e.replacement = None;
                }
            }
            let writes: std::collections::HashSet<usize> = written
                .iter()
                .filter(|(k, _)| repaired.contains(*k))
                .flat_map(|(_, w)| w.writes.iter().copied())
                .collect();
            ownership.errors.retain(|e| {
                !(writes.contains(&e.span.offset)
                    && e.replacement
                        .as_ref()
                        .is_some_and(|r| r.replacement == " mut"))
            });
            // §4.6: when the move is a pattern binding taking a part out of
            // the scrutinee, the repair is `ref` on that binding.
            let pattern_moves = &self.typed.as_ref().unwrap().core_moving_scrutinees;
            for e in ownership.errors.iter_mut() {
                if e.kind != crate::ownership::OwnershipErrorKind::UseAfterMove {
                    continue;
                }
                let Some(edits) = e
                    .consume_span
                    .and_then(|c| pattern_moves.get(&crate::resolver::SpanKey::from_span(&c)))
                else {
                    continue;
                };
                if !e.message.ends_with(crate::ownership::PATTERN_PART_MOVE) {
                    e.message += crate::ownership::PATTERN_PART_MOVE;
                }
                e.replacement = None;
                ownership
                    .error_fix_diffs
                    .insert(crate::resolver::SpanKey::from_span(&e.span), edits.clone());
            }
            ownership.errors.sort_by_key(|e| e.span.offset);
        }
        // An error in a library body is dropped (`drop_library_diagnostics`),
        // so it must not stop the MIR checks of the program either: one in
        // the serde bodies a `std.log` import reaches hid every `par`
        // conflict (B-2026-10-27-31).
        let user = self
            .library_len
            .unwrap_or_else(|| crate::prelude::gated_span_base(0));
        let clean = ownership.errors.iter().all(|e| e.span.offset >= user);
        self.ownership = Some(ownership);
        if self.strict_core && clean {
            self.mir_borrow_errors();
        }
        self.report_unused_muts();
        self.report_unmarked_method_mut_args();
        self.report_marked_method_non_mut_args();
    }

    /// A `mut` marker at a method parameter that does not borrow mutably is
    /// E0219, as at a function's (design.md § Declarations and impls: a
    /// call on a known type uses the impl's modes; B-2026-11-20-124). The
    /// fix deletes the marker.
    fn report_marked_method_non_mut_args(&mut self) {
        let user = self
            .library_len
            .unwrap_or_else(|| crate::prelude::gated_span_base(0));
        let (Some(own), Some(typed)) = (self.ownership.as_ref(), self.typed.as_mut()) else {
            return;
        };
        let mut seen = std::collections::HashSet::new();
        for m in &own.marked_method_non_mut_args {
            if m.span.offset >= user || !seen.insert(m.span.offset) {
                continue;
            }
            typed.errors.push(crate::typechecker::TypeError {
                message: "`mut` marker is not legal here — the method's parameter is not a \
                          mutable borrow (`mut ref`), and only an argument to one is marked. \
                          Remove `mut`."
                    .to_string(),
                span: m.span,
                kind: crate::typechecker::TypeErrorKind::InvalidMutMarker,
                lint_name: None,
                fix_it: m
                    .deletion
                    .map(|(offset, length)| crate::typechecker::FixIt {
                        span: crate::token::Span {
                            offset,
                            length,
                            ..m.span
                        },
                        replacement: String::new(),
                    }),
                class: crate::typechecker::class_for_type_error_kind(
                    &crate::typechecker::TypeErrorKind::InvalidMutMarker,
                ),
                expected: None,
                got: None,
                help: None,
            });
        }
    }

    /// An argument at a method's `mut ref` parameter needs the call-site
    /// `mut` marker (design.md § Call-site `mut` markers). 0.8.x warns, as a
    /// deprecation whose fix inserts `mut `; the next minor refuses it
    /// (B-2026-11-09-100, tracked by its tracker row).
    fn report_unmarked_method_mut_args(&mut self) {
        let user = self
            .library_len
            .unwrap_or_else(|| crate::prelude::gated_span_base(0));
        let (Some(own), Some(typed)) = (self.ownership.as_ref(), self.typed.as_mut()) else {
            return;
        };
        // As for `unused_mut`: an error's own fix may change the parameter
        // the argument meets (a trait's `ref` mode replacing an impl's
        // `mut ref`), so the marker waits for a program with none.
        let mut errs = self
            .parsed
            .errors
            .iter()
            .map(|e| e.span.offset)
            .chain(
                self.resolved
                    .iter()
                    .flat_map(|r| r.errors.iter().map(|e| e.span.offset)),
            )
            .chain(typed.errors.iter().map(|e| e.span.offset))
            .chain(own.errors.iter().map(|e| e.span.offset));
        if errs.any(|at| at < user) {
            return;
        }
        let mut seen = std::collections::HashSet::new();
        for span in &own.unmarked_method_mut_args {
            if span.offset >= user || !seen.insert(span.offset) {
                continue;
            }
            typed.warnings.push(crate::typechecker::TypeError {
                message: "an argument at a method's `mut ref` parameter takes the call-site \
                          marker: write `mut <expr>` (design.md § Call-site `mut` markers); \
                          the unmarked form is deprecated and a later release refuses it — \
                          suppress with `#[allow(deprecated)]` on the enclosing item"
                    .to_string(),
                span: *span,
                kind: crate::typechecker::TypeErrorKind::Deprecated,
                lint_name: Some("deprecated".to_string()),
                fix_it: Some(crate::typechecker::FixIt {
                    span: crate::token::Span { length: 0, ..*span },
                    replacement: "mut ".to_string(),
                }),
                class: Some(crate::diagnostic_class::DiagnosticClass::LintWarning),
                expected: None,
                got: None,
                help: None,
            });
        }
    }

    /// B-2026-10-19-7: what the MIR move and borrow checks refuse, check
    /// refuses, so that check and run agree. They run once check's own rules
    /// pass, over the program as the build sees it, and each error is a
    /// type error at its source position. `KARAC_CHECK_MIR=0` leaves them
    /// out (`KARAC_MIR_BORROWCK=0` skips only the borrow check, as for a run).
    fn mir_borrow_errors(&mut self) {
        if std::env::var("KARAC_CHECK_MIR").as_deref() == Ok("0") {
            return;
        }
        let Some(src) = self.user_source.clone() else {
            return;
        };
        let resolve_failed = self.resolved.as_ref().is_some_and(|r| {
            r.errors
                .iter()
                .any(|e| !crate::resolver::resolve_kind_is_note(&e.kind))
        });
        if self.has_parse_errors() || resolve_failed {
            return;
        }
        let Some(typed) = self.typed.as_ref() else {
            return;
        };
        if !typed.errors.is_empty() {
            return;
        }
        let found = match (&self.resolved, &self.ownership, &self.mir_program) {
            (Some(r), Some(own), Some(program)) => crate::mir::lower::checked_borrow_errors(
                &src,
                self.library_text.as_ref().map(|(t, n)| (t.as_str(), *n)),
                program,
                r,
                typed,
                &own.closure_captures,
            ),
            _ => crate::mir::lower::source_borrow_errors(&src),
        };
        let typed = self.typed.as_mut().unwrap();
        // E0426 is an effect diagnostic (B-2026-11-27-61), reported with them.
        let mut callbacks: Vec<(crate::token::Span, String)> = Vec::new();
        for e in found {
            let instance_body = e.instance_body;
            let e = e.error;
            let Some(span) = source_span_at(&src, e.at) else {
                continue;
            };
            if e.code == "E0426" {
                callbacks.push((span, e.text));
                continue;
            }
            // Core semantics §5.8: an instance's error stands at the call
            // that made the instance, and the note names the generic body's
            // line (B-2026-11-27-52).
            let help = instance_body.map(|(name, at)| match at {
                Some((l, c)) => format!(
                    "the instance `{name}` comes from this call; its generic body stores the \
                     view at line {l}:{c}"
                ),
                None => format!(
                    "the instance `{name}` comes from this call; the library's generic body \
                     stores the view"
                ),
            });
            let kind = match e.code {
                "E0517" => crate::typechecker::TypeErrorKind::WriteThroughSharedRef,
                "E0509" => crate::typechecker::TypeErrorKind::BorrowOutlivesOwner,
                _ => crate::typechecker::TypeErrorKind::BorrowConflict,
            };
            let class = crate::typechecker::class_for_type_error_kind(&kind);
            let held_arg = if e.code == "E0516" {
                held_arg_copy_fix(&src, typed, &e)
            } else {
                None
            };
            let fix_it = if e.code == "E0516" && self.renames.is_empty() {
                ref_binding_fix(&src, &e)
                    .or_else(|| shared_handle_copy_fix(&src, typed, &e))
                    .or_else(|| held_borrow_copy_fix(&src, typed, &e))
                    .or_else(|| held_tuple_borrow_copy_fix(&src, typed, &e))
                    .or_else(|| arg_borrow_clone_fix(&src, typed, &e))
                    .or_else(|| moved_arg_clone_fix(&src, typed, &e))
                    .or_else(|| temporary_arg_hoist_fix(&src, typed, &e))
                    .or_else(|| held_arg.as_ref().map(|h| h.fix.clone()))
            } else if e.code == "E0509" && self.renames.is_empty() && help.is_some() {
                view_field_owned_fix(&src, &e)
            } else if e.code == "E0509" && self.renames.is_empty() {
                view_field_owned_fix(&src, &e).or_else(|| for_into_iter_fix(&src, typed, &e))
            } else {
                None
            };
            let mut message = mir_check_message(&e);
            // A group's borrow ends when the group drops and joins its
            // tasks, which a copy elsewhere does not change (kata 1242).
            if e.code == "E0516" {
                if let Some(group) = e.holder.as_deref().filter(|h| is_task_group(&src, h)) {
                    message = message.replace(
                        "Finish using the borrow first, or take a copy of the value (`.clone()`, \
                         `.cloned()`, `*r` for a `Copy` value) where it is borrowed",
                        &format!(
                            "A task spawned into `{group}` keeps the borrow until `{group}` \
                             drops, which joins its tasks (core-semantics.md §9.5): put \
                             `{group}` in an inner block that ends before this, so its tasks \
                             are joined first, or give the task a copy of the value"
                        ),
                    );
                }
            }
            // A `ref` to a `shared` value is copied by `*r`, a counted
            // handle, not by a deep `.clone()` (the probe's LRU cache).
            if e.code == "E0516" {
                if let Some(name) = e0516_shared_referent(&src, typed, &e) {
                    message = message.replace(
                        "take a copy of the value (`.clone()`, `.cloned()`, `*r` for a \
                         `Copy` value) where it is borrowed",
                        &format!(
                            "copy the handle where it is borrowed: `{name}` is `shared`, so \
                             `*r` of a `ref {name}` is a second counted handle to the same \
                             value, which holds no borrow (`let h = *r;`, or `.cloned()` on \
                             an `Option[ref {name}]`)"
                        ),
                    );
                }
            }
            // The callee's parameter is what lends the value to the result:
            // name it, and the two ways out (B-2026-12-03-77).
            if let Some(h) = &held_arg {
                let holder = e.holder.as_deref().unwrap_or("the result");
                let own = match &h.param_ty {
                    Some(t)
                        if !t.starts_with("own ")
                            && !t.starts_with("ref ")
                            && !t.starts_with("mut ") =>
                    {
                        format!(
                            ", or declare `{}: own {t}` so `{}` takes the value",
                            h.param, h.callee
                        )
                    }
                    _ => String::new(),
                };
                message = message.replace(
                    "Finish using the borrow first, or take a copy of the value (`.clone()`, \
                     `.cloned()`, `*r` for a `Copy` value) where it is borrowed",
                    &format!(
                        "`{}` borrows its parameter `{}` (a bare parameter borrows, \
                         core-semantics.md §4.1) and what it returns keeps that borrow in \
                         `{holder}`: pass a copy bound first (`let {} = {}.clone();`, the fix){own}. \
                         A copy made in the call, `.clone()` there, is a temporary the \
                         statement drops while `{holder}` still borrows it",
                        h.callee,
                        h.param,
                        h.name,
                        h.arg,
                    ),
                );
            }
            typed.errors.push(crate::typechecker::TypeError {
                message,
                span,
                kind,
                lint_name: None,
                fix_it,
                class,
                expected: None,
                got: None,
                help,
            });
        }
        if !typed.errors.is_empty() {
            return;
        }
        // B-2026-10-19-39: the `par` conflicts the MIR effect pass refuses
        // a run for, as effect errors.
        // One the effect checker already refuses is not reported twice.
        let Some(effects) = self.effects.as_mut() else {
            return;
        };
        for (span, text) in callbacks {
            effects.errors.push(crate::effectchecker::EffectError {
                message: text,
                span,
                kind: crate::effectchecker::EffectErrorKind::SuspendingCallback,
                subtype_trace: None,
                replacement: None,
                undeclared: None,
                help: None,
            });
        }
        if effects
            .errors
            .iter()
            .any(|e| crate::effectchecker::kind_blocks_production(&e.kind))
        {
            return;
        }
        // B-2026-10-20-7: and the calls in `main` that need a provider
        // nothing supplies.
        for (at, which, text) in crate::mir::lower::source_effect_errors(&src) {
            let Some(span) = source_span_at(&src, Some(at)) else {
                continue;
            };
            let mut help = None;
            let (message, kind) = match which {
                crate::mir::lower::SourceEffectError::Par => (
                    format!(
                        "{text} (core semantics §11.2: branches may run at once, so none \
                         may write, move, mutably borrow or drop a place another uses, or \
                         write a resource another uses)"
                    ),
                    crate::effectchecker::EffectErrorKind::ParBranchConflict,
                ),
                crate::mir::lower::SourceEffectError::NoProvider => (
                    format!("error[E_NO_PROVIDER]: {text}"),
                    crate::effectchecker::EffectErrorKind::NoProvider,
                ),
                crate::mir::lower::SourceEffectError::StatefulDefault => (
                    format!("error[E_STATEFUL_DEFAULT]: {text}"),
                    crate::effectchecker::EffectErrorKind::StatefulDefault,
                ),
                crate::mir::lower::SourceEffectError::ProviderUnsupported => (
                    format!("error[E_PROVIDER_UNSUPPORTED]: {text}"),
                    crate::effectchecker::EffectErrorKind::ProviderUnsupported,
                ),
                crate::mir::lower::SourceEffectError::HandleUsesOverride => {
                    help = Some(
                        "take that resource's use out of the handle method, which runs with \
                         every other resource at its default, or use the file outside the \
                         override of that resource"
                            .to_string(),
                    );
                    (
                        text,
                        crate::effectchecker::EffectErrorKind::HandleUsesOverride,
                    )
                }
                crate::mir::lower::SourceEffectError::DynProvider => (
                    format!("error[E_DYN_PROVIDER]: {text}"),
                    crate::effectchecker::EffectErrorKind::DynProvider,
                ),
                crate::mir::lower::SourceEffectError::ProviderNest => (
                    format!("error[E_PROVIDER_NEST]: {text}"),
                    crate::effectchecker::EffectErrorKind::ProviderNestTooDeep,
                ),
                crate::mir::lower::SourceEffectError::TaskConflict => (
                    text,
                    crate::effectchecker::EffectErrorKind::TaskProviderConflict,
                ),
            };
            effects.errors.push(crate::effectchecker::EffectError {
                message,
                span,
                kind,
                subtype_trace: None,
                replacement: None,
                undeclared: None,
                help,
            });
        }
    }

    fn concurrencycheck(&mut self) {
        if self.effects.is_none() {
            return;
        }
        // `KARAC_NO_AUTOPAR=1` escape hatch: skip the concurrency analysis so
        // codegen never receives auto-parallel groups and every loop lowers
        // sequentially. Leaves `concurrency = None`, the same state
        // `compile_to_ir(_, None, _)` uses. Purpose: isolate SEQUENTIAL codegen
        // density from auto-par dispatch overhead when measuring (B-2026-07-10-5
        // density effort), and a workaround if an auto-par decision ever
        // regresses a throughput-bound loop.
        if std::env::var("KARAC_NO_AUTOPAR").as_deref() == Ok("1") {
            return;
        }
        self.concurrency = Some(crate::concurrency_analyze_typed(
            &self.parsed.program,
            self.effects.as_ref().unwrap(),
            self.typed.as_ref(),
        ));
    }

    fn provider_escape_check(&mut self) {
        if self.has_parse_errors() {
            return;
        }
        let mut errors = crate::provider_escape_check(&self.parsed.program, self.typed.as_ref());
        // v2 core §14.5 (B-2026-10-20-8): also a closure that reaches the
        // provider through a callee, and a function value that does.
        if self.strict_core {
            if let Some(effects) = self.effects.as_ref() {
                for e in crate::provider_escape::check_core_provider_escape(
                    &self.parsed.program,
                    effects,
                    self.typed.as_ref(),
                ) {
                    if !errors.iter().any(|o| o.closure_span == e.closure_span) {
                        errors.push(e);
                    }
                }
            }
        }
        self.provider_escape = Some(errors);
    }

    /// `#[require_simd]` guarantee (phase-7-codegen.md line 308 slice 5a).
    /// Pure post-typecheck analysis over `expr_types` — no LLVM backend
    /// needed, so it runs on the `check` path too (not just `build`),
    /// surfacing scalarization-guarantee violations at fast-feedback time.
    /// A no-op (empty list) when typecheck didn't run.
    fn simd_check(&mut self) {
        let findings =
            crate::simd_report::analyze_program(&self.parsed.program, self.typed.as_ref());
        self.simd_errors = Some(crate::simd_report::require_simd_errors(&findings));
    }

    /// Run all analysis phases (no execution).
    fn run_all_checks(&mut self) {
        self.run_all_checks_observed(&mut |_, _, _| {});
    }

    /// [`Self::run_all_checks`] through the effect check and no further:
    /// what a position query reads (the resolved names, the types with the
    /// derives spliced in, the effects). The ownership and MIR checks after
    /// it lower the program a second time, and were half of a hover's time
    /// on a program that derives `Serialize` (B-2026-11-21-90).
    pub(crate) fn run_checks_through_effects(&mut self) {
        let mut t = std::time::Instant::now();
        let t = &mut t;
        self.drop_library_diagnostics();
        self.resolve();
        crate::mir::lower::phase_time("check resolve", t);
        self.drop_library_diagnostics();
        self.typecheck();
        crate::mir::lower::phase_time("check typecheck", t);
        self.drop_library_diagnostics();
        // No MIR check follows, so the copy `lower` keeps for one is not
        // wanted.
        self.lower();
        self.mir_program = None;
        crate::mir::lower::phase_time("check lower", t);
        self.drop_library_diagnostics();
        self.effectcheck();
        crate::mir::lower::phase_time("check effects", t);
        self.drop_library_diagnostics();
    }

    /// [`Self::run_all_checks`], telling `on` where it is: `on(p, phase,
    /// false)` before a phase runs and `on(p, phase, true)` once it has and its
    /// library diagnostics are dropped. `parse` is reported done first, then
    /// `resolve`, `typecheck` (which includes the lowering, as a `#[derive]`
    /// re-checks the program there), `effect`, `ownership`, `provider_escape`
    /// and `simd_check`. The JSONL stream (`run_pipeline_jsonl`) runs the
    /// checks through here, so it reports the diagnostics the batch document
    /// does, from the same passes.
    fn run_all_checks_observed(&mut self, on: &mut dyn FnMut(&Pipeline, &'static str, bool)) {
        let mut t = std::time::Instant::now();
        let t = &mut t;
        self.drop_library_diagnostics();
        on(self, "parse", true);
        on(self, "resolve", false);
        self.resolve();
        crate::mir::lower::phase_time("check resolve", t);
        self.drop_library_diagnostics();
        on(self, "resolve", true);
        on(self, "typecheck", false);
        self.typecheck();
        crate::mir::lower::phase_time("check typecheck", t);
        self.drop_library_diagnostics();
        // The library's bodies have been resolved and type-checked, as the
        // build needs them; what the passes after find in them is dropped,
        // so they run without them, as when the bodies are unchecked. The
        // library effects audit (`KARAC_EFFECT_AUDIT`) reads what the effect
        // check infers from them, so it keeps them in.
        let auditing = std::env::var_os("KARAC_EFFECT_AUDIT").is_some();
        if let (LibraryBodiesState::Kept(range), false) = (&self.library_bodies, auditing) {
            let range = range.clone();
            self.library_bodies = LibraryBodiesState::Aside(
                crate::mir::lower::take_library_bodies(&mut self.parsed.program, range),
            );
        }
        self.lower();
        crate::mir::lower::phase_time("check lower", t);
        self.drop_library_diagnostics();
        on(self, "typecheck", true);
        on(self, "effect", false);
        self.effectcheck();
        crate::mir::lower::phase_time("check effects", t);
        self.drop_library_diagnostics();
        on(self, "effect", true);
        on(self, "ownership", false);
        self.ownershipcheck();
        crate::mir::lower::phase_time("check ownership+mir", t);
        self.drop_library_diagnostics();
        on(self, "ownership", true);
        // No `concurrencycheck` here: the auto-par analysis reports no
        // diagnostics, and on a large program it was a third of check's time.
        // The paths that read it (build, run, query, `--concurrency-report`)
        // run it themselves.
        on(self, "provider_escape", false);
        self.provider_escape_check();
        self.drop_library_diagnostics();
        on(self, "provider_escape", true);
        on(self, "simd_check", false);
        self.simd_check();
        self.drop_library_diagnostics();
        on(self, "simd_check", true);
        if matches!(self.library_bodies, LibraryBodiesState::Aside(_)) {
            if let LibraryBodiesState::Aside(aside) = std::mem::take(&mut self.library_bodies) {
                crate::mir::lower::restore_library_bodies(&mut self.parsed.program, aside);
            }
        }
        crate::mir::lower::phase_time("check rest", t);
    }

    /// Whether `phase` runs on this pipeline as it stands, by the guard the
    /// phase itself opens with ([`Self::run_all_checks_observed`]'s names).
    fn phase_will_run(&self, phase: &str) -> bool {
        match phase {
            "resolve" | "effect" | "provider_escape" => !self.has_parse_errors(),
            "typecheck" => self.resolved.is_some() && !self.has_resolve_errors(),
            "ownership" => self.typed.is_some(),
            _ => true,
        }
    }

    /// Collect all errors across phases. Typecheck errors are included —
    /// the typechecker is a hard gate, not a hint phase; a build that
    /// proceeds past typecheck errors produces misleading downstream
    /// diagnostics (e.g., the codegen "no handler for method 'unwrap'"
    /// surfaced 2026-05-22 from a typecheck-but-silent
    /// `String.from_utf8(buf)` call). Effect, ownership, and concurrency
    /// errors remain non-fatal here so the analysis surface continues to
    /// run for diagnostics-only consumers; consider extending this
    /// predicate further if the same diagnostic-swallowing pattern
    /// appears for any of those phases.
    fn has_fatal_errors(&self) -> bool {
        self.has_parse_errors()
            || self.has_resolve_errors()
            || self.has_type_errors()
            || self.has_fatal_comptime_errors()
            || self.has_fatal_effect_errors()
            || self.has_fatal_ownership_errors()
            || self.lint_error_count() > 0
    }

    /// How many LINT diagnostics render at error severity: the
    /// `unsafe_op_in_unsafe_fn` hard rule always, and any other compile-path
    /// lint a `#[deny]` / `-D` raised to an error.
    ///
    /// B-2026-11-14-31: these were rendered as `error[...]` (E0259 on the
    /// JSON feed) and then counted nowhere, so `karac check` printed the error
    /// followed by "All checks passed." and exited 0, and `run` / `build` /
    /// `test` went on to compile a raw-pointer dereference outside any
    /// `unsafe { }`. The count is taken from the same list both renderers
    /// iterate, so what prints as an error and what stops a build cannot
    /// disagree.
    fn lint_error_count(&self) -> usize {
        let compile_path = crate::cli::diag_json::lint_entries_for_compile_path(self)
            .iter()
            .filter(|(_, is_error, _, _, _)| *is_error)
            .count();
        let must_use = crate::must_use_lint::check_implicit_must_use(
            &self.parsed.program,
            self.typed.as_ref(),
            &self.lint_overrides,
        )
        .iter()
        .filter(|d| d.level == crate::must_use_lint::LintLevel::Error)
        .count();
        compile_path + must_use
    }

    /// Whether any EFFECT diagnostic stops a build.
    ///
    /// B-2026-08-05-17: this arm did not exist, so `karac build` ran the effect
    /// checker and then ignored every finding — a program `karac check`
    /// rejected with `1 error(s) found` produced a binary and exited 0. Type
    /// errors were gated on both paths, so the effect system specifically was
    /// unenforced in the shipping artifact: a user who only ever runs `build`
    /// got no verification of the declared-vs-inferred contract that public
    /// signatures exist to guarantee.
    ///
    /// This is the same defect B-2026-07-31-29 fixed one phase over for
    /// ownership, and the shape of the fix is deliberately identical: one
    /// classifier, shared by every gate, so the lanes cannot drift apart again.
    fn has_fatal_effect_errors(&self) -> bool {
        self.effects.as_ref().is_some_and(|e| {
            e.errors
                .iter()
                .any(|err| Self::is_fatal_effect_kind(&err.kind))
        })
    }

    /// Which effect-diagnostic kinds are fatal. Two stay advisory by design,
    /// and both are already treated that way by `cmd_run`'s gate — this is that
    /// predicate hoisted so `build` shares it verbatim:
    ///
    ///   * `FfiLintHint` — declared "never a compile error" at its definition;
    ///     rendered as `note[effect]`.
    ///   * `TargetGateViolation` (E0411) — a target-AVAILABILITY finding, not a
    ///     correctness bug, and it already has its own target-aware abort in the
    ///     build path (see `wasm_wasi_build_aborts_on_target_gate_violation`,
    ///     which asserts a wasm build stops with the targeted E0411 diagnostic).
    ///     Routing it through this generic gate as well would make a NATIVE
    ///     build reject the deliberate cross-target dev workflow that
    ///     `karac run` supports by design.
    ///
    /// NOT aligned here, deliberately: on the native target `check` still counts
    /// `TargetGateViolation` toward its exit code (`total_errors` filters only
    /// `FfiLintHint`) while `run` reports it as `warning[effect]` and exits 0.
    /// That check-vs-run split predates this fix and changing `check`'s exit
    /// code is a separate decision — `check` being the strictest lane is the
    /// safe direction for the Mend loop's gate. Recorded on B-2026-08-05-17.
    ///
    /// Hoisted into the library as `effectchecker::kind_blocks_production` so
    /// the E2E harnesses' effect gate shares it verbatim rather than keeping a
    /// second copy (B-2026-08-19-5); this stays as the CLI-side name.
    fn is_fatal_effect_kind(kind: &EffectErrorKind) -> bool {
        crate::effectchecker::kind_blocks_production(kind)
    }

    /// Comptime fold failures are fatal: a `comptime { ... }` block that
    /// panicked, exceeded its resource ceiling, or produced a non-foldable
    /// value has no constant to splice, so the interpreter / codegen would
    /// otherwise consume an un-evaluated node (or a stale tree) and produce
    /// misleading downstream diagnostics. Stop before execution.
    fn has_fatal_comptime_errors(&self) -> bool {
        self.comptime_errors.as_ref().is_some_and(|c| !c.is_empty())
    }

    /// Which ownership diagnostics stop a build. B-2026-07-31-29: this used to
    /// promote ONLY `ExclusiveBorrowAliasedArgs`, leaving every other kind
    /// advisory at the CLI layer — so `karac check` reported `error[ownership]`
    /// and exited 1 while `karac build` produced a binary and exited 0 for the
    /// same program. The two lanes disagreed about whether a program was valid,
    /// which matters because `check` is the Mend loop's gate and the AI-first
    /// surface's contract.
    ///
    /// The rule is now the inverse: an ownership error is fatal UNLESS it is one
    /// of the two documented-advisory kinds, so `check` and `build` agree by
    /// construction and a newly added kind is fatal by default rather than
    /// silently advisory.
    ///
    /// Fatal, and why the previously-advisory ones had to be promoted:
    ///   * `ExclusiveBorrowAliasedArgs` — the original soundness gate
    ///     (B-2026-06-17-6): an aliased `mut ref` / `mut Slice` argument
    ///     (`f(mut v, mut v)`) miscompiles, because codegen passes the borrow's
    ///     value by copy per argument and assumes the two don't alias.
    ///   * `ReassignToImmutable` / `MutateImmutableBinding` — design.md § Variable
    ///     Binding Rules states outright that reassigning a `let` binding or
    ///     calling a `mut ref self` method on it "is a compile error". It was not
    ///     one: `let x = 1; x = 2;` built cleanly AND THE MUTATION TOOK EFFECT
    ///     (the binary printed 2), so `let` versus `let mut` meant nothing in
    ///     compiled code. The module-level form of the same rule is a
    ///     *typechecker* error (`ReassignToImmutableModuleBinding`, E0252) and so
    ///     was already fatal — the local form is now enforced to match.
    ///   * `UseOfUninitialized`, `NoRcViolation`, `CaptureModeViolation`,
    ///     `OwnershipCycle` — each is a real violation, not a hint, and none has
    ///     a defensive-copy story that makes the emitted code correct anyway.
    ///
    /// Advisory (reported, but neither `check` nor `build` fails):
    ///   * `RcFallbackNote` — declared "Performance note … Not blocking" at its
    ///     definition; the RC it reports is inserted and correct.
    ///   * `UseAfterMove` — codegen defensive-copies the reuse, so the binary is
    ///     memory-safe; the diagnostic carries a machine-applicable `.clone()`
    ///     fix precisely because the program compiles and runs. Keeping it
    ///     non-fatal for `build` is deliberate; it is excluded from
    ///     `total_errors` for the same reason, so `check` no longer fails on a
    ///     program the compiler is documented to accept.
    fn has_fatal_ownership_errors(&self) -> bool {
        self.ownership.as_ref().is_some_and(|o| {
            o.errors
                .iter()
                .any(|e| self.is_fatal_ownership_kind(&e.kind))
        })
    }

    /// The single classification consulted by both `has_fatal_ownership_errors`
    /// (the build gate) and `total_errors` (the `check` exit code), so the two
    /// cannot drift apart again.
    /// Hoisted into the library as `ownership::kind_blocks_production` for the
    /// same reason as its effect twin (B-2026-08-19-5) — the E2E harnesses had
    /// their own transcribed copy of this list.
    ///
    /// Under [`Self::strict_core`] every ownership error is fatal, `UseAfterMove`
    /// included: the v2 core makes it an error (`docs/core-semantics.md` §3.2),
    /// and nothing defensive-copies on the commands that set the flag.
    fn is_fatal_ownership_kind(&self, kind: &crate::ownership::OwnershipErrorKind) -> bool {
        self.strict_core || crate::ownership::kind_blocks_production(kind)
    }

    fn total_errors(&self) -> usize {
        let mut n = self.parsed.errors.len();
        if let Some(ref r) = self.resolved {
            n += r
                .errors
                .iter()
                .filter(|e| !crate::resolver::resolve_kind_is_note(&e.kind))
                .count();
        }
        if let Some(ref t) = self.typed {
            n += t.errors.len();
        }
        if let Some(ref e) = self.effects {
            // Note-severity effect diagnostics never count toward the exit
            // code. `kind_is_note` is the single definition of that set
            // (B-2026-08-21-2) — deliberately NOT `kind_blocks_production`,
            // which also excludes `TargetGateViolation`; that one does not
            // block a build but IS counted here and reported by `check`.
            n += e
                .errors
                .iter()
                .filter(|e| {
                    // Neither the note band nor the WARNING band counts toward
                    // the exit code: `pure_loop_in_par` is advisory, and
                    // `check` reporting a nonzero status for it would make
                    // every Mend/`karac fix` cycle treat an intentional bounded
                    // loop as a failure (B-2026-08-21-2).
                    !crate::effectchecker::kind_is_note(&e.kind)
                        && !crate::effectchecker::kind_is_lint_warning(&e.kind)
                })
                .count();
        }
        if let Some(ref o) = self.ownership {
            // B-2026-07-31-29: count only the kinds that also stop a build, so
            // `karac check`'s exit code and `karac build`'s gate agree. Counting
            // every kind here is what made `check` exit 1 on a `UseAfterMove`
            // that `build` compiles by design. The advisory kinds are still
            // RENDERED — they stay in the diagnostic stream and in
            // `--output=json` — they just no longer decide the exit code.
            n += o
                .errors
                .iter()
                .filter(|e| self.is_fatal_ownership_kind(&e.kind))
                .count();
        }
        if let Some(ref esc) = self.provider_escape {
            n += esc.len();
        }
        if let Some(ref s) = self.simd_errors {
            n += s.len();
        }
        if let Some(ref c) = self.comptime_errors {
            n += c.len();
        }
        n + self.lint_error_count()
    }
}

// ── Text Output ─────────────────────────────────────────────────

fn print_text_diagnostics(pipeline: &Pipeline) {
    for block in render_text_diagnostics(pipeline) {
        eprintln!("{block}");
    }
}

/// Render the source line a diagnostic points at, with a caret run under the
/// spanned text.
///
/// Every phase already carries a precise `(line, column, length)` span and the
/// JSON renderer already exposes the structured fields, but the human renderer
/// printed only `file:line:col: message` — so a reader got a coordinate and had
/// to go find the code themselves, on a compiler whose pitch is diagnostic
/// quality. This closes that asymmetry at the rendering layer; no diagnostic
/// data changes.
///
/// Returns `None` — and the caller then prints the header alone, exactly as
/// before — when there is no single source text (project mode builds a
/// synthetic super-program and sets `source: None`, B-2026-08-04-7), or when
/// the span does not land in it. A diagnostic is still strictly better than a
/// panic here, so every failure path degrades to today's output.
fn diagnostic_snippet(
    source: Option<&str>,
    line: usize,
    column: usize,
    length: usize,
) -> Option<String> {
    let src = source?;
    if line == 0 || column == 0 {
        return None;
    }
    let line_text = src.lines().nth(line - 1)?;
    let gutter = line.to_string();
    let pad = " ".repeat(gutter.len());
    // Build the caret's left padding from the line's OWN leading characters,
    // keeping tabs as tabs: a space-per-tab would misalign the caret under any
    // tab width but 1, and tab-indented Kāra is legal.
    let prefix: String = line_text
        .chars()
        .take(column - 1)
        .map(|c| if c == '\t' { '\t' } else { ' ' })
        .collect();
    // Clamp to this line: a span covering several lines underlines the first
    // one to its end rather than running past it. `max(1)` keeps a zero-length
    // span (an insertion point) visible as a single caret.
    let width = line_text
        .chars()
        .skip(column - 1)
        .take(length.max(1))
        .count()
        .max(1);
    Some(format!(
        "\n{pad} |\n{gutter} | {line_text}\n{pad} | {prefix}{}",
        "^".repeat(width)
    ))
}

/// `header` plus its source snippet, when one can be rendered.
fn with_snippet(
    header: String,
    source: Option<&str>,
    line: usize,
    column: usize,
    length: usize,
) -> String {
    match diagnostic_snippet(source, line, column, length) {
        Some(snip) => header + &snip,
        None => header,
    }
}

/// Render the text-mode diagnostic stream as one string block per
/// diagnostic (multi-line for diagnostics that carry notes/help).
/// Factored out of `print_text_diagnostics` for the multi-target check
/// driver, which compares rendered blocks across per-target pipeline
/// runs to deduplicate target-agnostic findings (`cmd_check_targets`).
/// Render one lint diagnostic as a text block, for the lints wired onto the
/// compile path by B-2026-08-18-2. Factored so the three call sites cannot
/// drift in severity word or span formatting; `must_use` keeps its own inline
/// block because it also carries `help` / `note` continuation lines.
fn render_lint_block_text(
    lint_name: &str,
    is_error: bool,
    message: &str,
    filename: &str,
    span: &crate::token::Span,
    source: Option<&str>,
) -> String {
    let severity = if is_error { "error" } else { "warning" };
    with_snippet(
        format!(
            "{severity}[{lint_name}]: {filename}:{}:{}: {message}",
            span.line, span.column
        ),
        source,
        span.line,
        span.column,
        span.length,
    )
}

/// The rendered blocks for `TypeCheckResult::warnings` — the channel every
/// `type_lint_warning` lint rides (`deprecated`, `unstable_api`, …) plus the
/// CLI-attached `map_value_clone_reinsert`.
///
/// Extracted so `karac run` can render the SAME blocks (B-2026-08-18-20). It
/// had its own lint block for `must_use` and nothing at all for this channel,
/// so `karac run` and `karac run --interp` were both silent on `#[deprecated]`
/// while `check` reported it — an inconsistency inside one lane, since the two
/// lints differ only in which channel they ride. `run` cannot simply call
/// `render_text_diagnostics`: that also renders `must_use`, which `run` already
/// prints through its own block with its own continuation lines, so it would
/// double-print.
///
/// The bracket names the LINT when there is one — that is what `-A <name>`
/// takes, so it is the actionable label — and falls back to the catalogue code
/// JSON reports (review-thread ruling 2026-11-16).
pub(crate) fn render_typecheck_warning_blocks(
    typed: &crate::typechecker::TypeCheckResult,
    filename: &str,
    source: Option<&str>,
) -> Vec<String> {
    typed
        .warnings
        .iter()
        .map(|warn| {
            let label = warn
                .lint_name
                .as_deref()
                .unwrap_or_else(|| crate::cli::diag_json::type_warning_code(&warn.kind));
            let mut block = with_snippet(
                format!(
                    "warning[{label}]: {}:{}:{}: {}",
                    filename, warn.span.line, warn.span.column, warn.message
                ),
                source,
                warn.span.line,
                warn.span.column,
                warn.span.length,
            );
            if let Some(help) = &warn.help {
                block.push_str(&format!("\n  help: {help}"));
            }
            block
        })
        .collect()
}

fn render_text_diagnostics(pipeline: &Pipeline) -> Vec<String> {
    let filename = &pipeline.filename;
    let source = pipeline.source.as_deref();
    let mut out: Vec<String> = Vec::new();
    for err in &pipeline.parsed.errors {
        out.push(with_snippet(
            format!(
                "error[{}]: {}:{}:{}: {}",
                err.kind.code(),
                filename,
                err.span.line,
                err.span.column,
                err.message
            ),
            source,
            err.span.line,
            err.span.column,
            err.span.length,
        ));
    }
    if let Some(ref r) = pipeline.resolved {
        for err in &r.errors {
            // Note-severity resolve diagnostics render `warning[resolve]`
            // (B-2026-08-21-2 follow-up) — one predicate, so this renderer
            // cannot disagree with the exit-code count.
            let sev = if crate::resolver::resolve_kind_is_note(&err.kind) {
                "warning"
            } else {
                "error"
            };
            // B-2026-08-25-24 — a LINT-BACKED resolve diagnostic names its
            // lint, not the phase, exactly as the typecheck renderers below
            // already do. `warning[resolve]` left the reader with nothing to
            // pass to `#[allow(...)]`: the bracket said "resolve", which is not
            // a lint, and the message text does not repeat the name.
            // Otherwise the bracket is the catalogue code, the one JSON
            // reports (review-thread ruling 2026-11-16): `error[resolve]`
            // named the phase, which no index or `--explain` takes.
            let label = crate::resolver::resolve_kind_lint_name(&err.kind)
                .unwrap_or_else(|| crate::cli::diag_json::resolve_error_code(&err.kind));
            let mut block = with_snippet(
                format!(
                    "{sev}[{label}]: {}:{}:{}: {}",
                    filename, err.span.line, err.span.column, err.message
                ),
                source,
                err.span.line,
                err.span.column,
                err.span.length,
            );
            // The suggestion, as a package's renderer prints it: a name to
            // put in place reads as a correction, anything else is the help.
            // A message that already names it (`..., did you mean `x`?`)
            // is not repeated.
            if let Some(s) = err
                .suggestion
                .as_ref()
                .filter(|s| !err.message.contains(s.as_str()))
            {
                if err.replacement.is_some() && !s.contains(' ') {
                    block.push_str(&format!("\n  help: did you mean `{s}`?"));
                } else {
                    block.push_str(&format!("\n  help: {s}"));
                }
            }
            out.push(block);
        }
    }
    if let Some(ref t) = pipeline.typed {
        for err in &t.errors {
            // A PROMOTED LINT names its lint, not the phase. `-D deprecated`
            // routes the entry here as an error, and `error[typecheck]` left
            // the author with no way back to the `-A <name>` that governs it
            // — the more so since B-2026-08-18-25 stopped the message from
            // repeating the lint name itself. The bracket is the actionable
            // label in the warning renderer below for exactly this reason;
            // this is the same rule on the promoted side.
            // Otherwise the catalogue code, as JSON reports it.
            let label = err
                .lint_name
                .as_deref()
                .unwrap_or_else(|| crate::cli::diag_json::type_error_code(&err.kind));
            let mut block = with_snippet(
                format!(
                    "error[{label}]: {}:{}:{}: {}",
                    filename, err.span.line, err.span.column, err.message
                ),
                source,
                err.span.line,
                err.span.column,
                err.span.length,
            );
            if let Some(help) = &err.help {
                block.push_str(&format!("\n  help: {help}"));
            }
            out.push(block);
        }
        // `TypeCheckResult::warnings` — the channel every `type_lint_warning`
        // lint rides (`deprecated`, `unstable_api`, …) plus the CLI-attached
        // `map_value_clone_reinsert`. The JSON emitter has always rendered it;
        // the text renderer dropped it entirely, so `karac check` printed
        // "All checks passed." while `--output=json` carried a warning for the
        // same program. The bracket names the LINT when there is one — that is
        // what `-A <name>` takes, so it is the actionable label — and falls
        // back to the phase, matching the `error[typecheck]` convention above.
        out.extend(render_typecheck_warning_blocks(t, filename, source));
    }
    // B-2026-08-17-37 — `must_use` on the COMPILE path. The lint ran only
    // from `cmd_run`, so `karac check` printed "All checks passed." and
    // `karac build` printed only "Built: …" for a program `karac run` warned
    // about. design.md § must_use calls it a compile warning; the JSON twin of
    // this block lives in `diag_json::collect_diagnostics`, and both read the
    // same lint with the same overrides so the two renderings cannot disagree.
    // Rendered here rather than pushed into `TypeCheckResult::warnings` so the
    // lint keeps its own `help`/`note` continuation lines.
    for diag in crate::must_use_lint::check_implicit_must_use(
        &pipeline.parsed.program,
        pipeline.typed.as_ref(),
        &pipeline.lint_overrides,
    ) {
        let severity = if diag.level == crate::must_use_lint::LintLevel::Error {
            "error"
        } else {
            "warning"
        };
        let mut block = with_snippet(
            format!(
                "{severity}[{}]: {}:{}:{}: {}",
                diag.lint_name, filename, diag.span.line, diag.span.column, diag.message
            ),
            source,
            diag.span.line,
            diag.span.column,
            diag.span.length,
        );
        if let Some(help) = &diag.help {
            block.push_str(&format!("\n  = help: {help}"));
        }
        if let Some(note) = &diag.note {
            block.push_str(&format!("\n  = note: {note}"));
        }
        out.push(block);
    }
    // B-2026-08-18-2 — the three SIBLING lints that were also invoked only
    // from `cmd_run`, joining `must_use` on the compile path. Which three, and
    // why not all five, is a measurement rather than a judgement call: sweeping
    // `karac check` over the 955-file examples + katas corpus with all five
    // wired produced 70 new diagnostics, and reading them split the set in two.
    //
    //   * `undocumented_unsafe` — 2 diagnostics, both on real user `unsafe`
    //     blocks with valid spans. One was a false positive on a MULTI-LINE
    //     `// Safety:` comment, fixed in the same change (see
    //     `check_unsafe_span`); the other is a genuine undocumented block.
    //   * `unsafe_op_in_unsafe_fn`, `ffi_float_eq` — 0 diagnostics. Silent on
    //     the whole corpus, so wiring them changes no existing output.
    //
    // The other two — `missing_must_use` and `missing_track_caller` — are NOT
    // here, and deliberately: they produced 68 of the 70, every one of them
    // rendered against the USER's filename with the baked stdlib item's own
    // span. `examples/deferred/autograd_training.kara` is 88 lines and drew diagnostics
    // at lines 378 and 387. Those are stdlib-hygiene findings pointing at
    // coordinates that do not exist in the file named, so putting them on the
    // JSON feed would feed the Mend loop 68 unresolvable locations — the exact
    // harm this row exists to prevent. Filed separately.
    for (lint_name, is_error, message, span, help) in
        crate::cli::diag_json::lint_entries_for_compile_path(pipeline)
    {
        let mut block =
            render_lint_block_text(&lint_name, is_error, &message, filename, &span, source);
        if let Some(help) = help {
            block.push_str(&format!("\n  = help: {help}"));
        }
        out.push(block);
    }
    if let Some(ref e) = pipeline.effects {
        for err in &e.errors {
            // NOTE-severity effect diagnostics — one shared predicate, so
            // this renderer cannot drift from the exit-code count above
            // (B-2026-08-21-2). Not `kind_blocks_production`:
            // `TargetGateViolation` prints `error[E0411]` on this path.
            let mut block = if crate::effectchecker::kind_is_lint_warning(&err.kind) {
                // design.md spells this band `warn[<lint>]`, so it renders as a
                // warning rather than the `error[<code>]` default below — it
                // blocks nothing (B-2026-08-21-2).
                with_snippet(
                    format!(
                        "warning[pure_loop_in_par]: {}:{}:{}: {}",
                        filename, err.span.line, err.span.column, err.message
                    ),
                    source,
                    err.span.line,
                    err.span.column,
                    err.span.length,
                )
            } else if crate::effectchecker::kind_is_note(&err.kind) {
                let (code, _) = crate::cli::diag_json::effect_error_code(&err.kind);
                with_snippet(
                    format!(
                        "note[{code}]: {}:{}:{}: {}",
                        filename, err.span.line, err.span.column, err.message
                    ),
                    source,
                    err.span.line,
                    err.span.column,
                    err.span.length,
                )
            } else {
                let (code, _) = crate::cli::diag_json::effect_error_code(&err.kind);
                with_snippet(
                    format!(
                        "error[{code}]: {}:{}:{}: {}",
                        filename, err.span.line, err.span.column, err.message
                    ),
                    source,
                    err.span.line,
                    err.span.column,
                    err.span.length,
                )
            };
            if let Some(help) = &err.help {
                block.push_str(&format!("\n  help: {help}"));
            }
            out.push(block);
        }
    }
    if let Some(ref o) = pipeline.ownership {
        for err in &o.errors {
            // B-2026-07-31-29: the label follows the same fatal/advisory split
            // that decides the exit code, so the rendered severity and the
            // outcome cannot contradict each other. Before, every kind printed
            // `error[ownership]` — including the advisory `UseAfterMove` that
            // codegen compiles by design — which produced the nonsense pairing
            // of an `error[…]` line immediately followed by `All checks passed.`
            //
            // The bracket is the catalogue code JSON reports (review-thread
            // ruling 2026-11-16).
            let code = crate::cli::diag_json::ownership_code(&err.kind);
            let label = if pipeline.is_fatal_ownership_kind(&err.kind) {
                format!("error[{code}]")
            } else {
                format!("warning[{code}]")
            };
            // An ownership error's `suggestion` had never reached the terminal:
            // this loop printed only `message`, while the sibling notes loop
            // below prints `help:`. So every carefully-written migration
            // suggestion — including E_CONCURRENT_SHARED_STRUCT's, which is the
            // one place the `sync struct` answer is spelled out — was visible
            // only to a reader of the compiler source. Print it, in the same
            // `help:` shape the notes loop uses.
            let mut block = with_snippet(
                format!(
                    "{}: {}:{}:{}: {}",
                    label, filename, err.span.line, err.span.column, err.message
                ),
                source,
                err.span.line,
                err.span.column,
                err.span.length,
            );
            if let Some(ref sugg) = err.suggestion {
                write!(block, "\n  help: {sugg}").unwrap();
            }
            out.push(block);
        }
        // RC-fallback (and other ownership) notes must reach the terminal too.
        // The ownership pass records every RC insertion as a `RcFallbackNote`
        // in `o.notes` (design.md § Part 4 *Note policy*: the note "fires by
        // default" so RC overhead — a silent heap-box + refcount — is visible
        // at the default build surface). The JSON/LSP path renders these
        // (`collect_diagnostics`); without this loop the human text renderer
        // iterated only `o.errors`, leaving `karac build` silent about RC
        // fallback. `RcFallbackNote` uses the design's Tier-1 `perf[rc-fallback]`
        // label; other note kinds (e.g. the unused-`mut`-capture note) render as
        // `note[ownership]`. Suppression (`#[allow(rc_fallback)]`) is already
        // applied upstream in `emit_rc_fallback_notes`, so whatever survives
        // into `o.notes` is meant to be shown.
        for note in &o.notes {
            let label = match note.kind {
                crate::ownership::OwnershipErrorKind::RcFallbackNote => "perf[rc-fallback]",
                _ => "note[ownership]",
            };
            let mut block = with_snippet(
                format!(
                    "{}: {}:{}:{}: {}",
                    label, filename, note.span.line, note.span.column, note.message
                ),
                source,
                note.span.line,
                note.span.column,
                note.span.length,
            );
            if let Some(ref s) = note.suggestion {
                write!(block, "\n  help: {s}").unwrap();
            }
            out.push(block);
        }
    }
    if let Some(ref esc) = pipeline.provider_escape {
        for err in esc {
            out.push(format!(
                "error[E0600]: {}:{}:{}: {}",
                filename,
                err.closure_span.line,
                err.closure_span.column,
                err.message()
            ));
        }
    }
    if let Some(ref simd) = pipeline.simd_errors {
        for err in simd {
            out.push(format!(
                "error[E_REQUIRE_SIMD]: {}:{}:{} (in `{}`): {}\n  help: {}",
                filename,
                err.span.line,
                err.span.column,
                err.func_name,
                err.message(),
                err.help(),
            ));
        }
    }
    if let Some(ref comptime) = pipeline.comptime_errors {
        for err in comptime {
            // The message already carries its `error[E_COMPTIME_*]:` prefix.
            out.push(with_snippet(
                format!(
                    "error[comptime]: {}:{}:{}: {}",
                    filename, err.span.line, err.span.column, err.message
                ),
                source,
                err.span.line,
                err.span.column,
                err.span.length,
            ));
        }
    }
    out.into_iter()
        .filter(|block| !pipeline.is_dependency_warning_block(block))
        .map(|block| hoist_embedded_code(&block))
        .collect()
}

/// A message that opens with its own `error[E_NAME]: ` (the spec's symbolic
/// code, written into the text by the phase that makes it) is printed with
/// that code as its one header, `error[E_NAME]: f.kara:2:1: cannot ...`,
/// as the book quotes it, where it used to follow the phase's header
/// (`error[typecheck]: f.kara:2:1: error[E_NAME]: ...`, B-2026-11-08-41).
fn hoist_embedded_code(block: &str) -> String {
    let (first, rest) = match block.split_once('\n') {
        Some((f, r)) => (f, Some(r)),
        None => (block, None),
    };
    let Some((head, code, message)) = split_embedded_code_line(first) else {
        return block.to_string();
    };
    let line = format!(
        "{head_sev}[{code}]{tail}: {message}",
        head_sev = &head[..head.find('[').unwrap_or(0)],
        tail = &head[head.find("]").map_or(head.len(), |i| i + 1)..],
    );
    match rest {
        Some(r) => format!("{line}\n{r}"),
        None => line,
    }
}

/// `(header, code, message)` of a rendered first line
/// `sev[label]: file:line:col: error[E_NAME]: message`, when it has one.
fn split_embedded_code_line(line: &str) -> Option<(&str, &str, &str)> {
    let at = line.find(": error[E_")?;
    let head = &line[..at];
    if !head.contains("]: ") {
        return None;
    }
    let after = &line[at + ": error[".len()..];
    let close = after.find("]: ")?;
    let code = &after[..close];
    if !code
        .chars()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    {
        return None;
    }
    Some((head, code, &after[close + "]: ".len()..]))
}

/// A diagnostic message without the `error[E_NAME]: ` it opens with, and
/// that code: the JSON carries the code in `symbol` and the message
/// without it (B-2026-11-08-41).
/// The code a diagnostic record carries, its `parent_code` and its message:
/// a message that opens with a symbolic code (`error[E_X]: ...`) gives `E_X`
/// as the code, without the tag, and the kind's own code as the parent when
/// the two differ. Otherwise the kind's code, no parent, the message as is.
pub(crate) fn specific_code<'a>(
    kind_code: &'a str,
    message: &'a str,
) -> (&'a str, Option<&'a str>, &'a str) {
    match strip_embedded_code(message) {
        (Some(symbol), rest) if symbol != kind_code => (symbol, Some(kind_code), rest),
        (Some(_), rest) => (kind_code, None, rest),
        (None, _) => (kind_code, None, message),
    }
}

pub(crate) fn strip_embedded_code(message: &str) -> (Option<&str>, &str) {
    if let Some(after) = message.strip_prefix("error[E_") {
        if let Some(close) = after.find("]: ") {
            let code = &message["error[".len().."error[E_".len() + close];
            if code
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            {
                return (Some(code), &after[close + "]: ".len()..]);
            }
        }
    }
    (None, message)
}

/// core-semantics.md §12 (D6): a call through a non-escaping function-typed
/// parameter has the effects of the argument passed, charged to the caller.
/// The library's closure parameters (`f: own OnceFn() -> T`) carry no effect
/// clause, which the effect checker reads as a pure slot; under `karac check`
/// with the library appended they take the argument's effects instead.
fn library_closures_take_their_callers_effects(program: &mut crate::ast::Program, user_len: usize) {
    use crate::ast::{EffectSpec, ImplItem, Item, Param, TraitItem, TypeKind};
    let open = |at: usize, params: &mut [Param]| {
        if at < user_len {
            return;
        }
        for p in params {
            if let TypeKind::FnType { effect_spec, .. } = &mut p.ty.kind {
                if effect_spec.is_none() {
                    *effect_spec = Some(EffectSpec::Polymorphic);
                }
            }
        }
    };
    for item in &mut program.items {
        match item {
            Item::Function(f) => open(f.span.offset, &mut f.params),
            Item::TraitDef(t) => {
                for it in &mut t.items {
                    if let TraitItem::Method(m) = it {
                        open(m.span.offset, &mut m.params);
                    }
                }
            }
            Item::ImplBlock(b) => {
                for it in &mut b.items {
                    if let ImplItem::Method(f) = it {
                        open(f.span.offset, &mut f.params);
                    }
                }
            }
            _ => {}
        }
    }
}

/// The names of the functions the appended library declares, keyed as the
/// effect checker keys them.
fn library_fn_names(
    program: &crate::ast::Program,
    user_len: usize,
) -> std::collections::HashSet<String> {
    use crate::ast::{ImplItem, Item, TraitItem, TypeKind};
    let mut out = std::collections::HashSet::new();
    for item in &program.items {
        match item {
            Item::Function(f) if f.span.offset >= user_len => {
                out.insert(f.name.clone());
            }
            Item::ImplBlock(b) if b.span.offset >= user_len => {
                let TypeKind::Path(path) = &b.target_type.kind else {
                    continue;
                };
                let Some(ty) = path.segments.last() else {
                    continue;
                };
                for it in &b.items {
                    if let ImplItem::Method(f) = it {
                        out.insert(format!("{ty}.{}", f.name));
                    }
                }
            }
            Item::TraitDef(t) if t.span.offset >= user_len => {
                for it in &t.items {
                    if let TraitItem::Method(m) = it {
                        out.insert(format!("{}.{}", t.name, m.name));
                    }
                }
            }
            _ => {}
        }
    }
    // The conversion traits' methods the effect checker registers itself,
    // with no source behind them, are the library's too: they are no
    // program's public functions (`public_function_effects` listed them for
    // any program with a `pub fn`).
    for name in [
        "From.from",
        "Into.into",
        "TryFrom.try_from",
        "TryInto.try_into",
    ] {
        out.insert(name.to_string());
    }
    out
}

/// Whether `src` names the serde surface, which only the Kāra library
/// defines (`#[derive(Serialize)]`, `Json`, `DeserializeError`;
/// B-2026-10-12-23).
fn uses_serde(src: &str) -> bool {
    crate::tokenize(src).iter().any(|t| {
        matches!(&t.token, crate::token::Token::Identifier { name, .. }
            if matches!(name.as_str(), "Serialize" | "Deserialize" | "Json" | "DeserializeError" | "Serializer" | "Deserializer"))
    })
}

/// The span at source `line:column` (both from 1) of `src`, over the name or
/// path that starts there (`self.index`), else one character.
/// Where `src` writes `with _`, each span covering both tokens, with the
/// offset the annotation's deletion starts at: the end of the token before
/// `with`, so `fn f() with _ {` becomes `fn f() {`.
fn with_underscore_spans(src: &str) -> Vec<(crate::token::Span, usize)> {
    use crate::token::Token;
    let tokens = crate::tokenize(src);
    (0..tokens.len().saturating_sub(1))
        .filter(|&i| {
            matches!(&tokens[i].token, Token::Identifier { name, raw: false } if name == "with")
                && matches!(tokens[i + 1].token, Token::Underscore)
        })
        .map(|i| {
            let (w, u) = (&tokens[i], &tokens[i + 1]);
            let span = crate::token::Span {
                length: u.span.offset + u.span.length - w.span.offset,
                ..w.span
            };
            let from = match i.checked_sub(1) {
                Some(p) => tokens[p].span.offset + tokens[p].span.length,
                None => w.span.offset,
            };
            (span, from)
        })
        .collect()
}

/// B-2026-10-19-40, core semantics §12: a call through a function-typed
/// parameter has the effects of the argument each caller passes, charged to
/// that caller. The legacy effect checker reads a parameter typed `Fn(...)`
/// with no effect clause as pure and refuses an effectful argument (E0404);
/// it already gives the §12 rule to `with _`, the spelling Amendment 6
/// removed, so the v2 commands give an unannotated function-typed parameter
/// that meaning before effect checking. Typechecking has run by then, so the
/// type a parameter has is unchanged.
fn fn_params_take_argument_effects(program: &mut crate::ast::Program) {
    use crate::ast::{EffectSpec, ImplItem, Item, Param, TraitItem, TypeKind};
    fn params(ps: &mut [Param]) {
        for p in ps {
            if let TypeKind::FnType { effect_spec, .. } = &mut p.ty.kind {
                if effect_spec.is_none() {
                    *effect_spec = Some(EffectSpec::Polymorphic);
                }
            }
        }
    }
    for item in &mut program.items {
        match item {
            Item::Function(f) => params(&mut f.params),
            Item::ImplBlock(b) => {
                for i in &mut b.items {
                    if let ImplItem::Method(m) = i {
                        params(&mut m.params);
                    }
                }
            }
            Item::TraitDef(t) => {
                for i in &mut t.items {
                    if let TraitItem::Method(m) = i {
                        params(&mut m.params);
                    }
                }
            }
            _ => {}
        }
    }
}

fn source_span_at(src: &str, at: Option<(usize, usize)>) -> Option<crate::token::Span> {
    let (line, column) = at?;
    let start: usize = src
        .split_inclusive('\n')
        .take(line.checked_sub(1)?)
        .map(str::len)
        .sum();
    let offset = start + column.checked_sub(1)?;
    let rest = src.get(offset..)?;
    let length = rest
        .char_indices()
        .find(|(_, c)| !(c.is_alphanumeric() || *c == '_' || *c == '.'))
        .map_or(rest.len(), |(i, _)| i)
        .max(1);
    Some(crate::token::Span {
        offset,
        length,
        line,
        column,
    })
}

/// The byte offset of a `line:column` in `src`.
fn offset_at(src: &str, (line, column): (usize, usize)) -> Option<usize> {
    let start: usize = src
        .split_inclusive('\n')
        .take(line.checked_sub(1)?)
        .map(str::len)
        .sum();
    Some(start + column.checked_sub(1)?)
}

/// Whether `t` is a `shared` struct or enum, or a `shared` handle type.
fn is_shared_type(
    typed: &crate::typechecker::TypeCheckResult,
    t: &crate::typechecker::types::Type,
) -> bool {
    use crate::typechecker::types::Type;
    match t {
        Type::Shared(_) => true,
        Type::Named { name, .. } => typed
            .struct_info
            .get(name)
            .map(|s| s.is_shared)
            .or_else(|| typed.enum_info.get(name).map(|en| en.is_shared))
            .unwrap_or(false),
        _ => false,
    }
}

/// The `shared` type an E0516's borrow lends, when the borrow is of one:
/// the borrow expression is a `ref T` or an `Option[ref T]` with `T`
/// `shared` (`m.get(k)` over a `Map[K, Ent]`). Its name, for the help.
fn e0516_shared_referent(
    src: &str,
    typed: &crate::typechecker::TypeCheckResult,
    e: &crate::mir::BorrowError,
) -> Option<String> {
    use crate::typechecker::types::Type;
    let loan = offset_at(src, e.loan_at?)?;
    let (_, ty) = typed
        .expr_types
        .iter()
        .filter(|(k, _)| k.0 == loan && k.1 > 0)
        .max_by_key(|(k, _)| k.1)?;
    let inner = match ty {
        Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
        Type::Named { name, args } if name == "Option" && args.len() == 1 => match &args[0] {
            Type::Ref(inner) | Type::MutRef(inner) => inner.as_ref(),
            _ => return None,
        },
        _ => return None,
    };
    is_shared_type(typed, inner).then(|| crate::typechecker::types::type_display(inner))
}

/// Whether `name` is bound to a `TaskGroup` in `src`: `let group =
/// TaskGroup.new()` (or `.isolating()`), or a parameter `group: ref
/// TaskGroup`.
fn is_task_group(src: &str, name: &str) -> bool {
    let n = regex::escape(name);
    regex::Regex::new(&format!(
        r"\blet\s+(?:mut\s+)?{n}\s*(?::\s*(?:Isolating|Task)Group\s*)?=\s*(?:TaskGroup\s*\.\s*(?:new|isolating)|IsolatingGroup\s*\.\s*new)\s*\(|[(,]\s*{n}\s*:\s*(?:mut\s+)?(?:ref\s+)?(?:Task|Isolating)Group\b"
    ))
    .is_ok_and(|r| r.is_match(src))
}

/// The byte offset of the `}` closing the `{` at `open`, skipping string
/// and character literals.
fn closing_brace(src: &str, open: usize) -> Option<usize> {
    let b = src.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < b.len() {
        match b[i] {
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The machine-applicable repair for an E0509 whose view is an element of
/// an owned collection a bare `for` walks, stored where no view may go
/// (`for next in links { tx.send(next) }`, kata 1242): a bare `for`
/// borrows what it walks (core semantics §4.5), and `.into_iter()` moves
/// the elements out. Only for a `let`-bound local of a collection type
/// that the function does not name after the loop.
fn for_into_iter_fix(
    src: &str,
    typed: &crate::typechecker::TypeCheckResult,
    e: &crate::mir::BorrowError,
) -> Option<crate::typechecker::FixIt> {
    use crate::typechecker::types::Type;
    let name = e.place.as_deref()?;
    if !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    let loan = offset_at(src, e.loan_at?)?;
    let n = regex::escape(name);
    let head = regex::Regex::new(&format!(r"^for\s+[^{{]*?\s+in\s+({n})\s*\{{")).ok()?;
    let rest = src.get(loan..)?;
    let at = head.captures(rest)?.get(1)?;
    let iterable = loan + at.start();
    let owned = typed
        .expr_types
        .iter()
        .any(|(k, t)| k.0 == iterable && k.1 == name.len() && matches!(t, Type::Named { .. }));
    if !owned {
        return None;
    }
    // Bound by a `let` in this function, before the loop.
    let fn_start = src[..loan].rfind("fn ")?;
    let bound = regex::Regex::new(&format!(r"\blet\s+[^=;]*\b{n}\b[^=;]*=")).ok()?;
    if !bound.is_match(&src[fn_start..loan]) {
        return None;
    }
    // Not named after the loop, up to the function's end.
    let close = closing_brace(src, loan + head.find(rest)?.end() - 1)?;
    let after = &src[close + 1..];
    let fn_end = after.find("\n}").map_or(after.len(), |i| i + 1);
    let named = regex::Regex::new(&format!(r"\b{n}\b")).ok()?;
    if named.is_match(&after[..fn_end]) {
        return None;
    }
    let offset = loan + at.end();
    let before = &src[..offset];
    let line = before.matches('\n').count() + 1;
    let column = offset - before.rfind('\n').map_or(0, |i| i + 1) + 1;
    Some(crate::typechecker::FixIt {
        span: crate::token::Span {
            offset,
            length: 0,
            line,
            column,
        },
        replacement: ".into_iter()".to_string(),
    })
}

/// The machine-applicable repair for an E0509 whose view is a `Str` field
/// of the program's own struct, stored where no view may go (a `Mutex`'s
/// value, a `shared` value): the field's declared type becomes `String`
/// (core semantics §5.7, B-2026-11-18-76). The sites that build the struct
/// from a `Str` then take `.to_string()`, the next round's own fix.
fn view_field_owned_fix(
    src: &str,
    e: &crate::mir::BorrowError,
) -> Option<crate::typechecker::FixIt> {
    let (adt, field, fty) = e.view_field.as_ref()?;
    if fty != "Str" || field.contains('.') {
        return None;
    }
    let head =
        regex::Regex::new(&format!(r"\bstruct\s+{}\b[^{{;]*\{{", regex::escape(adt))).ok()?;
    let decls: Vec<_> = head.find_iter(src).collect();
    // One declaration of that name, so the edit cannot land on another.
    let [decl] = decls.as_slice() else {
        return None;
    };
    let body_start = decl.end();
    let body_len = src[body_start..].find('}')?;
    let body = &src[body_start..body_start + body_len];
    let f = regex::Regex::new(&format!(
        r"(?:^|[,{{\s])(?:pub\s+)?{}\s*:\s*(Str)\b",
        regex::escape(field)
    ))
    .ok()?;
    let m = f.captures(body)?.get(1)?;
    let offset = body_start + m.start();
    let before = &src[..offset];
    let line = before.matches('\n').count() + 1;
    let column = offset - before.rfind('\n').map_or(0, |i| i + 1) + 1;
    Some(crate::typechecker::FixIt {
        span: crate::token::Span {
            offset,
            length: 3,
            line,
            column,
        },
        replacement: "String".to_string(),
    })
}

/// The machine-applicable repair for an E0516 whose holder is a pattern
/// binding of a part of a `mut ref` scrutinee that the arm only reads
/// (`match self.slots[i] { Some(d) => self.find(d) }` in a `mut ref self`
/// method): `Some(ref d)`. The binding is then a shared borrow and the
/// scrutinee is reborrowed shared, so reading `self` beside it is allowed
/// (core semantics §4.6, §5.6; B-2026-11-17-152).
fn ref_binding_fix(src: &str, e: &crate::mir::BorrowError) -> Option<crate::typechecker::FixIt> {
    let name = e.holder_read_only.as_ref()?;
    let loan = offset_at(src, e.loan_at?)?;
    let access = offset_at(src, e.at?)?;
    let between = src.get(loan..access)?;
    // The binding in the arm's pattern, the last one before the access:
    // after `(`, `,`, `{`, `|` or a struct field's `name:`, so never a
    // `let`, a path segment or a binding already marked `ref`/`mut ref`.
    let bind = regex::Regex::new(&format!(
        r"(?:^|[^:])[(,{{|:]\s*({})\s*(?:[),}}|]|=>)",
        regex::escape(name)
    ))
    .ok()?;
    let m = bind.captures_iter(between).last()?.get(1)?;
    let offset = loan + m.start();
    let before = &src[..offset];
    let line = before.matches('\n').count() + 1;
    let column = offset - before.rfind('\n').map_or(0, |i| i + 1) + 1;
    Some(crate::typechecker::FixIt {
        span: crate::token::Span {
            offset,
            length: 0,
            line,
            column,
        },
        replacement: "ref ".to_string(),
    })
}

/// The machine-applicable repair for an E0516 whose holder is bound from a
/// `ref` to a `shared` value (`Some(e) => { let e2 = e; .. }` over
/// `m.get(k)`): `let e2 = *e;`. `*e` on a `ref` to a `shared` value is a
/// second counted handle to the same value, so `e2` holds no borrow of the
/// map and the conflicting borrow of its owner is free (core-semantics §5.4,
/// design.md §11). The probe's LRU cache.
fn shared_handle_copy_fix(
    src: &str,
    typed: &crate::typechecker::TypeCheckResult,
    e: &crate::mir::BorrowError,
) -> Option<crate::typechecker::FixIt> {
    use crate::typechecker::types::Type;
    let holder = e.holder.as_ref()?;
    let loan = offset_at(src, e.loan_at?)?;
    let access = offset_at(src, e.at?)?;
    let between = src.get(loan..access)?;
    let bind = regex::Regex::new(&format!(
        r"\blet\s+(?:mut\s+)?{}(?:\s*:[^=;]*)?\s*=\s*([A-Za-z_]\w*)\s*;",
        regex::escape(holder)
    ))
    .ok()?;
    let ident = bind.captures_iter(between).last()?.get(1)?;
    let offset = loan + ident.start();
    let ty = typed
        .expr_types
        .get(&crate::resolver::SpanKey(offset, ident.len()))?;
    let Type::Ref(inner) = ty else {
        return None;
    };
    if !is_shared_type(typed, inner) {
        return None;
    }
    let before = &src[..offset];
    let line = before.matches('\n').count() + 1;
    let column = offset - before.rfind('\n').map_or(0, |i| i + 1) + 1;
    Some(crate::typechecker::FixIt {
        span: crate::token::Span {
            offset,
            length: 0,
            line,
            column,
        },
        replacement: "*".to_string(),
    })
}

/// A MIR check's error in the program's terms: the places it names as the
/// program spells them, and no block positions.
/// B-2026-10-22-5: the machine-applicable repair for an E0516 whose borrow
/// is a `let` initializer, `let h = m.get(k).unwrap();`,
/// when copying the borrowed value keeps its meaning: a `shared` value is
/// retained (`.clone()`), a `Copy` one is read out (`*`), and an
/// `Option[ref T]` of either becomes `.cloned()`. The binding then owns its
/// value and holds no borrow. Anything else, a plain value whose copy would
/// be a deep clone included, gets no fix-it.
fn held_borrow_copy_fix(
    src: &str,
    typed: &crate::typechecker::TypeCheckResult,
    e: &crate::mir::BorrowError,
) -> Option<crate::typechecker::FixIt> {
    use crate::typechecker::types::Type;
    e.holder.as_ref()?;
    let (line, column) = e.loan_at?;
    let line_start: usize = src
        .split_inclusive('\n')
        .take(line.checked_sub(1)?)
        .map(str::len)
        .sum();
    let loan = line_start + column.checked_sub(1)?;
    // The borrow may be an argument of the initializer (`let h =
    // first(v);`, B-2026-10-25-7), so the initializer starts after the
    // line's `let .. =` when it has one, else at the borrow.
    let let_head =
        regex::Regex::new(r"^\s*let\s+(mut\s+)?[A-Za-z_]\w*(\s*:[^=;]*)?\s*=\s*").unwrap();
    // Or the scrutinee of a `while let` / `if let` (`while let Some(top) =
    // stack.last() {`), whose pattern holds the borrow until the body ends,
    // or of a `match` (`match at.kids.get(name) {`, kata 1166, B-2026-11-15-49),
    // whose arms' bindings hold it.
    let cond_head =
        regex::Regex::new(r"^\s*(?:(\}\s*else\s+)?(while|if)\s+let\s+[^=;{]*?=\s*|match\s+)")
            .unwrap();
    // Or a `match` that is itself a `let`'s initializer (`let now = match
    // m.get(k) {`, kata 1244, B-2026-11-20-81): its arms hold the borrow
    // as a bare `match`'s do, and the `let` binds whatever they make.
    let let_match =
        regex::Regex::new(r"^\s*let\s+(mut\s+)?[A-Za-z_]\w*(\s*:[^=;]*)?\s*=\s*match\s+").unwrap();
    let head = src.get(line_start..loan);
    let matched = head.is_some_and(|h| let_match.is_match(h));
    let conditional =
        matched || head.is_some_and(|h| !let_head.is_match(h) && cond_head.is_match(h));
    let let_head = if matched {
        let_match
    } else if conditional {
        cond_head
    } else {
        let_head
    };
    let offset = src
        .get(line_start..loan)
        .and_then(|h| let_head.find(h))
        .map_or(loan, |m| line_start + m.end());
    let column = offset - line_start + 1;
    // The initializer: the widest typed expression starting at the borrow
    // and ending at the statement's `;`.
    let (len, ty) = typed
        .expr_types
        .iter()
        .filter(|(k, _)| k.0 == offset && k.1 > 0)
        .max_by_key(|(k, _)| k.1)
        .map(|(k, t)| (k.1, t))?;
    let end = offset + len;
    if conditional && !src.get(end..)?.trim_start().starts_with('{') {
        return None;
    }
    if !conditional {
        if !src.get(end..)?.trim_start().starts_with(';') {
            return None;
        }
        // ... bound by `let [mut] holder [: T] =`, alone on the line before it.
        let head = src.get(line_start..offset)?.trim_end().strip_suffix('=')?;
        if head.ends_with(['=', '!', '<', '>']) {
            return None;
        }
        let head = head.trim().strip_prefix("let ")?.trim_start();
        let head = head.strip_prefix("mut ").unwrap_or(head);
        // The holder may be the binding itself or one taken out of it later
        // (`Some(node) => ..` over `let found = m.get(k);`): either way the
        // borrow is this initializer, and an owned value ends it.
        let name = head.split(':').next()?.trim();
        if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return None;
        }
    }
    let copyable = |t: &Type| -> Option<bool> {
        let shared = match t {
            Type::Shared(_) => true,
            Type::Named { name, .. } => typed
                .struct_info
                .get(name)
                .map(|s| s.is_shared)
                .or_else(|| typed.enum_info.get(name).map(|en| en.is_shared))
                .unwrap_or(false),
            _ => false,
        };
        if shared {
            Some(true)
        } else if crate::ownership::is_copy_type_in_scope(t, typed, &Default::default()) {
            Some(false)
        } else {
            None
        }
    };
    let at = |offset: usize| crate::token::Span {
        offset,
        length: 0,
        line,
        column: column + (offset - (line_start + column - 1)),
    };
    let fix = |offset: usize, text: &str| crate::typechecker::FixIt {
        span: at(offset),
        replacement: text.to_string(),
    };
    if conditional {
        // The scrutinee runs to the body's `{`; only an `Option[ref T]` is
        // copied there, so the pattern binds an owned value.
        return match ty {
            Type::Named { name, args } if name == "Option" && args.len() == 1 => match &args[0] {
                Type::Ref(inner) if copyable(inner).is_some() => Some(fix(end, ".cloned()")),
                _ => None,
            },
            _ => None,
        };
    }
    match ty {
        Type::Ref(inner) => match copyable(inner)? {
            true => Some(fix(end, ".clone()")),
            false => Some(fix(offset, "*")),
        },
        Type::Named { name, args } if name == "Option" && args.len() == 1 => match &args[0] {
            Type::Ref(inner) => copyable(inner).map(|_| fix(end, ".cloned()")),
            _ => None,
        },
        _ => None,
    }
}

/// B-2026-11-21-46: the same repair when the `let` destructures a tuple of
/// borrows, `let (l, r) = segments.floor(x).unwrap();` over a
/// `SortedMap[i64, i64]`: `floor` gives `(ref K, ref V)`, each name holds a
/// borrow of the map, and when every such name is a `Copy` value the copy is
/// the whole remedy. The edit rebinds them after the statement, `let (l, r)
/// = (*l, *r);`, so the names own their values and hold no borrow. A name
/// whose copy would be a deep clone leaves the pattern with no fix-it, as
/// for a single binding.
fn held_tuple_borrow_copy_fix(
    src: &str,
    typed: &crate::typechecker::TypeCheckResult,
    e: &crate::mir::BorrowError,
) -> Option<crate::typechecker::FixIt> {
    use crate::typechecker::types::Type;
    let holder = e.holder.as_deref()?;
    let (line, column) = e.loan_at?;
    let line_start: usize = src
        .split_inclusive('\n')
        .take(line.checked_sub(1)?)
        .map(str::len)
        .sum();
    let loan = line_start + column.checked_sub(1)?;
    // `let (a, b, ..) =`, a flat tuple of plain names and `_`, alone on the
    // line before its initializer.
    let let_head = regex::Regex::new(r"^(\s*)let\s+\(([^()=;:]*)\)\s*=\s*").unwrap();
    let head = src.get(line_start..)?;
    let caps = let_head.captures(head)?;
    let indent = caps.get(1)?.as_str();
    let names: Vec<&str> = caps.get(2)?.as_str().split(',').map(str::trim).collect();
    let plain = |n: &str| {
        n == "_"
            || (n.chars().all(|c| c.is_alphanumeric() || c == '_')
                && n.chars().next().is_some_and(|c| !c.is_ascii_digit()))
    };
    if names.len() < 2 || !names.iter().all(|n| plain(n)) {
        return None;
    }
    let offset = line_start + caps.get(0)?.end();
    if loan < offset {
        return None;
    }
    // The initializer: the widest typed expression from there to the `;`.
    let (len, ty) = typed
        .expr_types
        .iter()
        .filter(|(k, _)| {
            k.0 == offset && k.1 > 0 && src.get(offset + k.1..).is_some_and(|r| r.starts_with(';'))
        })
        .max_by_key(|(k, _)| k.1)
        .map(|(k, t)| (k.1, t))?;
    let end = offset + len;
    if loan >= end {
        return None;
    }
    let Type::Tuple(parts) = ty else {
        return None;
    };
    if parts.len() != names.len() {
        return None;
    }
    // Every name bound to a borrow is rebound to its value; one that is not
    // `Copy` (or is written through) leaves the pattern alone.
    let mut held = Vec::new();
    for (name, part) in names.iter().zip(parts) {
        match part {
            Type::Ref(_) if *name == "_" => {}
            Type::Ref(inner)
                if crate::ownership::is_copy_type_in_scope(inner, typed, &Default::default()) =>
            {
                held.push(*name)
            }
            Type::Ref(_) | Type::MutRef(_) => return None,
            _ => {}
        }
    }
    if !held.contains(&holder) {
        return None;
    }
    let rebind = match held.as_slice() {
        [one] => format!("let {one} = *{one};"),
        many => format!(
            "let ({}) = ({});",
            many.join(", "),
            many.iter()
                .map(|n| format!("*{n}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    let at = end + 1;
    Some(crate::typechecker::FixIt {
        span: crate::token::Span {
            offset: at,
            length: 0,
            line,
            column: at - line_start + 1,
        },
        replacement: format!("\n{indent}{rebind}"),
    })
}

/// B-2026-10-25-7: the machine-applicable repair for an E0516 whose borrow
/// is an argument, `self.note(self.look)` with `note(mut ref self, t: ref
/// Tok)`: the argument is cloned, so the call borrows a temporary and the
/// place is free for the conflicting borrow. Only an argument whose type has
/// a `.clone()` (the method-side predicate, `clonable_expr_spans`).
fn arg_borrow_clone_fix(
    src: &str,
    typed: &crate::typechecker::TypeCheckResult,
    e: &crate::mir::BorrowError,
) -> Option<crate::typechecker::FixIt> {
    use crate::typechecker::types::Type;
    if e.holder.is_some() {
        return None;
    }
    let (line, column) = e.loan_at?;
    let line_start: usize = src
        .split_inclusive('\n')
        .take(line.checked_sub(1)?)
        .map(str::len)
        .sum();
    let offset = line_start + column.checked_sub(1)?;
    // The argument: the widest typed expression starting at the borrow that
    // ends at its `,` or `)`.
    let (key, ty) = typed
        .expr_types
        .iter()
        .filter(|(k, _)| {
            k.0 == offset
                && k.1 > 0
                && src
                    .get(offset + k.1..)
                    .is_some_and(|r| r.trim_start().starts_with([',', ')']))
        })
        .max_by_key(|(k, _)| k.1)?;
    if matches!(ty, Type::Ref(_) | Type::MutRef(_)) || !typed.clonable_expr_spans.contains(key) {
        return None;
    }
    let end = offset + key.1;
    Some(crate::typechecker::FixIt {
        span: crate::token::Span {
            offset: end,
            length: 0,
            line,
            column: column + key.1,
        },
        replacement: ".clone()".to_string(),
    })
}

/// B-2026-11-26-80: the machine-applicable repair for an E0516 on a
/// temporary argument that the call's result still borrows
/// (`let f = make("abc".to_string(), 1);` with `make` returning a view of its
/// parameter): the temporary is bound by a `let` just before the statement,
/// named after the parameter it is passed for, and the call passes the
/// binding, so the value lives as long as the borrow:
/// `let p = "abc".to_string(); let f = make(p, 1);`. One edit replaces the
/// text from the statement's start to the argument's end.
fn temporary_arg_hoist_fix(
    src: &str,
    typed: &crate::typechecker::TypeCheckResult,
    e: &crate::mir::BorrowError,
) -> Option<crate::typechecker::FixIt> {
    let at = offset_at(src, e.temporary?)?;
    arg_hoist(src, typed, at, false).map(|h| h.fix)
}

/// An argument bound by a `let` just before its statement, as
/// [`temporary_arg_hoist_fix`] and [`held_arg_copy_fix`] write it, with the
/// callee and the parameter the binding is named after.
struct ArgHoist {
    fix: crate::typechecker::FixIt,
    callee: String,
    param: String,
    param_ty: Option<String>,
    arg: String,
    name: String,
}

/// The argument starting at `at`, bound by a `let` named after the
/// parameter it is passed for (`.clone()`d when `copy`), and the call
/// passing the binding: one edit from the statement's start to the
/// argument's end.
fn arg_hoist(
    src: &str,
    typed: &crate::typechecker::TypeCheckResult,
    at: usize,
    copy: bool,
) -> Option<ArgHoist> {
    // The argument: the widest typed expression starting at the temporary
    // that ends at its `,` or `)`.
    let len = typed
        .expr_types
        .keys()
        .filter(|k| {
            k.0 == at
                && k.1 > 0
                && src
                    .get(at + k.1..)
                    .is_some_and(|r| r.trim_start().starts_with([',', ')']))
        })
        .map(|k| k.1)
        .max()?;
    let arg = src.get(at..at + len)?;
    // The call's `(`, and which argument this is.
    let bytes = src.as_bytes();
    let (mut depth, mut index, mut open) = (0i32, 0usize, None);
    for i in (0..at).rev() {
        match bytes[i] {
            b')' | b']' => depth += 1,
            b'(' | b'[' if depth > 0 => depth -= 1,
            b'(' => {
                open = Some(i);
                break;
            }
            b'[' | b'{' | b'}' | b';' | b'"' => return None,
            b',' if depth == 0 => index += 1,
            _ => {}
        }
    }
    let open = open?;
    // The callee's name, and the parameter it declares at that position
    // (a method's `self` is not one).
    let head = src[..open].trim_end();
    let name_start = head
        .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
        .map_or(0, |i| i + 1);
    let callee = &head[name_start..];
    if callee.is_empty() || callee.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let decl = regex::Regex::new(&format!(
        r"\bfn\s+{}\s*(?:\[[^\]]*\])?\s*\(",
        regex::escape(callee)
    ))
    .ok()?;
    let decls: Vec<_> = decl.find_iter(src).collect();
    let [d] = decls.as_slice() else {
        return None;
    };
    let params_end = d.end() + src[d.end()..].find(')')?;
    let (param, param_ty) = src[d.end()..params_end]
        .split(',')
        .filter_map(|p| {
            let mut parts = p.splitn(2, ':');
            Some((parts.next()?.trim(), parts.next().map(str::trim)))
        })
        .filter(|(p, _)| !p.is_empty() && !p.ends_with("self"))
        .nth(index)?;
    if !param.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    // The statement: from the last `;`, `{` or `}` before the call.
    let stmt = src[..at].rfind([';', '{', '}']).map_or(0, |i| i + 1);
    let stmt = stmt + (src[stmt..at].len() - src[stmt..at].trim_start().len());
    let prefix = &src[stmt..at];
    // A loop or branch header is evaluated more than once or not at all, and
    // a string literal's braces are no statement boundary.
    let first = prefix
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .next()?;
    if matches!(
        first,
        "while" | "for" | "if" | "match" | "loop" | "else" | "return"
    ) || !prefix.matches('"').count().is_multiple_of(2)
    {
        return None;
    }
    // The name must not be one the rest of the block already uses, which
    // the new binding would shadow.
    let mut depth = 0i32;
    let mut block_end = src.len();
    for (i, c) in src[stmt..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' if depth == 0 => {
                block_end = stmt + i;
                break;
            }
            '}' => depth -= 1,
            _ => {}
        }
    }
    let word = |n: &str| regex::Regex::new(&format!(r"\b{}\b", regex::escape(n))).ok();
    let rest = &src[stmt..block_end];
    let name = [param.to_string(), format!("{param}_arg")]
        .into_iter()
        .find(|n| word(n).is_some_and(|w| !w.is_match(rest)))?;
    // On its own line, the binding goes on a line of its own above.
    let line_start = src[..stmt].rfind('\n').map_or(0, |i| i + 1);
    let indent = &src[line_start..stmt];
    let sep = if indent.trim().is_empty() {
        format!("\n{indent}")
    } else {
        " ".to_string()
    };
    let before = &src[..stmt];
    let line = before.matches('\n').count() + 1;
    let column = stmt - line_start + 1;
    let copied = if copy {
        format!("{arg}.clone()")
    } else {
        arg.to_string()
    };
    Some(ArgHoist {
        fix: crate::typechecker::FixIt {
            span: crate::token::Span {
                offset: stmt,
                length: at + len - stmt,
                line,
                column,
            },
            replacement: format!("let {name} = {copied};{sep}{prefix}{name}"),
        },
        callee: callee.to_string(),
        param: param.to_string(),
        param_ty: param_ty.map(str::to_string),
        arg: arg.to_string(),
        name: name.clone(),
    })
}

/// B-2026-12-03-77: an E0516 whose borrow is a named argument the call's
/// result keeps (`let f = make(a);` with `make(n: N)` returning a closure
/// over `n`, then `a.next = None`): a copy bound first takes the borrow,
/// `let n = a.clone(); let f = make(n);`. Cloning in place, `make(a.clone())`,
/// only moves the borrow onto a temporary the statement drops.
fn held_arg_copy_fix(
    src: &str,
    typed: &crate::typechecker::TypeCheckResult,
    e: &crate::mir::BorrowError,
) -> Option<ArgHoist> {
    use crate::typechecker::types::Type;
    e.holder.as_ref()?;
    if e.temporary.is_some() {
        return None;
    }
    let at = offset_at(src, e.loan_at?)?;
    // A plain name, typed as a value with a `.clone()`.
    let (key, ty) = typed
        .expr_types
        .iter()
        .filter(|(k, _)| {
            k.0 == at
                && k.1 > 0
                && src
                    .get(at + k.1..)
                    .is_some_and(|r| r.trim_start().starts_with([',', ')']))
        })
        .max_by_key(|(k, _)| k.1)?;
    let arg = src.get(at..at + key.1)?;
    if !arg.chars().all(|c| c.is_alphanumeric() || c == '_')
        || matches!(ty, Type::Ref(_) | Type::MutRef(_))
        || !typed.clonable_expr_spans.contains(key)
    {
        return None;
    }
    // Only a call bound by `let <holder> = ...`: the holder is the result.
    let h = arg_hoist(src, typed, at, true)?;
    let stmt = &src[h.fix.span.offset..at];
    let holder = e.holder.as_deref()?;
    let bound = regex::Regex::new(&format!(r"^let\s+(mut\s+)?{}\b", regex::escape(holder))).ok()?;
    bound.is_match(stmt).then_some(h)
}

/// B-2026-11-15-40: the machine-applicable repair for an E0516 whose
/// access is a move into a call's argument while a borrow no fix can copy
/// is live (`println(f"{v} -> {total(v)}")`, where the f-string's `{v}`
/// borrows `v` for the whole `println`): the moved argument is cloned,
/// `total(v.clone())`, so the call takes a value of its own and the
/// borrow is left alone.
fn moved_arg_clone_fix(
    src: &str,
    typed: &crate::typechecker::TypeCheckResult,
    e: &crate::mir::BorrowError,
) -> Option<crate::typechecker::FixIt> {
    use crate::typechecker::types::Type;
    if e.access != "move" || e.temporary.is_some() {
        return None;
    }
    let place = e.place.as_deref()?;
    let (line, column) = e.at?;
    let line_start: usize = src
        .split_inclusive('\n')
        .take(line.checked_sub(1)?)
        .map(str::len)
        .sum();
    let offset = line_start + column.checked_sub(1)?;
    // The access is the call; the moved argument is the place itself,
    // spelled as written, the first one on the line after the call's start
    // that sits between its `(` or `,` and its `,` or `)`.
    let line_end = src[offset..].find('\n').map_or(src.len(), |n| offset + n);
    let (key, at) = typed
        .expr_types
        .iter()
        .filter(|(k, ty)| {
            k.0 >= offset
                && k.0 + k.1 <= line_end
                && k.1 == place.len()
                && src.get(k.0..k.0 + k.1) == Some(place)
                && !matches!(ty, Type::Ref(_) | Type::MutRef(_))
                && src[..k.0].trim_end().ends_with(['(', ','])
                && src[k.0 + k.1..].trim_start().starts_with([',', ')'])
        })
        .map(|(k, _)| (k, k.0))
        .min_by_key(|(_, at)| *at)?;
    if !typed.clonable_expr_spans.contains(key) {
        return None;
    }
    let column = column + (at - offset);
    let offset = at;
    Some(crate::typechecker::FixIt {
        span: crate::token::Span {
            offset: offset + place.len(),
            length: 0,
            line,
            column: column + place.len(),
        },
        replacement: ".clone()".to_string(),
    })
}

/// B-2026-11-16-182: the edits that turn a `par` block's statements into
/// its comma form; see `par_statement_fixes`.
fn par_comma_form(
    source: &str,
    block: &crate::token::Span,
    spans: &[(usize, crate::token::Span)],
    tail: Option<(crate::token::Span, bool)>,
) -> Option<Vec<crate::resolver::TextEdit>> {
    use crate::resolver::TextEdit;
    let mut edits = Vec::new();
    let mut patterns = Vec::new();
    for (start, s) in spans {
        if *start < s.offset {
            // `let <pattern> = <value>;`: the pattern goes to the tuple.
            let head = source.get(*start..s.offset)?;
            let pattern = head
                .trim()
                .strip_prefix("let")?
                .trim()
                .strip_suffix('=')?
                .trim();
            if pattern.is_empty() || pattern.contains('\n') {
                return None;
            }
            patterns.push(pattern.to_string());
            edits.push(TextEdit {
                offset: *start,
                length: s.offset - start,
                replacement: String::new(),
            });
        } else {
            patterns.push("_".to_string());
        }
        let end = s.offset + s.length;
        let rest = source.get(end..)?;
        let gap = rest.len() - rest.trim_start().len();
        if rest.trim_start().starts_with(';') {
            edits.push(TextEdit {
                offset: end + gap,
                length: 1,
                replacement: ",".to_string(),
            });
        } else {
            edits.push(TextEdit {
                offset: end,
                length: 0,
                replacement: ",".to_string(),
            });
        }
    }
    // Whether the `par` starts its statement: only indentation before it.
    // Its statement form was `()`, so there it ends with a `;` (a tail
    // `par` would otherwise give the enclosing block the branches' tuple).
    let par_at = source
        .get(..block.offset)?
        .trim_end()
        .strip_suffix("par")
        .map(str::len)?;
    let line_start = source[..par_at].rfind('\n').map_or(0, |i| i + 1);
    let starts_stmt = source[line_start..par_at].trim().is_empty();
    // A tail gathering the `let`s' values is the comma form's own value:
    // it goes, from the last branch's separator to its end, and the block
    // keeps the binding it had.
    if let Some((t, gathers)) = tail {
        let last = edits.last()?;
        let from = last.offset + last.length;
        edits.push(TextEdit {
            offset: from,
            length: (t.offset + t.length).checked_sub(from)?,
            replacement: String::new(),
        });
        if !gathers {
            // B-2026-11-16-252: any other tail is computed from the `let`s'
            // values once the branches join, so `let total = par { let a =
            // f(); let b = g(); a + b };` binds the branches' tuple to their
            // patterns and computes `total` in a statement after it: `let (a,
            // b) = par { f(), g() };` then `let total = a + b;`.
            let named = patterns.iter().filter(|p| *p != "_").count();
            if named == 0 || patterns.len() < 2 {
                return None;
            }
            let indent_len = source[line_start..]
                .find(|c: char| c != ' ' && c != '\t')
                .unwrap_or(0);
            let let_at = line_start + indent_len;
            let head = source.get(let_at..par_at)?.trim_end();
            if !head.starts_with("let ") || !head.ends_with('=') || head.contains('\n') {
                return None;
            }
            let block_end = block.offset + block.length;
            let rest = source.get(block_end..)?;
            let semi = block_end + (rest.len() - rest.trim_start().len());
            if source.as_bytes().get(semi) != Some(&b';') {
                return None;
            }
            let value = source.get(t.offset..t.offset + t.length)?;
            edits.push(TextEdit {
                offset: let_at,
                length: par_at - let_at,
                replacement: format!("let ({}) = ", patterns.join(", ")),
            });
            edits.push(TextEdit {
                offset: semi + 1,
                length: 0,
                replacement: format!("\n{}{head} {value};", &source[line_start..let_at]),
            });
        }
        edits.sort_by_key(|e| e.offset);
        return Some(edits);
    }
    let named = patterns.iter().any(|p| p != "_");
    if named && (patterns.len() < 2 || !starts_stmt) {
        return None;
    }
    if named {
        edits.push(TextEdit {
            offset: par_at,
            length: 0,
            replacement: format!("let ({}) = ", patterns.join(", ")),
        });
    }
    let block_end = block.offset + block.length;
    if starts_stmt && !source.get(block_end..)?.trim_start().starts_with(';') {
        edits.push(TextEdit {
            offset: block_end,
            length: 0,
            replacement: ";".to_string(),
        });
    }
    edits.sort_by_key(|e| e.offset);
    Some(edits)
}

fn mir_check_message(e: &crate::mir::BorrowError) -> String {
    let place = e.place.as_deref().map(|p| format!("`{p}`"));
    let at = |p: Option<(usize, usize)>| p.map(|(l, c)| format!(" at {l}:{c}")).unwrap_or_default();
    match (e.code, place) {
        // Lowering met a type the check poisoned without reporting why:
        // the check accepted the program, so the fault is karac's, and the
        // user is told so rather than shown the builder's own wording as
        // if it were a rule of the language (B-2026-11-26-77).
        ("", _)
            if e.text
                .contains("a type that failed to check is not lowered yet") =>
        {
            format!(
                "karac could not work out a type here and reported no reason: the check \
             accepted this program, so this is a gap in the compiler, not an error in \
             the program. Please report it with the program (internal: {})",
                mir_check_text(&e.text)
            )
        }
        ("E0516", Some(place)) => {
            let verb = match e.access {
                "write" => "write to",
                "mutable borrow" => "mutably borrow",
                "shared borrow" => "borrow",
                "end of storage" => "end",
                other => other,
            };
            let holder = match &e.holder {
                Some(h) => format!("`{h}` still holds a borrow of it, taken{}", at(e.loan_at)),
                None => format!(
                    "it is still borrowed (the borrow is taken{})",
                    at(e.loan_at)
                ),
            };
            format!(
                "cannot {verb} {place} while {holder} (core-semantics.md §5.6) [E0516]. \
                 Finish using the borrow first, or take a copy of the value (`.clone()`, \
                 `.cloned()`, `*r` for a `Copy` value) where it is borrowed"
            )
        }
        // A temporary has no name the program spells, so it is named by
        // where its expression is (B-2026-10-24-10).
        ("E0516", None) if e.temporary.is_some() => {
            let holder = match &e.holder {
                Some(h) => format!("`{h}` still borrows it"),
                None => "it is still borrowed".to_string(),
            };
            format!(
                "cannot {} the temporary value of the expression{} while {holder} (the borrow \
                 is taken{}; core-semantics.md §5.5) [E0516]. Bind the expression to a \
                 variable first, so the value lives as long as the borrow",
                match e.access {
                    "write" => "write to",
                    "mutable borrow" => "mutably borrow",
                    "shared borrow" => "borrow",
                    "end of storage" => "end",
                    other => other,
                },
                at(e.temporary),
                at(e.loan_at)
            )
        }
        ("E0517", Some(place)) => format!(
            "cannot {} {place}: it is reached through a shared `ref`, which is read-only \
             (core-semantics.md §5.9) [E0517]",
            match e.access {
                "write" => "write to",
                "mutable borrow" => "mutably borrow",
                other => other,
            }
        ),
        // A view stored where its borrow is not kept names what it views
        // (`t`, `t.s`), which the MIR text has only as a local's number
        // (B-2026-11-13-77).
        ("E0509", Some(place)) if e.text.contains("where its borrow is not kept") => {
            mir_check_text(&e.text).replacen(
                "a view of a temporary value",
                &format!("a view of {place}"),
                1,
            )
        }
        ("E0509", Some(place)) if e.text.contains("which this function owns") => format!(
            "the result borrows {place}, which this function owns, so it would outlive \
             it (core-semantics.md §5.4) [E0509]"
        ),
        // A view parameter's own field, named as the program writes it
        // (B-2026-11-13-79).
        ("E0509", Some(place)) if e.text.contains("which the parameter owns") => format!(
            "the result borrows {place}, which the parameter owns; a view result may borrow \
             only what its `ref`, `Str` or `Slice` fields view (core-semantics.md §5.4) [E0509]"
        ),
        _ => mir_check_text(&e.text),
    }
}

/// `text` without its leading `line:column:` (with the function name a
/// builder error gives after it) and the MIR block positions
/// (`bb4[3]: `, and ` (borrow at bb0[1] at 16:21)` becomes ` (borrow at 16:21)`),
/// and with a MIR temporary's place (`_2`, `(*_2).1`), which the program has
/// no name for, read as "a temporary value" (B-2026-10-24-10).
fn mir_check_text(text: &str) -> String {
    let lead = regex::Regex::new(r"^\d+:\d+( in `[^`]*`)?: (bb\d+\[(\d+|term)\]: )?").unwrap();
    let block = regex::Regex::new(r"bb\d+\[(\d+|term)\]( at)? ?").unwrap();
    // An index is a temporary too: `a[_8]` reads `a[..]`, and a temporary
    // indexed (`_7[_8]`) is one temporary value, not two (B-2026-11-01-38).
    let index = regex::Regex::new(r"\[_\d+\]").unwrap();
    let temp = regex::Regex::new(r"\(\*_\d+\)(\.\d+|\[\.\.\])*|\b_\d+(\.\d+|\[\.\.\])*").unwrap();
    let t = lead.replace(text, "");
    let t = block
        .replace_all(&t, "")
        .replace("(borrow at )", "")
        .replace("  ", " ");
    let t = index.replace_all(&t, "[..]");
    temp.replace_all(&t, "a temporary value").into_owned()
}

/// `shown` with each type [`Pipeline::strict_core`] renamed apart named as
/// the program wrote it, word by word (`Fiel_` back to `Field`): what an
/// editor shows of a type (B-2026-11-20-58).
pub(crate) fn unrename(renames: &[(String, String)], shown: String) -> String {
    if renames.is_empty() {
        return shown;
    }
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(shown.len());
    let mut rest = shown.as_str();
    while let Some(start) = rest.find(ident) {
        out.push_str(&rest[..start]);
        let word_len = rest[start..]
            .find(|c: char| !ident(c))
            .unwrap_or(rest.len() - start);
        let word = &rest[start..start + word_len];
        match renames.iter().find(|(new, _)| new == word) {
            Some((_, old)) => out.push_str(old),
            None => out.push_str(word),
        }
        rest = &rest[start + word_len..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod mir_message_tests {
    use super::{mir_check_message, mir_check_text};

    /// B-2026-10-24-10: no MIR temporary's name reaches `karac check`.
    #[test]
    fn mir_check_text_reads_a_temporary_as_one() {
        assert_eq!(
            mir_check_text("3:5: bb2[term]: drop of _2 while it is borrowed (borrow at bb1[0] at 3:13) [E0516]"),
            "drop of a temporary value while it is borrowed (borrow at 3:13) [E0516]"
        );
        assert_eq!(
            mir_check_text("7:9: a view of (*_12).1 is stored in an escaping closure"),
            "a view of a temporary value is stored in an escaping closure"
        );
        assert_eq!(
            mir_check_text("move of x_2 out of v"),
            "move of x_2 out of v"
        );
        assert_eq!(
            mir_check_text("3:9: bb1[2]: write of _7[_8] while it is borrowed [E0516]"),
            "write of a temporary value while it is borrowed [E0516]"
        );
        assert_eq!(
            mir_check_text("write of a[_8] while it is borrowed"),
            "write of a[..] while it is borrowed"
        );
    }

    #[test]
    fn mir_check_message_owns_a_silent_check_failure_as_the_compilers() {
        let e = crate::mir::BorrowError {
            text: "4:9 in `main`: a type that failed to check is not lowered yet".to_string(),
            code: "",
            at: Some((4, 9)),
            access: "move",
            place: None,
            loan_at: None,
            holder: None,
            holder_read_only: None,
            temporary: None,
            view_field: None,
        };
        let m = mir_check_message(&e);
        assert!(
            m.starts_with("karac could not work out a type here and reported no reason"),
            "{m}"
        );
        assert!(
            m.ends_with("(internal: a type that failed to check is not lowered yet)"),
            "{m}"
        );
    }

    #[test]
    fn mir_check_message_names_a_temporary_by_its_expression() {
        let e = crate::mir::BorrowError {
            text:
                "3:5: bb2[term]: drop of _2 while it is borrowed (borrow at bb1[0] at 3:13) [E0516]"
                    .to_string(),
            code: "E0516",
            at: Some((3, 5)),
            access: "drop",
            place: None,
            loan_at: Some((3, 13)),
            holder: Some("f".to_string()),
            holder_read_only: None,
            temporary: Some((3, 18)),
            view_field: None,
        };
        assert_eq!(
            mir_check_message(&e),
            "cannot drop the temporary value of the expression at 3:18 while `f` still borrows \
             it (the borrow is taken at 3:13; core-semantics.md §5.5) [E0516]. Bind the \
             expression to a variable first, so the value lives as long as the borrow"
        );
    }
}
