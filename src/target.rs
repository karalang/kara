//! `#[target(...)]` gating — phase-10, `syntax.md § 8` / `design.md §
//! Cross-target Compilation`.
//!
//! The attribute's argument grammar is a comma-separated list of bare
//! target names, each optionally wrapped in `not(...)` — no general
//! boolean logic, and mixing positive and negative names in one
//! attribute is rejected at parse (the combination has no defined
//! semantics in the v1 spec). Names come from the CLOSED v1 set
//! [`V1_TARGETS`]; unknown names are parse-level diagnostics (see
//! `parser/attributes.rs`).
//!
//! Semantics: an item whose `#[target(...)]` does not match the current
//! compilation target is **treated as absent at resolution time** — the
//! item (body included — it may reference target-specific names) never
//! reaches the resolver, typechecker, effect checker, interpreter, or
//! codegen. [`filter_inactive_items`] performs that removal and returns
//! tombstones (name → rendered spec) so the resolver can answer
//! references from active code with "not available on target X" instead
//! of a bare undefined-name error.
//!
//! The current target defaults to [`CURRENT_TARGET`] (`"native"`); the
//! `--target` flag (phase-10 WASM build path) swaps it process-wide via
//! [`set_active_target`] before any pass runs. All consumers — both
//! filter call sites (`cli::Pipeline::resolve` for single-file,
//! `module::build_program_tree` for project mode), the resolver's
//! tombstone diagnostics, and the effect checker's target gate — read
//! [`active_target`], so this stays the single source of truth.

use crate::ast::{Attribute, Expr, ExprKind, ImplItem, Item, Program};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The closed v1 target-name set. Order is the canonical listing used in
/// diagnostics.
pub const V1_TARGETS: &[&str] = &["native", "wasm_browser", "wasm_wasi", "gpu"];

/// The targets `--targets=all` checks: design.md § The v1 target set,
/// closed at `native` and `wasm_wasi`. `wasm_browser` and `gpu` belong to
/// later tracks: `--targets`, `--target` and `[build].targets` refuse them
/// by name (B-2026-11-15-54), and a check sweeps one only when the
/// program gates an item on it (B-2026-11-05-12).
pub const ALL_CHECK_TARGETS: &[&str] = &["native", "wasm_wasi"];

/// The `--targets` value standing for `all` until the check knows the
/// program, which adds the targets its `#[target(...)]` items name.
pub const ALL_TARGETS_SENTINEL: &str = "all";

/// The compilation target every karac build produces by default.
pub const CURRENT_TARGET: &str = "native";

/// Index into [`V1_TARGETS`] of the active compilation target. Index 0
/// is `"native"` — the default when `--target` is absent. Stored as an
/// index (not a string) so the getter can hand out `&'static str`
/// without leaks or locks.
static ACTIVE_TARGET_IDX: AtomicUsize = AtomicUsize::new(0);

/// The compilation target for this process. Defaults to
/// [`CURRENT_TARGET`]; `--target=<name>` swaps it once at CLI startup
/// (before any pipeline pass runs).
pub fn active_target() -> &'static str {
    V1_TARGETS[ACTIVE_TARGET_IDX.load(Ordering::Relaxed)]
}

/// Select the active compilation target by v1 name. Returns `Err` with
/// the closed-set listing for an unknown name — the CLI surfaces that
/// verbatim. One target per process: the compiler builds one artifact
/// per invocation (design.md § Cross-target Compilation — build-matrix
/// orchestration is a CI concern, not a compiler concern).
pub fn set_active_target(name: &str) -> Result<(), String> {
    match V1_TARGETS.iter().position(|t| *t == name) {
        Some(idx) => {
            ACTIVE_TARGET_IDX.store(idx, Ordering::Relaxed);
            Ok(())
        }
        None => Err(format!(
            "unknown target '{}'. Valid targets: {}",
            name,
            V1_TARGETS.join(", ")
        )),
    }
}

/// Is the active target one of the two WASM module targets? Both
/// produce wasm32-wasip1 modules in v1 (`wasm_browser` is a wasip1
/// module whose WASI surface is polyfilled by the generated JS glue —
/// design.md § Host Functions), so the codegen driver's wasm decisions
/// (target machine, link path, allocator symbol, entry shim) key on
/// this predicate rather than on either name.
/// CPUs measured to execute scalar `f16` arithmetic in HARDWARE.
///
/// `bf16` IS NOT ON THIS AXIS and never consults these lists
/// (B-2026-08-22-30). karac widens bf16 arithmetic to `f32` and rounds back
/// unconditionally, on every backend, because LLVM 18's AArch64 ISel cannot
/// select scalar `bfloat` arithmetic (B-2026-07-22-1) — measured directly:
/// `llc -mtriple=arm64-apple-macosx -mcpu=apple-m1` on a bare `fadd bfloat`
/// dies with "Cannot select". So no CPU makes bf16 native, and treating the
/// two widths as one capability silently dropped the lint for bf16 on every
/// CPU listed here.
///
/// MEASURED, not inferred, with `llc -mcpu=<cpu>` on `fadd half` (LLVM 18):
/// a native CPU emits a half-width add (`fadd h0, h0, h1` on AArch64,
/// `vaddsh` on x86), an emulated one emits `fcvt`-to-`f32` promotion —
/// or, on wasm, `__extendhfsf2` / `__truncsfhf2` libcalls, which is
/// costlier still.
///
/// WHY AN EXPLICIT LIST rather than asking LLVM. There is no LLVM-C or
/// inkwell entry point that expands a CPU name to its resolved subtarget
/// features: `TargetMachine::get_feature_string` echoes back the string the
/// machine was CONSTRUCTED with, and `get_host_cpu_features` describes the
/// HOST, which is wrong under cross-compilation. Reading the feature string
/// alone is not a substitute — it is exactly the trap B-2026-08-22-7 was
/// filed on, because the aarch64 macOS baseline is `("apple-m1", "")`: an
/// EMPTY feature string with the whole capability carried by the CPU name.
const CPUS_WITH_NATIVE_F16: &[&str] = &["apple-m1", "sapphirerapids"];

/// CPUs measured to PROMOTE `f16` arithmetic to `f32`. Same `llc` method as
/// the list above, and the same `bf16` carve-out.
///
/// This list exists so the DEFAULT build path is decided by measurement
/// rather than by the fail-open fallback. A `cpu-baseline` level in the
/// manifest installs a CPU override without any `--target-cpu`, so "no
/// explicit `--target-cpu`" is not the same as "no CPU override set", and
/// treating an unlisted CPU as native would silence the lint on those
/// builds. Measured:
/// x86-64, -v2, -v3 and -v4 all promote (no `avx512fp16` at any level), as
/// does aarch64 `generic` at `+v8.2a` / `+v8.4a` / `+v8.6a` — an arch
/// version does not imply the OPTIONAL `FEAT_FP16`.
const CPUS_WITHOUT_NATIVE_F16: &[&str] = &[
    "x86-64",
    "x86-64-v2",
    "x86-64-v3",
    "x86-64-v4",
    "core2",
    "generic",
];

/// Feature flags that turn on hardware half-precision when named
/// explicitly via `--target-features`. Measured the same way: `+fullfp16`
/// on an AArch64 baseline flips `fadd s` to `fadd h`, and `+avx512fp16`
/// does the same on x86 **once its prerequisites are present** (alone it
/// stays emulated; with `+avx512f,+avx512vl` it emits `vaddsh`). Naming a
/// prerequisite-less `+avx512fp16` therefore under-reports rather than
/// over-reports, which is the safe direction.
const F16_FEATURE_FLAGS: &[&str] = &["+fullfp16", "+avx512fp16"];

/// The `(cpu, features)` baseline the active target compiles against.
///
/// Deliberately derived from `std::env::consts` for `native` rather than
/// from a triple: the triple is only resolved inside the LLVM driver, and
/// this has to be answerable from the TYPECHECKER, which is upstream of the
/// backend and where `#[allow(...)]` cascades already work. Kept in sync
/// with `codegen::driver::default_cpu_and_features` by
/// `native_baseline_matches_the_codegen_table`.
pub fn baseline_cpu_and_features() -> (&'static str, &'static str) {
    if active_target_is_wasm() {
        // No wasm proposal gives scalar half-precision arithmetic; LLVM
        // lowers it to `__extendhfsf2`/`__truncsfhf2` libcalls even with
        // `+simd128`.
        return ("generic", "+simd128");
    }
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("aarch64", "macos") => ("apple-m1", ""),
        ("aarch64", _) => ("generic", "+v8a,+outline-atomics"),
        ("x86_64", _) => ("x86-64-v2", ""),
        _ => ("generic", ""),
    }
}

/// The CPU this build is actually judged against: the `--target-cpu` override
/// where the user set one, otherwise the per-target baseline.
///
/// Exists so a capability DECISION and the diagnostic that REPORTS it cannot
/// name different CPUs. They did (B-2026-08-22-30): `target_has_native_f16`
/// resolved the override while the `f16_software_emulated` message read
/// `baseline_cpu_and_features()` directly, so `KARAC_TARGET_CPU=generic` on an
/// Apple box correctly fired the lint and then blamed `apple-m1` — a CPU it had
/// not judged, and one whose real answer is the opposite. That is precisely
/// what `the_f16_lint_names_the_cpu_it_judged` was written to prevent, so the
/// two callers now read the same function.
pub fn resolved_cpu() -> &'static str {
    let (default_cpu, _) = baseline_cpu_and_features();
    target_cpu_override().unwrap_or(default_cpu)
}

/// Does the active target execute scalar `f16` arithmetic in hardware?
///
/// `false` means LLVM will promote every such operation to `f32` (or call
/// out to a libcall on wasm), which is what the `f16_software_emulated`
/// lint reports for `f16` — design.md:2347.
///
/// NOT a `bf16` predicate: that width is emulated on every target regardless
/// of the answer here, so the lint's bf16 arm does not call this
/// (B-2026-08-22-30). See [`CPUS_WITH_NATIVE_F16`].
///
/// UNKNOWN `--target-cpu` VALUES ANSWER `true` (i.e. do not lint). A user
/// naming a CPU this list has never measured is an expert action, and a
/// false "your f16 is emulated" on hardware that runs it natively is a
/// worse failure than a missing perf note: it sends someone rewriting code
/// that was already fast. Every CPU the default build path can install is
/// in one of the two measured lists, so fail-open is reached only when a
/// user names a CPU by hand that neither list has been measured against.
pub fn target_has_native_f16() -> bool {
    let cpu = resolved_cpu();
    let (_, default_features) = baseline_cpu_and_features();

    let mut features = String::from(default_features);
    if let Some(user) = target_features_override() {
        if !features.is_empty() {
            features.push(',');
        }
        features.push_str(user);
    }
    if F16_FEATURE_FLAGS.iter().any(|f| features.contains(f)) {
        return true;
    }
    if CPUS_WITH_NATIVE_F16.contains(&cpu) {
        return true;
    }
    if CPUS_WITHOUT_NATIVE_F16.contains(&cpu) {
        return false;
    }
    // An unmeasured CPU: fail open (see the doc comment above).
    true
}

pub fn active_target_is_wasm() -> bool {
    matches!(active_target(), "wasm_wasi" | "wasm_browser")
}

/// Whether this build has `--features wasm-threads` enabled. Unlike the
/// target name, the threads opt-in is a build *flag*, not a `V1_TARGETS`
/// entry — but checker-phase passes (the host-async target gate in
/// `effectchecker::target_gate`) need to know it to decide whether a
/// host-async producer (`std.web.time.after`) can be honored: on a
/// sequential wasm build it cannot (a single thread cannot both block in
/// `recv` and run the host event loop), so it is a hard error. Set once at
/// CLI startup alongside [`set_active_target`], before any pipeline pass.
static WASM_THREADS_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Record whether `--features wasm-threads` is active for this build.
pub fn set_wasm_threads(enabled: bool) {
    WASM_THREADS_ENABLED.store(enabled, Ordering::Relaxed);
}

/// True when the active build is `wasm_browser --features wasm-threads`
/// (the only configuration with a worker pool that can run a blocking
/// `recv` off the main thread). See [`set_wasm_threads`].
pub fn wasm_threads_enabled() -> bool {
    WASM_THREADS_ENABLED.load(Ordering::Relaxed)
}

/// Whether the active wasm build marshals rich entry-point exports
/// (phase-10 "WASM entry-point discovery"): true for `--bindings browser`
/// and `--bindings component` (both want idiomatic typed exports — the
/// browser glue / the component canonical ABI), false for `--bindings
/// none` (raw core exports, the user owns the ABI) and non-wasm builds.
/// When true, `codegen::cabi` emits canonical-ABI export trampolines;
/// `wasm_component_host_package().is_some()` additionally distinguishes
/// the component (kebab-named, WIT) path from the browser (Kāra-named,
/// JS-glue) path. Set at CLI startup alongside [`set_active_target`].
static WASM_EXPORT_MARSHALLING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Record whether the active build marshals rich exports (browser /
/// component bindings). See [`wasm_export_marshalling`].
pub fn set_wasm_export_marshalling(enabled: bool) {
    WASM_EXPORT_MARSHALLING.store(enabled, Ordering::Relaxed);
}

/// See [`set_wasm_export_marshalling`].
pub fn wasm_export_marshalling() -> bool {
    WASM_EXPORT_MARSHALLING.load(Ordering::Relaxed)
}

/// Is `name` one of the closed v1 target names? The `--target` flag's
/// value space is shared with rustc-style triples (manifest
/// `[target.<triple>.*]` overlay selection); this predicate is how the
/// CLI tells the two apart.
/// The deferred track a recognized name belongs to, for a name outside the
/// v1 set that design.md § 16 closes at `native` and `wasm_wasi`.
pub fn later_track(name: &str) -> Option<&'static str> {
    match name {
        "wasm_browser" => Some("the web track"),
        "gpu" => Some("the GPU track"),
        _ => None,
    }
}

pub fn is_v1_target_name(name: &str) -> bool {
    V1_TARGETS.contains(&name)
}

/// The target NAME a `--target` value stands for: `wasm32-wasip1`, the
/// triple `wasm_wasi` builds, is that name, so the build takes the wasm
/// runtime archive and link (B-2026-11-16-313); any other value is itself.
pub fn target_name_of(value: &str) -> &str {
    match value {
        "wasm32-wasip1" => "wasm_wasi",
        other => other,
    }
}

/// A cross build's target triple: `--target=<triple>` (or `[build].target`)
/// naming a triple other than the host's. The native code generator emits
/// for it and the link takes that triple's runtime archive and linker
/// (`backend/driver.rs`). `None`, the default, builds for the host. Plain
/// data, so the CLI sets it with or without the llvm feature; first set
/// wins, as for [`set_target_cpu_override`].
static CROSS_TRIPLE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Install the cross build's target triple.
pub fn set_cross_triple(triple: &str) {
    let _ = CROSS_TRIPLE.set(triple.to_string());
}

/// The cross build's target triple, if this process builds for one.
pub fn cross_triple() -> Option<&'static str> {
    CROSS_TRIPLE.get().map(|s| s.as_str())
}

/// User-selected CPU baseline override (phase-10 `--target-cpu`;
/// design.md § CPU Baseline Targeting). `None` (the default) keeps the
/// per-target-triple table in `backend/driver.rs::default_cpu_and_features`.
/// Set once at CLI startup by `cmd_build` / `cmd_build_project` after
/// resolving the precedence chain `--target-cpu` flag > `KARAC_TARGET_CPU`
/// env > `[profile.release] target-cpu` in `kara.toml` — the codegen driver's
/// target-machine constructors are the only readers. Lives here (plain
/// string, no LLVM types) so the setter is reachable from non-llvm cfg
/// and the codegen-containment invariant holds.
static TARGET_CPU_OVERRIDE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Install the resolved `--target-cpu` override. One artifact per
/// invocation (the `set_active_target` posture), so first-set wins and
/// a second call is a no-op rather than an error.
pub fn set_target_cpu_override(cpu: &str) {
    let _ = TARGET_CPU_OVERRIDE.set(cpu.to_string());
}

/// The CPU baseline override for this process, if any.
pub fn target_cpu_override() -> Option<&'static str> {
    TARGET_CPU_OVERRIDE.get().map(|s| s.as_str())
}

/// User-selected feature-string override (phase-10 `--target-features`;
/// design.md § CPU Baseline Targeting > Feature-string override). The
/// sibling of [`TARGET_CPU_OVERRIDE`] with its own precedence chain
/// (`--target-features` flag > `KARAC_TARGET_FEATURES` env > `[profile.release]
/// target-features`), resolved independently of the CPU chain. The
/// codegen driver *appends* this after the per-target default features —
/// LLVM resolves duplicate entries last-wins, so a user `-feat` can
/// disable a table default and the default can't silently re-override.
static TARGET_FEATURES_OVERRIDE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Install the resolved `--target-features` override. First-set wins,
/// same as [`set_target_cpu_override`].
pub fn set_target_features_override(features: &str) {
    let _ = TARGET_FEATURES_OVERRIDE.set(features.to_string());
}

/// The feature-string override for this process, if any.
pub fn target_features_override() -> Option<&'static str> {
    TARGET_FEATURES_OVERRIDE.get().map(|s| s.as_str())
}

/// External native-library link directive resolved from `kara.toml`'s
/// `[link]` table (`docs/spikes/self-hosting-llvm-c-ffi.md` § Linking).
/// `search_paths` become `-L<path>` and `libs` become `-l<name>` on the
/// `cc` line in [`crate::codegen::driver::link_executable_impl`]. Lives here
/// — plain strings, no LLVM types — alongside the other build-wide codegen
/// knobs set once at CLI startup, so it is reachable from non-llvm cfg and
/// the codegen-containment invariant holds. The native link is the only
/// reader; wasm builds (wasm-ld) ignore it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeLinkConfig {
    pub libs: Vec<String>,
    pub search_paths: Vec<String>,
    /// `(lib, package)` for each library a dependency's manifest names, so
    /// a library that cannot be found is reported with the package that
    /// asked for it. The root package's are not listed.
    pub origins: Vec<(String, String)>,
}

impl NativeLinkConfig {
    /// The dependency whose `[link]` table names `lib`, if one does.
    pub fn origin_of(&self, lib: &str) -> Option<&str> {
        self.origins
            .iter()
            .find(|(l, _)| l == lib)
            .map(|(_, p)| p.as_str())
    }
}

/// Build-wide native-library link directive for this process. The root
/// manifest's table is set first (first set wins, the
/// `set_target_cpu_override` posture), and each dependency's joins it when
/// the program's packages are loaded. Unset (the common case) leaves the
/// link line untouched.
static NATIVE_LINK_CONFIG: std::sync::Mutex<Option<NativeLinkConfig>> = std::sync::Mutex::new(None);

/// Install the resolved `[link]` directive. First-set wins; a no-op second
/// call mirrors [`set_target_cpu_override`]. Setting an all-empty config is
/// harmless — the link line then gains no flags.
pub fn set_native_link_config(libs: Vec<String>, search_paths: Vec<String>) {
    let mut held = NATIVE_LINK_CONFIG.lock().unwrap_or_else(|p| p.into_inner());
    if held.is_none() {
        *held = Some(NativeLinkConfig {
            libs,
            search_paths,
            origins: Vec::new(),
        });
    }
}

/// A dependency's `[link]` table, after what is installed: its libraries
/// after those of the packages that depend on it, which a static link needs,
/// a duplicate keeping its first place, and its search paths already
/// resolved against its own root (design.md § Linking foreign libraries,
/// review-thread ruling 2026-12-02).
pub fn extend_native_link_config(package: &str, libs: &[String], search_paths: &[String]) {
    if libs.is_empty() && search_paths.is_empty() {
        return;
    }
    let mut held = NATIVE_LINK_CONFIG.lock().unwrap_or_else(|p| p.into_inner());
    let link = held.get_or_insert_with(NativeLinkConfig::default);
    for lib in libs {
        if !link.libs.contains(lib) {
            link.libs.push(lib.clone());
            link.origins.push((lib.clone(), package.to_string()));
        }
    }
    for path in search_paths {
        if !link.search_paths.contains(path) {
            link.search_paths.push(path.clone());
        }
    }
}

/// The native-library link directive for this process, if any was set.
pub fn native_link_config() -> Option<NativeLinkConfig> {
    NATIVE_LINK_CONFIG
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// Is WASM SIMD-128 effectively enabled for the active wasm target?
/// `+simd128` is the wasm default feature (design.md § Portable SIMD —
/// "WebAssembly SIMD-128 is a first-class lowering target"; phase-10
/// WASM SIMD-128 entry), so this is `true` unless the
/// `--target-features` chain disables it with `-simd128`. The scan is
/// last-wins over the user list, mirroring how LLVM resolves the
/// combined feature string the codegen driver builds (per-target
/// default first, user override appended — see `combined_features` in
/// `codegen/driver.rs`). Only meaningful when [`active_target_is_wasm`];
/// native SIMD enablement is the driver's per-triple table. Read by
/// `simd_report::native_vector_bits` (the `#[require_simd]` /
/// `--simd-report` target model) — lives here, as plain data, so that
/// model needs no LLVM types (CLAUDE.md § Codegen containment).
pub fn wasm_simd128_enabled() -> bool {
    match target_features_override() {
        None => true,
        Some(features) => simd128_after_features(features),
    }
}

/// `+simd128`-enabled state after applying a user feature list on top of
/// the wasm default (`+simd128`), last-wins. Split from
/// [`wasm_simd128_enabled`] so the resolution is testable without the
/// process-global override.
fn simd128_after_features(features: &str) -> bool {
    let mut enabled = true;
    for feat in features.split(',') {
        match feat.trim() {
            "+simd128" => enabled = true,
            "-simd128" => enabled = false,
            _ => {}
        }
    }
    enabled
}

#[cfg(test)]
mod simd128_feature_tests {
    use super::simd128_after_features;

    #[test]
    fn default_on_and_last_wins() {
        // No mention of simd128 → the wasm default (+simd128) stands.
        assert!(simd128_after_features(""));
        assert!(simd128_after_features("+bulk-memory,+sign-ext"));
        // A user `-simd128` disables it…
        assert!(!simd128_after_features("-simd128"));
        assert!(!simd128_after_features("+bulk-memory,-simd128"));
        // …and resolution over the user list is last-wins, mirroring
        // LLVM's handling of the combined string.
        assert!(simd128_after_features("-simd128,+simd128"));
        assert!(!simd128_after_features("+simd128,-simd128"));
        // Whitespace around entries is tolerated.
        assert!(!simd128_after_features(" -simd128 "));
    }
}

/// Package name under embedded-WIT component bindings (phase-10
/// "embedded-WIT migration"). Set by the CLI before codegen when the
/// effective `--bindings` mode is `component` on a wasm target; its
/// presence is what flips codegen's `host fn` import attachment from
/// the C-ABI `kara_host`/snake_case shape (browser glue, wasi
/// embedders, the deprecated paired form) to the canonical-ABI
/// `kara:<pkg>/host`/kebab-case shape `wasm-tools component embed`
/// resolves against (`wit::host_import_module` / `host_import_name` —
/// the single source of those strings). Lives here (plain string, no
/// LLVM types) for the same codegen-containment reason as the CPU
/// override above.
static WASM_COMPONENT_HOST_PACKAGE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Install the component-bindings package name. First-set wins, same
/// as [`set_target_cpu_override`].
pub fn set_wasm_component_host_package(pkg: &str) {
    let _ = WASM_COMPONENT_HOST_PACKAGE.set(pkg.to_string());
}

/// The component-bindings package name for this process, if embedded
/// component bindings are active.
pub fn wasm_component_host_package() -> Option<&'static str> {
    WASM_COMPONENT_HOST_PACKAGE.get().map(|s| s.as_str())
}

/// Parsed form of one `#[target(...)]` attribute. Per the no-boolean-
/// logic rule the list is either all positive or all negative — the
/// parser rejects mixed lists, so `negated` applies to the whole set.
#[derive(Debug, Clone)]
pub struct TargetSpec {
    pub names: Vec<String>,
    pub negated: bool,
}

impl TargetSpec {
    /// Does this spec admit `target`? Positive list: membership.
    /// Negative list: non-membership.
    pub fn is_active_on(&self, target: &str) -> bool {
        let listed = self.names.iter().any(|n| n == target);
        if self.negated {
            !listed
        } else {
            listed
        }
    }

    /// Canonical rendering for diagnostics — `wasm_browser, wasm_wasi`
    /// or `not(gpu)`.
    pub fn render(&self) -> String {
        if self.negated {
            self.names
                .iter()
                .map(|n| format!("not({n})"))
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            self.names.join(", ")
        }
    }
}

/// Extract the `TargetSpec` from an item's attribute list. Assumes the
/// parser already validated the shape (closed set, no mixed lists, at
/// most one `#[target]` per item) — unparseable args are skipped here
/// rather than re-diagnosed, so error recovery doesn't double-report.
pub fn target_spec_of(attrs: &[Attribute]) -> Option<TargetSpec> {
    let attr = attrs.iter().find(|a| a.is_bare("target"))?;
    let mut names = Vec::new();
    let mut negated = false;
    for arg in &attr.args {
        match arg.value.as_ref().map(|v| &v.kind) {
            Some(ExprKind::Identifier(n)) => names.push(n.clone()),
            Some(ExprKind::Unary {
                op: crate::ast::UnaryOp::Not,
                operand,
            }) => {
                if let ExprKind::Identifier(n) = &operand.kind {
                    names.push(n.clone());
                    negated = true;
                }
            }
            _ => {}
        }
    }
    if names.is_empty() {
        return None;
    }
    Some(TargetSpec { names, negated })
}

/// The target a `#[cfg(target: "<name>")]` names, when that is its whole
/// argument and the name is in the closed set: the spelling design.md § 4
/// describes and the compiler does not implement yet.
pub fn cfg_target_name(attr: &Attribute) -> Option<String> {
    if !attr.is_bare("cfg") || attr.args.len() != 1 {
        return None;
    }
    let arg = &attr.args[0];
    match (arg.name.as_deref(), arg.value.as_ref().map(|v| &v.kind)) {
        (Some("target"), Some(ExprKind::StringLit(n))) if V1_TARGETS.contains(&n.as_str()) => {
            Some(n.clone())
        }
        _ => None,
    }
}

/// Validation used by the parser: is `expr` a bare target name or a
/// `not(<target>)` wrap? Returns `(name, negated)` on shape match —
/// name-set membership is the caller's check so it can render the
/// closed-set diagnostic with the offending name.
pub fn classify_target_arg(expr: &Expr) -> Option<(String, bool)> {
    match &expr.kind {
        ExprKind::Identifier(n) => Some((n.clone(), false)),
        // `not` is the logical-not KEYWORD, so the surface form
        // `not(gpu)` parses as a unary expression over a (possibly
        // parenthesized) identifier — not as a call named "not".
        ExprKind::Unary {
            op: crate::ast::UnaryOp::Not,
            operand,
        } => match &operand.kind {
            ExprKind::Identifier(n) => Some((n.clone(), true)),
            _ => None,
        },
        _ => None,
    }
}

/// The name a tombstone is filed under for a top-level item, alongside
/// the item's attribute list. Items that carry no attributes (imports,
/// use/alias decls, test cases, …) cannot be target-gated and return
/// `None`.
fn item_attrs_and_name(item: &Item) -> Option<(&[Attribute], Option<&str>)> {
    match item {
        Item::Function(f) => Some((&f.attributes, Some(&f.name))),
        Item::StructDef(s) => Some((&s.attributes, Some(&s.name))),
        Item::EnumDef(e) => Some((&e.attributes, Some(&e.name))),
        Item::TraitDef(t) => Some((&t.attributes, Some(&t.name))),
        Item::ConstDecl(c) => Some((&c.attributes, Some(&c.name))),
        Item::TypeAlias(t) => Some((&t.attributes, Some(&t.name))),
        Item::DistinctType(d) => Some((&d.attributes, Some(&d.name))),
        Item::ExternFunction(e) => Some((&e.attributes, Some(&e.name))),
        Item::ModuleBinding(b) => Some((&b.attributes, Some(&b.name))),
        // Impl blocks are target-gatable but nameless — dropping one
        // makes its methods absent, which surfaces through method
        // resolution rather than a named tombstone.
        Item::ImplBlock(i) => Some((&i.attributes, None)),
        _ => None,
    }
}

/// Remove every top-level item whose `#[target(...)]` does not admit
/// `current_target`. Returns tombstones: item name → rendered spec, for
/// resolver diagnostics at reference sites.
pub fn filter_inactive_items(
    program: &mut Program,
    current_target: &str,
) -> HashMap<String, String> {
    filter_inactive_items_in(&mut program.items, current_target)
}

/// Item-vec form of [`filter_inactive_items`] — used by
/// `module::build_program_tree`, which holds per-module item vecs
/// rather than a `Program`.
pub fn filter_inactive_items_in(
    items: &mut Vec<Item>,
    current_target: &str,
) -> HashMap<String, String> {
    let mut tombstones = HashMap::new();
    items.retain(|item| {
        let Some((attrs, name)) = item_attrs_and_name(item) else {
            return true;
        };
        let Some(spec) = target_spec_of(attrs) else {
            return true;
        };
        if spec.is_active_on(current_target) {
            return true;
        }
        if let Some(name) = name {
            tombstones.insert(name.to_string(), spec.render());
        }
        false
    });
    for item in items.iter_mut() {
        filter_inactive_members(item, current_target);
    }
    tombstones
}

/// Whether a member's own `#[target(...)]` admits `target` (an ungated
/// member always does).
fn member_active(attrs: &[Attribute], target: &str) -> bool {
    target_spec_of(attrs).is_none_or(|spec| spec.is_active_on(target))
}

/// The `#[target(...)]` specs on an item's members: an impl's methods, a
/// struct's fields, an enum's variants.
fn member_specs(item: &Item) -> Vec<TargetSpec> {
    let attrs: Vec<&[Attribute]> = match item {
        Item::ImplBlock(i) => i
            .items
            .iter()
            .filter_map(|m| match m {
                ImplItem::Method(f) => Some(f.attributes.as_slice()),
                ImplItem::AssocType(_) => None,
            })
            .collect(),
        Item::StructDef(s) => s.fields.iter().map(|f| f.attributes.as_slice()).collect(),
        Item::EnumDef(e) => e.variants.iter().map(|v| v.attributes.as_slice()).collect(),
        _ => Vec::new(),
    };
    attrs.into_iter().filter_map(target_spec_of).collect()
}

/// design.md §4 Conditional compilation: a gate on an impl member, a struct
/// field or an enum variant removes that member on a target its condition
/// does not hold for, as one on an item removes the item (B-2026-11-06-22).
/// Twin methods (`#[target(native)] fn f` and `#[target(wasm_wasi)] fn f`)
/// leave one `f` on each target.
fn filter_inactive_members(item: &mut Item, target: &str) {
    match item {
        Item::ImplBlock(i) => i.items.retain(|m| match m {
            ImplItem::Method(f) => member_active(&f.attributes, target),
            ImplItem::AssocType(_) => true,
        }),
        Item::StructDef(s) => s.fields.retain(|f| member_active(&f.attributes, target)),
        Item::EnumDef(e) => e.variants.retain(|v| member_active(&v.attributes, target)),
        _ => {}
    }
}

/// Which targets must be checked IN ADDITION to `base` for every
/// `#[target(...)]`-gated item in `items` to have its body examined at
/// all?
///
/// [`filter_inactive_items_in`] removes a non-admitted item *before
/// resolution*, body included — so under a single-target check a gated
/// body is not merely checked leniently, it is never seen. A file whose
/// only errors live in a `#[target(wasm_browser)]` fn therefore reports
/// "All checks passed" under the default `native` check, which is
/// B-2026-08-05-29: `karac check` is the Mend loop's front door, and it
/// was reporting success on source it had not read.
///
/// Deliberately shares [`item_attrs_and_name`] and [`TargetSpec::is_active_on`]
/// with the filter, so the two cannot disagree about which items are
/// gated or about what a spec admits — an item this returns nothing for
/// is exactly an item the filter keeps.
///
/// Returns [`V1_TARGETS`] order, deduped. Empty for a program with no
/// gated items, and empty for specs `base` already admits (`not(gpu)` on
/// a native check needs no second pass).
pub fn extra_check_targets_for(items: &[Item], base: &str) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for item in items {
        let Some((attrs, _)) = item_attrs_and_name(item) else {
            continue;
        };
        let mut specs = member_specs(item);
        specs.extend(target_spec_of(attrs));
        for spec in specs {
            if spec.is_active_on(base) {
                continue;
            }
            // A later track's target (`gpu`, `wasm_browser`) gets no pass of
            // its own: it is not in v1, so an item gated only on it does not
            // exist in a v1 build (review-thread ruling 2026-11-21,
            // B-2026-11-22-35; the typechecker's `later_track` warning says so).
            for target in V1_TARGETS.iter().filter(|t| later_track(t).is_none()) {
                if *target != base && spec.is_active_on(target) && !out.contains(target) {
                    out.push(target);
                }
            }
        }
    }
    out.sort_by_key(|t| V1_TARGETS.iter().position(|v| v == t).unwrap_or(usize::MAX));
    out
}

// ── Target-provided resource sets (phase-10 target gate) ─────────
//
// Table per `design.md § Cross-target Compilation > Target-Provided
// Resource Sets`. Only HOST resources are listed — user-defined
// resources have no intrinsic target affinity (they exist wherever a
// provider exists) and the gate never examines them directly.
//
// `ProcessTable` is not in the design table (doc gap, noted in the
// phase-10 tracker entry): child-process spawning is native-only, so it
// gates like `Hardware`.

/// Is `resource` a host resource the target gate owns? Anything not in
/// this set is user-defined and exempt from target gating.
pub fn is_host_resource(resource: &str) -> bool {
    matches!(
        resource,
        "FileSystem"
            | "Stdin"
            | "Stdout"
            | "Stderr"
            | "Env"
            | "Network"
            | "Clock"
            | "RandomSource"
            | "Heap"
            | "Hardware"
            | "GpuBuffer"
            | "ProcessTable"
            | "Display"
            | "Storage"
            | "Console"
            | "Timer"
            | "Input"
    )
}

/// Does `target` provide `resource`? Callers must pre-check
/// [`is_host_resource`]; unknown resources return `false` here.
pub fn target_provides(target: &str, resource: &str) -> bool {
    let provided: &[&str] = match target {
        "native" => &[
            "FileSystem",
            "Stdin",
            "Stdout",
            "Stderr",
            "Env",
            "Network",
            "Clock",
            "RandomSource",
            "Heap",
            "Hardware",
            "GpuBuffer",
            "ProcessTable",
        ],
        "wasm_browser" => &[
            "Network",
            "Clock",
            "RandomSource",
            "Heap",
            "Display",
            "Storage",
            "Console",
            "Timer",
            "Input",
        ],
        // No `Network`: WASI preview 1 has no socket `connect` or `bind`
        // (design.md § Resources each target provides, B-2026-11-08-37).
        "wasm_wasi" => &[
            "FileSystem",
            "Stdin",
            "Stdout",
            "Stderr",
            "Env",
            "Clock",
            "RandomSource",
            "Heap",
        ],
        "gpu" => &["GpuBuffer"],
        _ => &[],
    };
    if provided.contains(&resource) {
        return true;
    }
    // Console WRITE sinks under their POSIX names (B-2026-08-23-8).
    //
    // design.md's table gives `wasm_browser` `Console` and deliberately not
    // `Stdout`/`Stderr` — a browser has no file descriptors. But `println` is
    // a language builtin on every target, and the browser glue implements it
    // exactly as the console: `fd_write` routes fd 1 to `console.log` and fd 2
    // to `console.error` (`wasm_glue.rs`). So the capability a browser program
    // needs to print IS present; the table just names it `Console`.
    //
    // This only became observable once `println` carried `writes(Stdout)` at
    // all. Before that the gate never saw a console effect, so every browser
    // program printed happily while the table said the resource was absent —
    // the inconsistency predates the seeding and is what this reconciles.
    //
    // WRITE sinks only: `console.log` has no input side, so `Stdin` stays
    // unprovided on a target that offers only `Console`.
    if matches!(resource, "Stdout" | "Stderr") && provided.contains(&"Console") {
        return true;
    }
    false
}

#[cfg(test)]
mod extra_check_target_tests {
    use super::extra_check_targets_for;
    use crate::parse;

    fn extra(src: &str) -> Vec<&'static str> {
        let parsed = parse(src);
        assert!(parsed.errors.is_empty(), "fixture must parse: {src}");
        extra_check_targets_for(&parsed.program.items, "native")
    }

    #[test]
    fn ungated_program_needs_no_second_pass() {
        assert!(extra("fn main() {}\n").is_empty());
    }

    #[test]
    fn positive_gate_names_the_target_to_check_under() {
        assert_eq!(
            extra("#[target(wasm_wasi)]\npub fn f() {}\nfn main() {}\n"),
            vec!["wasm_wasi"],
        );
    }

    /// A later track's target (`gpu`, `wasm_browser`) is in no v1 build, so
    /// check runs no pass for it (B-2026-11-22-35).
    #[test]
    fn later_track_gate_needs_no_pass() {
        assert!(extra("#[target(wasm_browser)]\npub fn f() {}\nfn main() {}\n").is_empty());
        assert!(extra("#[target(gpu)]\npub fn f() {}\nfn main() {}\n").is_empty());
    }

    #[test]
    fn multi_name_gate_yields_every_admitted_target_in_canonical_order() {
        // Both are admitted, so checking under neither would leave the
        // body unexamined; the later-track `wasm_browser` adds no pass.
        assert_eq!(
            extra("#[target(wasm_wasi, wasm_browser)]\npub fn f() {}\nfn main() {}\n"),
            vec!["wasm_wasi"],
        );
    }

    #[test]
    fn gate_admitting_native_needs_nothing() {
        // `not(gpu)` is active on native — the ordinary pass reads the
        // body already, so a second pass would be pure cost.
        assert!(extra("#[target(not(gpu))]\npub fn f() {}\nfn main() {}\n").is_empty());
    }

    #[test]
    fn negated_gate_excluding_native_covers_the_rest() {
        assert_eq!(
            extra("#[target(not(native))]\npub fn f() {}\nfn main() {}\n"),
            vec!["wasm_wasi"],
        );
    }

    #[test]
    fn repeated_gates_dedupe() {
        assert_eq!(
            extra(
                "#[target(wasm_wasi)]\npub fn a() {}\n\
                 #[target(wasm_wasi)]\npub struct S { x: i32 }\nfn main() {}\n"
            ),
            vec!["wasm_wasi"],
        );
    }
}

#[cfg(test)]
mod f16_capability_tests {
    use super::*;

    /// The two baseline tables must agree, or the lint judges a different
    /// machine than the one codegen builds for.
    ///
    /// `target::baseline_cpu_and_features` exists because the TYPECHECKER
    /// cannot reach the codegen driver (containment, and the driver is
    /// `#[cfg(feature = "llvm")]`), so it classifies by
    /// `std::env::consts` instead of by an LLVM-resolved triple. Two
    /// producers is exactly the drift this codebase keeps paying for, so
    /// they are pinned against each other here rather than trusted to stay
    /// in sync.
    #[cfg(feature = "llvm")]
    #[test]
    fn native_baseline_matches_the_codegen_table() {
        let host_triple = format!(
            "{}-{}",
            std::env::consts::ARCH,
            if std::env::consts::OS == "macos" {
                "apple-darwin"
            } else {
                "unknown-linux-gnu"
            }
        );
        let from_codegen = crate::backend::driver::default_cpu_and_features(&host_triple);
        let from_target = baseline_cpu_and_features();
        assert_eq!(
            from_target, from_codegen,
            "the typechecker's baseline ({from_target:?}) disagrees with the codegen \
             table ({from_codegen:?}) for {host_triple}"
        );
    }

    #[test]
    fn every_default_baseline_cpu_is_measured() {
        // The fail-open branch must be unreachable on a default build: if a
        // CPU the build path installs is in NEITHER measured list, the lint
        // silently stops firing. Covers the `cpu-baseline` levels
        // `resolve_native_cpu_baseline` can pick, plus the per-OS defaults.
        for cpu in [
            "x86-64",
            "x86-64-v2",
            "x86-64-v3",
            "x86-64-v4",
            "core2",
            "generic",
            "apple-m1",
        ] {
            assert!(
                CPUS_WITH_NATIVE_F16.contains(&cpu) || CPUS_WITHOUT_NATIVE_F16.contains(&cpu),
                "`{cpu}` is reachable from the default build path but is in neither \
                 measured list, so the lint would fail open on it"
            );
        }
    }

    #[test]
    fn the_two_measured_lists_are_disjoint() {
        for cpu in CPUS_WITH_NATIVE_F16 {
            assert!(
                !CPUS_WITHOUT_NATIVE_F16.contains(cpu),
                "`{cpu}` is listed as both native and emulated"
            );
        }
    }
}

/// The default size of a wasm executable's linear-memory shadow stack: 8 MiB,
/// the usual `ulimit -s` for a native main thread. The shadow stack, not the host engine's,
/// holds the frames of a recursion that spills, and running out of it traps as
/// "memory access out of bounds" (B-2026-11-19-44: at rustc's 1 MiB, six
/// recursive katas trapped on `wasm_wasi` that pass natively).
pub const WASM_DEFAULT_STACK_BYTES: u64 = 8 << 20;

/// The largest `--wasm-stack-size` accepted: 1 GiB, a quarter of wasm32's
/// 4 GiB address space, so the heap keeps the rest.
pub const WASM_MAX_STACK_BYTES: u64 = 1 << 30;

/// The environment variable `karac build --wasm-stack-size=<bytes>` sets for
/// the link, as `-O<n>` sets `KARAC_OPT_LEVEL`.
pub const WASM_STACK_SIZE_ENV: &str = "KARAC_WASM_STACK_SIZE";

/// Checks a `--wasm-stack-size` value: a whole number of bytes, a multiple of
/// 16 (wasm-ld aligns the stack pointer to 16), from 64 KiB to
/// [`WASM_MAX_STACK_BYTES`].
pub fn parse_wasm_stack_size(value: &str) -> Result<u64, String> {
    let n: u64 = value.trim().parse().map_err(|_| {
        format!(
            "--wasm-stack-size takes a number of bytes, such as 16777216 for 16 MiB; got `{value}`"
        )
    })?;
    if !(64 * 1024..=WASM_MAX_STACK_BYTES).contains(&n) {
        return Err(format!(
            "--wasm-stack-size must be from 65536 (64 KiB) to {WASM_MAX_STACK_BYTES} (1 GiB) bytes; got {n}"
        ));
    }
    if !n.is_multiple_of(16) {
        return Err(format!(
            "--wasm-stack-size must be a multiple of 16 bytes; got {n} (try {})",
            n.next_multiple_of(16)
        ));
    }
    Ok(n)
}

/// The shadow stack a wasm link reserves: `KARAC_WASM_STACK_SIZE` when it
/// names a valid size, else [`WASM_DEFAULT_STACK_BYTES`].
pub fn wasm_stack_bytes() -> u64 {
    std::env::var(WASM_STACK_SIZE_ENV)
        .ok()
        .and_then(|v| parse_wasm_stack_size(&v).ok())
        .unwrap_or(WASM_DEFAULT_STACK_BYTES)
}
